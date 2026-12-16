//! Опциональный нейросетевой VAD через TFLite C API (`libtflite.so`).
//!
//! Поддерживает потоковые TFLite-модели вроде Silero VAD (16 кГц float32
//! чанки по 512 сэмплов или произвольный размер входного тензора с опциональным
//! скрытым состоянием). Если библиотека или модель недоступны, демон
//! автоматически возвращается к энергетическому VAD.

use std::ffi::{c_char, c_int, c_void, CString};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use libloading::Library;

const TFLITE_VENDOR: &str = "/system/vendor/quasar/libs/libtflite.so";
const TFLITE_PRIVATE: &str = "libtensorflowlite_c.so";

fn library_path() -> PathBuf {
    if let Some(p) = std::env::var_os("PETROVICH_TFLITE").map(PathBuf::from) {
        if p.is_file() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for p in [
                dir.join(TFLITE_PRIVATE),
                dir.join("lib").join(TFLITE_PRIVATE),
            ] {
                if p.is_file() {
                    return p;
                }
            }
        }
    }
    PathBuf::from(TFLITE_VENDOR)
}

type TfModel = c_void;
type TfInterpreter = c_void;
type TfTensor = c_void;

struct TfliteApi {
    _lib: Library,
    model_create_file: unsafe extern "C" fn(*const c_char) -> *mut TfModel,
    model_delete: unsafe extern "C" fn(*mut TfModel),
    options_create: unsafe extern "C" fn() -> *mut c_void,
    options_delete: unsafe extern "C" fn(*mut c_void),
    interp_create: unsafe extern "C" fn(*mut TfModel, *const c_void) -> *mut TfInterpreter,
    interp_delete: unsafe extern "C" fn(*mut TfInterpreter),
    allocate: unsafe extern "C" fn(*mut TfInterpreter) -> c_int,
    input_count: unsafe extern "C" fn(*const TfInterpreter) -> c_int,
    output_count: unsafe extern "C" fn(*const TfInterpreter) -> c_int,
    input: unsafe extern "C" fn(*mut TfInterpreter, c_int) -> *mut TfTensor,
    output: unsafe extern "C" fn(*mut TfInterpreter, c_int) -> *mut TfTensor,
    copy_in: unsafe extern "C" fn(*mut TfTensor, *const c_void, usize) -> c_int,
    copy_out: unsafe extern "C" fn(*const TfTensor, *mut c_void, usize) -> c_int,
    tensor_bytes: unsafe extern "C" fn(*const TfTensor) -> usize,
    invoke: unsafe extern "C" fn(*mut TfInterpreter) -> c_int,
}

impl TfliteApi {
    fn load() -> Result<Self> {
        let path = library_path();
        // SAFETY: стандартные символы C API TFLite; проверяются при загрузке.
        let lib =
            unsafe { Library::new(&path) }.with_context(|| format!("dlopen {}", path.display()))?;
        unsafe fn sym<T: Copy>(lib: &Library, name: &[u8]) -> Result<T> {
            // SAFETY: точные сигнатуры C API TFLite.
            unsafe { lib.get::<T>(name) }
                .map(|s| *s)
                .map_err(|e| anyhow::anyhow!("{}: {e}", String::from_utf8_lossy(name)))
        }
        unsafe {
            Ok(Self {
                model_create_file: sym(&lib, b"TfLiteModelCreateFromFile\0")?,
                model_delete: sym(&lib, b"TfLiteModelDelete\0")?,
                options_create: sym(&lib, b"TfLiteInterpreterOptionsCreate\0")?,
                options_delete: sym(&lib, b"TfLiteInterpreterOptionsDelete\0")?,
                interp_create: sym(&lib, b"TfLiteInterpreterCreate\0")?,
                interp_delete: sym(&lib, b"TfLiteInterpreterDelete\0")?,
                allocate: sym(&lib, b"TfLiteInterpreterAllocateTensors\0")?,
                input_count: sym(&lib, b"TfLiteInterpreterGetInputTensorCount\0")?,
                output_count: sym(&lib, b"TfLiteInterpreterGetOutputTensorCount\0")?,
                input: sym(&lib, b"TfLiteInterpreterGetInputTensor\0")?,
                output: sym(&lib, b"TfLiteInterpreterGetOutputTensor\0")?,
                copy_in: sym(&lib, b"TfLiteTensorCopyFromBuffer\0")?,
                copy_out: sym(&lib, b"TfLiteTensorCopyToBuffer\0")?,
                tensor_bytes: sym(&lib, b"TfLiteTensorByteSize\0")?,
                invoke: sym(&lib, b"TfLiteInterpreterInvoke\0")?,
                _lib: lib,
            })
        }
    }
}

/// Нейросетевой детектор речи поверх TFLite C API.
pub struct TfliteVad {
    api: TfliteApi,
    model: *mut TfModel,
    interp: *mut TfInterpreter,
    audio_in: c_int,
    prob_out: c_int,
    state_in: Option<c_int>,
    state_out: Option<c_int>,
    step_samples: usize,
    context_samples: usize,
    context: Vec<f32>,
    threshold: f32,
    buf: Vec<f32>,
    state: Vec<u8>,
    last_prob: f32,
}

// SAFETY: TfliteVad используется из одного владельца (потока VAD/демона);
// указатели TFLite не разделяются между потоками одновременно.
unsafe impl Send for TfliteVad {}

impl Drop for TfliteVad {
    fn drop(&mut self) {
        // SAFETY: валидные указатели, созданные этим экземпляром.
        unsafe {
            if !self.interp.is_null() {
                (self.api.interp_delete)(self.interp);
            }
            if !self.model.is_null() {
                (self.api.model_delete)(self.model);
            }
        }
    }
}

impl TfliteVad {
    pub fn load(model_path: &Path, threshold: f32) -> Result<Self> {
        if !model_path.is_file() {
            bail!("модель VAD не найдена: {}", model_path.display());
        }
        let api = TfliteApi::load()?;
        let c_path = CString::new(model_path.to_string_lossy().as_bytes())
            .context("путь к модели VAD содержит NUL")?;
        // SAFETY: вызовы C API TFLite с проверкой возвращаемых указателей и кодов.
        unsafe {
            let model = (api.model_create_file)(c_path.as_ptr());
            if model.is_null() {
                bail!("TFLite не смог загрузить модель {}", model_path.display());
            }
            let opts = (api.options_create)();
            let interp = (api.interp_create)(model, opts);
            if !opts.is_null() {
                (api.options_delete)(opts);
            }
            if interp.is_null() {
                (api.model_delete)(model);
                bail!("TFLite не смог создать интерпретатор VAD");
            }
            if (api.allocate)(interp) != 0 {
                (api.interp_delete)(interp);
                (api.model_delete)(model);
                bail!("TFLite AllocateTensors для VAD вернул ошибку");
            }
            let in_count = (api.input_count)(interp);
            let out_count = (api.output_count)(interp);
            if in_count < 1 || out_count < 1 {
                (api.interp_delete)(interp);
                (api.model_delete)(model);
                bail!("модель VAD должна иметь хотя бы 1 вход и 1 выход");
            }

            // Находим тензор вероятности (самый маленький выход, обычно 4 байта)
            // и пару вход/выход скрытого состояния с одинаковым размером > 4 байт.
            let mut prob_out: c_int = 0;
            let mut prob_bytes = usize::MAX;
            for o in 0..out_count {
                let b = (api.tensor_bytes)((api.output)(interp, o));
                if b >= 4 && b < prob_bytes {
                    prob_bytes = b;
                    prob_out = o;
                }
            }
            let mut state_in: Option<c_int> = None;
            let mut state_out: Option<c_int> = None;
            let mut state = Vec::new();
            'find_state: for i in 0..in_count {
                let ib = (api.tensor_bytes)((api.input)(interp, i));
                if ib <= 4 {
                    continue;
                }
                for o in 0..out_count {
                    if o == prob_out && out_count > 1 {
                        continue;
                    }
                    let ob = (api.tensor_bytes)((api.output)(interp, o));
                    if ib == ob {
                        state_in = Some(i);
                        state_out = Some(o);
                        state = vec![0u8; ib];
                        break 'find_state;
                    }
                }
            }
            let mut audio_in: Option<c_int> = None;
            for i in 0..in_count {
                if Some(i) == state_in {
                    continue;
                }
                let ib = (api.tensor_bytes)((api.input)(interp, i));
                if ib >= 64 && ib % 4 == 0 {
                    audio_in = Some(i);
                    break;
                }
            }
            let Some(audio_in) = audio_in else {
                (api.interp_delete)(interp);
                (api.model_delete)(model);
                bail!("в модели VAD не найден входной аудио-тензор");
            };
            let in_bytes = (api.tensor_bytes)((api.input)(interp, audio_in));
            let chunk_samples = in_bytes / 4;
            // Silero VAD v5 (16 кГц): вход 576 = 64 сэмпла левого контекста + 512 нового чанка.
            let (context_samples, step_samples) = if chunk_samples == 576 {
                (64, 512)
            } else {
                (0, chunk_samples)
            };
            Ok(Self {
                api,
                model,
                interp,
                audio_in,
                prob_out,
                state_in,
                state_out,
                step_samples,
                context_samples,
                context: vec![0.0f32; context_samples],
                threshold: threshold.clamp(0.05, 0.95),
                buf: Vec::with_capacity(step_samples * 2),
                state,
                last_prob: 0.0,
            })
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.context.fill(0.0);
        self.state.fill(0);
        self.last_prob = 0.0;
    }

    pub fn threshold(&self) -> f32 {
        self.threshold
    }

    pub fn last_probability(&self) -> f32 {
        self.last_prob
    }

    /// Подаёт 16 кГц моно PCM16 и возвращает, превысил ли порог вероятности речи.
    pub fn is_speech(&mut self, samples: &[i16]) -> bool {
        self.buf
            .extend(samples.iter().map(|&s| f32::from(s) / 32768.0));
        while self.buf.len() >= self.step_samples {
            let chunk: Vec<f32> = self.buf.drain(..self.step_samples).collect();
            let prob = if self.context_samples > 0 {
                let mut frame = Vec::with_capacity(self.context_samples + self.step_samples);
                frame.extend_from_slice(&self.context);
                frame.extend_from_slice(&chunk);
                let tail = self.step_samples - self.context_samples;
                self.context.copy_from_slice(&chunk[tail..]);
                self.eval_chunk(&frame)
            } else {
                self.eval_chunk(&chunk)
            };
            if let Some(p) = prob {
                self.last_prob = p;
            }
        }
        self.last_prob >= self.threshold
    }

    fn eval_chunk(&mut self, chunk: &[f32]) -> Option<f32> {
        // SAFETY: размеры буферов сверены с tensor_bytes при загрузке.
        unsafe {
            let in0 = (self.api.input)(self.interp, self.audio_in);
            if (self.api.copy_in)(in0, chunk.as_ptr().cast(), std::mem::size_of_val(chunk)) != 0 {
                return None;
            }
            if let Some(si) = self.state_in {
                let st_in = (self.api.input)(self.interp, si);
                let _ = (self.api.copy_in)(st_in, self.state.as_ptr().cast(), self.state.len());
            }
            if (self.api.invoke)(self.interp) != 0 {
                return None;
            }
            let out0 = (self.api.output)(self.interp, self.prob_out);
            let out_bytes = (self.api.tensor_bytes)(out0);
            let mut prob = 0.0f32;
            if out_bytes >= 4 {
                let mut raw = vec![0.0f32; out_bytes / 4];
                if (self.api.copy_out)(out0, raw.as_mut_ptr().cast(), out_bytes) == 0 {
                    prob = raw.iter().copied().fold(0.0f32, f32::max);
                }
            }
            if let Some(so) = self.state_out {
                let st_out = (self.api.output)(self.interp, so);
                let _ =
                    (self.api.copy_out)(st_out, self.state.as_mut_ptr().cast(), self.state.len());
            }
            Some(prob)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_model_returns_error() {
        let err = TfliteVad::load(Path::new("/nonexistent/silero_vad.tflite"), 0.5)
            .err()
            .unwrap();
        assert!(err.to_string().contains("не найдена"), "{err}");
    }
}

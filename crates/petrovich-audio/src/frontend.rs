//! Потоки захвата/воспроизведения и покадровая обработка входа.
//!
//! Захват: ALSA `default`, 48 кГц, 6 каналов. Если VQE прошивки доступен,
//! он получает 4 микрофона и 2 аппаратных референса и отдаёт 16 кГц «omni».
//! Иначе микрофоны смешиваются, прореживаются и проходят собственный NLMS.

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use petrovich_core::config::{AudioConfig, VqeMode};
use petrovich_core::profile::HardwareProfile;
use tokio::sync::{mpsc, oneshot};

use crate::aec::{DelayLine, Nlms};
use crate::alsa::Pcm;
use crate::denoise::NoiseGate;
use crate::resample::{Decimator, LinearResampler};
use crate::rnnoise::soft_limit;
use crate::vqe::{Vqe, VQE_OMNI, VQE_OMNI_WITH_GAIN};

pub struct CaptureBlock {
    pub samples: Vec<i16>,
    pub frames: usize,
    pub channels: usize,
    pub rate: u32,
}

pub struct PcmFrame {
    /// Базовый канал распознавания (VQE `omni` или fallback DSP) — для
    /// детектора слова активации и быстрых команд.
    pub samples: Vec<i16>,
    /// Усиленный канал для VAD и STT (VQE `omni_with_gain`, ×50 на Mini 2).
    /// Пустой, если отдельный усиленный канал недоступен — тогда используется `samples`.
    pub speech: Vec<i16>,
    /// Аппаратный референс на той же частоте (для диагностики/AEC).
    pub reference: Vec<i16>,
}

impl PcmFrame {
    /// Возвращает аудиопоток для VAD и STT: усиленный `speech`, если доступен,
    /// иначе базовый `samples`.
    pub fn speech_samples(&self) -> &[i16] {
        if self.speech.is_empty() {
            &self.samples
        } else {
            &self.speech
        }
    }
}

enum PlaybackMsg {
    Pcm {
        generation: u64,
        samples: Vec<i16>,
        rate: u32,
    },
    Stop,
    Drain {
        generation: u64,
        revision: u64,
        done: Option<oneshot::Sender<Result<()>>>,
    },
}

/// ALSA может держать аудио в своём буфере после расчётного конца звука.
const PLAYBACK_TAIL_MS: u64 = 200;

#[derive(Default)]
struct PlaybackState {
    generation: u64,
    revision: u64,
    end_ms: u64,
    pending: usize,
    error: Option<String>,
}

impl PlaybackState {
    fn append(&mut self, now_ms: u64, duration_ms: u64) {
        self.revision = self.revision.wrapping_add(1);
        self.end_ms = self.end_ms.max(now_ms).saturating_add(duration_ms.max(1));
    }

    fn finish_drain(&mut self, generation: u64, revision: u64) {
        if self.generation == generation && self.revision == revision {
            self.end_ms = 0;
        }
    }
}

/// Разделяемый дескриптор вывода. Постановка в очередь и смена
/// поколения происходят под одной блокировкой.
#[derive(Clone)]
pub struct PlaybackHandle {
    tx: Option<mpsc::UnboundedSender<PlaybackMsg>>,
    state: Arc<Mutex<PlaybackState>>,
    epoch: std::time::Instant,
    scope: Option<u64>,
}

impl PlaybackHandle {
    /// Отсоединённый вывод для тестов и диагностики: звук никуда не идёт.
    pub fn detached() -> Self {
        Self::new(None)
    }

    fn new(tx: Option<mpsc::UnboundedSender<PlaybackMsg>>) -> Self {
        Self {
            tx,
            state: Arc::default(),
            epoch: std::time::Instant::now(),
            scope: None,
        }
    }

    /// Привязывает источник звука к текущему поколению. После stop()
    /// запоздавшие данные от него больше не принимаются.
    pub fn for_current_generation(&self) -> Self {
        Self {
            scope: Some(self.scope.unwrap_or_else(|| self.generation())),
            ..self.clone()
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    pub fn play_pcm(&self, samples: Vec<i16>, rate: u32) -> Duration {
        self.enqueue_pcm(samples, rate, false)
    }

    /// Принудительно запускает короткий сигнал, даже если его длина
    /// меньше стартового порога буфера ALSA.
    pub(crate) fn play_chime(&self, samples: Vec<i16>, rate: u32) -> Duration {
        self.enqueue_pcm(samples, rate, true)
    }

    fn enqueue_pcm(&self, samples: Vec<i16>, rate: u32, drain: bool) -> Duration {
        if samples.is_empty() || rate == 0 {
            return Duration::ZERO;
        }
        let duration = Duration::from_secs_f64(samples.len() as f64 / f64::from(rate));
        let mut state = self.state.lock().expect("playback state");
        if self.scope.is_some_and(|g| g != state.generation) {
            return Duration::ZERO;
        }
        if let Some(tx) = &self.tx {
            if tx
                .send(PlaybackMsg::Pcm {
                    generation: state.generation,
                    samples,
                    rate,
                })
                .is_err()
            {
                return Duration::ZERO;
            }
            state.pending += 1;
        }
        state.append(self.now_ms(), duration.as_millis() as u64);
        if let Some(tx) = self.tx.as_ref().filter(|_| drain) {
            let _ = tx.send(PlaybackMsg::Drain {
                generation: state.generation,
                revision: state.revision,
                done: None,
            });
        }
        duration
    }

    pub fn play_wav(&self, bytes: &[u8]) -> Result<std::time::Duration> {
        let wav = petrovich_core::wav::parse(bytes)?;
        Ok(self.play_pcm(wav.samples, wav.sample_rate))
    }

    /// Прерывает вывод и отбрасывает уже поставленный в очередь звук.
    pub fn stop(&self) {
        let mut state = self.state.lock().expect("playback state");
        if self.scope.is_some_and(|g| g != state.generation) {
            return;
        }
        state.generation = state.generation.wrapping_add(1);
        state.end_ms = 0;
        state.pending = 0;
        state.error = None;
        if let Some(tx) = &self.tx {
            let _ = tx.send(PlaybackMsg::Stop);
        }
    }

    pub fn is_playing(&self) -> bool {
        let state = self.state.lock().expect("playback state");
        state.pending > 0
            || (state.end_ms != 0 && self.now_ms() < state.end_ms.saturating_add(PLAYBACK_TAIL_MS))
    }

    pub fn queued_duration(&self) -> Duration {
        let state = self.state.lock().expect("playback state");
        if self.scope.is_some_and(|g| g != state.generation) {
            return Duration::ZERO;
        }
        Duration::from_millis(state.end_ms.saturating_sub(self.now_ms()))
    }

    /// Ждёт, пока очередь и ALSA-буфер доиграют поставленный ранее звук.
    pub async fn wait_idle(&self) -> Result<()> {
        let Some(tx) = &self.tx else {
            return Ok(());
        };
        let (done, wait) = oneshot::channel();
        {
            let state = self.state.lock().expect("playback state");
            if self.scope.is_some_and(|g| g != state.generation) {
                return Ok(());
            }
            tx.send(PlaybackMsg::Drain {
                generation: state.generation,
                revision: state.revision,
                done: Some(done),
            })
            .map_err(|_| anyhow::anyhow!("поток вывода ALSA остановлен"))?;
        }
        wait.await.context("поток вывода ALSA остановлен")?
    }

    pub fn generation(&self) -> u64 {
        self.state.lock().expect("playback state").generation
    }
}

/// Обработанный блок распознавания: 16 кГц моно-кадры и признак
/// эхоподавления. Вся тяжёлая обработка (VQE/DSP) уже сделана в потоке
/// захвата — циклу событий демона остаются только лёгкие решения.
pub struct AudioInput {
    pub frames: Vec<PcmFrame>,
    pub echo_cancelled: bool,
    pub uses_vqe: bool,
}

pub struct AudioEngine {
    pub capture: mpsc::Receiver<AudioInput>,
    pub playback: PlaybackHandle,
    pub volume: Arc<crate::volume::AmixerVolume>,
}

impl AudioEngine {
    pub fn start(
        cfg: &AudioConfig,
        profile: &'static HardwareProfile,
        volume_step: i32,
    ) -> Result<Self> {
        crate::alsa::cleanup_stale_dmix();
        let capture = Pcm::open(
            Some(&cfg.alsa_lib),
            &cfg.capture_pcm,
            cfg.capture_rate,
            cfg.capture_channels,
            cfg.period_ms,
            true,
        )
        .with_context(|| format!("захват {} @ {} Гц", cfg.capture_pcm, cfg.capture_rate))?;
        let playback = Pcm::open(
            Some(&cfg.alsa_lib),
            &cfg.playback_pcm,
            cfg.playback_rate,
            2,
            cfg.period_ms,
            false,
        )
        .with_context(|| format!("вывод {} @ {} Гц", cfg.playback_pcm, cfg.playback_rate))?;
        let mut frontend = AudioFrontend::new(cfg)?;
        tracing::info!(
            "аудио: канал распознавания 16 кГц, VQE={}",
            if frontend.uses_vqe() {
                "прошивка"
            } else {
                "собственный DSP"
            }
        );

        let (capture_tx, capture_rx) = mpsc::channel::<AudioInput>(8);
        let capture_channels = cfg.capture_channels as usize;
        let capture_rate = cfg.capture_rate;
        let mut capture_pcm = capture;
        thread::Builder::new()
            .name("petrovich-capture".into())
            .spawn(move || {
                let frames_per_period = capture_pcm.frames_per_period();
                // ALSA пишет прямо в повторно используемый буфер фронтенда.
                let capacity = frames_per_period * capture_channels;
                let mut block = CaptureBlock {
                    samples: vec![0i16; capacity],
                    frames: 0,
                    channels: capture_channels,
                    rate: capture_rate,
                };
                loop {
                    block.samples.resize(capacity, 0);
                    match capture_pcm.read(&mut block.samples) {
                        Ok(0) => thread::sleep(Duration::from_millis(10)),
                        Ok(n) => {
                            block.frames = n;
                            block.samples.truncate(n * capture_channels);
                            // VQE/FIR+NLMS — самая тяжёлая работа на кадр,
                            // и она не должна занимать цикл событий демона.
                            let echo_cancelled = frontend.echo_cancelled();
                            let uses_vqe = frontend.uses_vqe();
                            let frames = frontend.push(&block);
                            if capture_tx
                                .blocking_send(AudioInput {
                                    frames,
                                    echo_cancelled,
                                    uses_vqe,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(e) => {
                            tracing::warn!("захват ALSA: {e:#}; повтор через 200 мс");
                            thread::sleep(Duration::from_millis(200));
                        }
                    }
                }
            })
            .context("поток захвата")?;

        let (playback_tx, mut playback_rx) = mpsc::unbounded_channel::<PlaybackMsg>();
        let playback_handle = PlaybackHandle::new(Some(playback_tx));
        let state = Arc::clone(&playback_handle.state);
        let playback_rate = cfg.playback_rate;
        let mut playback_pcm = playback;
        thread::Builder::new()
            .name("petrovich-playback".into())
            .spawn(move || {
                let mut resampler: Option<(u32, LinearResampler)> = None;
                while let Some(msg) = playback_rx.blocking_recv() {
                    match msg {
                        PlaybackMsg::Stop => {
                            playback_pcm.stop();
                            resampler = None;
                        }
                        PlaybackMsg::Drain {
                            generation: g,
                            revision,
                            done,
                        } => {
                            let mut result = Ok(());
                            let cancelled =
                                || g != state.lock().expect("playback state").generation;
                            if !cancelled() {
                                if let Err(e) = playback_pcm.drain(cancelled) {
                                    tracing::warn!("вывод ALSA: {e:#}");
                                    playback_pcm.stop();
                                    result = Err(e);
                                }
                                resampler = None;
                                let mut state = state.lock().expect("playback state");
                                state.finish_drain(g, revision);
                                if g == state.generation {
                                    if let Err(e) = &result {
                                        state.error.get_or_insert_with(|| format!("{e:#}"));
                                    }
                                    if done.is_some() {
                                        if let Some(error) = state.error.take() {
                                            result = Err(anyhow::anyhow!("{error}"));
                                        }
                                    }
                                }
                            }
                            if let Some(done) = done {
                                let _ = done.send(result);
                            }
                        }
                        PlaybackMsg::Pcm {
                            generation: g,
                            samples,
                            rate,
                        } => {
                            if g != state.lock().expect("playback state").generation {
                                continue;
                            }
                            let mono = samples;
                            let mono = if rate != playback_rate {
                                if resampler.as_ref().map(|(r, _)| *r) != Some(rate) {
                                    resampler =
                                        Some((rate, LinearResampler::new(rate, playback_rate)));
                                }
                                let (_, r) = resampler.as_mut().expect("resampler");
                                r.process(&mono)
                            } else {
                                resampler = None;
                                mono
                            };
                            let mut stereo = Vec::with_capacity(mono.len() * 2);
                            for s in mono {
                                stereo.push(s);
                                stereo.push(s);
                            }
                            // Проверяем отмену и внутри длинного сетевого чанка.
                            let block = (playback_rate as usize / 50).max(1) * 2;
                            let mut error = None;
                            for samples in stereo.chunks(block) {
                                if g != state.lock().expect("playback state").generation {
                                    break;
                                }
                                if let Err(e) = playback_pcm.write(samples) {
                                    tracing::warn!("вывод ALSA: {e:#}");
                                    error = Some(format!("{e:#}"));
                                    thread::sleep(Duration::from_millis(100));
                                    break;
                                }
                            }
                            let mut state = state.lock().expect("playback state");
                            if g == state.generation {
                                state.pending -= 1;
                                if let Some(error) = error {
                                    state.error.get_or_insert(error);
                                }
                            }
                        }
                    }
                }
            })
            .context("поток вывода")?;

        let volume = Arc::new(crate::volume::AmixerVolume::new(
            cfg.playback_pcm.clone(),
            volume_step,
        ));
        let _ = profile;
        Ok(Self {
            capture: capture_rx,
            playback: playback_handle,
            volume,
        })
    }
}

/// Покадровая обработка: VQE прошивки или fallback DSP.
pub struct AudioFrontend {
    cfg: AudioConfig,
    vqe: Option<Vqe>,
    pending_mics: Vec<f32>,
    pending_spk: Vec<f32>,
    pending_frames: usize,
    mic_dec: Decimator,
    ref_dec: Decimator,
    aec: Option<Nlms>,
    denoise: Option<NoiseGate>,
    delay: DelayLine,
}

impl AudioFrontend {
    pub fn new(cfg: &AudioConfig) -> Result<Self> {
        // Индексы каналов проверяются ещё в конфигурации, но AudioFrontend
        // можно создать и напрямую (диагностика, тесты): выход за границы
        // здесь означал бы панику в потоке обработки звука.
        for ch in cfg.mic_channels.iter().chain(cfg.reference_channels.iter()) {
            anyhow::ensure!(
                *ch < cfg.capture_channels,
                "канал {ch} вне диапазона capture_channels={}",
                cfg.capture_channels
            );
        }
        let vqe = match cfg.vqe {
            VqeMode::Off => None,
            VqeMode::Auto | VqeMode::Required => {
                match Vqe::new(
                    &cfg.vqe_preset,
                    &cfg.vqe_models,
                    cfg.mic_channels.len(),
                    cfg.reference_channels.len(),
                ) {
                    Ok(v) => {
                        tracing::info!(
                            "VQE '{}': {} входных кадров -> {} выходных",
                            cfg.vqe_preset,
                            v.chunk(),
                            v.frame()
                        );
                        Some(v)
                    }
                    Err(e) if cfg.vqe == VqeMode::Required => {
                        return Err(e).context("VQE обязателен по конфигурации");
                    }
                    Err(e) => {
                        tracing::warn!("VQE недоступен ({e:#}); собственный DSP");
                        None
                    }
                }
            }
        };
        if vqe.is_none() && cfg.aec && cfg.reference_channels.is_empty() {
            tracing::warn!("нет каналов референса: эхоподавление выключено");
        }
        let delay_samples =
            (u64::from(cfg.aec_delay_ms) * u64::from(cfg.sample_rate) / 1000) as usize;
        Ok(Self {
            cfg: cfg.clone(),
            vqe,
            pending_mics: Vec::new(),
            pending_spk: Vec::new(),
            pending_frames: 0,
            mic_dec: Decimator::new(cfg.capture_rate, cfg.sample_rate),
            ref_dec: Decimator::new(cfg.capture_rate, cfg.sample_rate),
            aec: (cfg.aec && !cfg.reference_channels.is_empty()).then(|| Nlms::new(256, 0.4)),
            denoise: cfg.denoise.then(|| NoiseGate::new(cfg.sample_rate, 9.0)),
            delay: DelayLine::new(delay_samples),
        })
    }

    pub fn uses_vqe(&self) -> bool {
        self.vqe.is_some()
    }

    /// Есть ли подавление собственного динамика: VQE прошивки или NLMS.
    /// Быстрые команды во время озвучки принимаются только при нём.
    pub fn echo_cancelled(&self) -> bool {
        self.vqe.is_some() || self.aec.is_some()
    }

    pub fn push(&mut self, block: &CaptureBlock) -> Vec<PcmFrame> {
        if block.channels != self.cfg.capture_channels as usize
            || block.rate != self.cfg.capture_rate
        {
            tracing::warn!(
                "блок {} каналов @ {} Гц не совпадает с конфигурацией",
                block.channels,
                block.rate
            );
            return Vec::new();
        }
        if self.vqe.is_some() {
            self.push_vqe(block)
        } else {
            self.push_fallback(block)
        }
    }

    fn push_vqe(&mut self, block: &CaptureBlock) -> Vec<PcmFrame> {
        let channels = block.channels;
        for frame in block.samples.chunks_exact(channels) {
            for &ch in &self.cfg.mic_channels {
                self.pending_mics
                    .push(f32::from(frame[ch as usize]) / 32768.0);
            }
            for &ch in &self.cfg.reference_channels {
                self.pending_spk
                    .push(f32::from(frame[ch as usize]) / 32768.0);
            }
            self.pending_frames += 1;
        }
        let Some(vqe) = self.vqe.as_mut() else {
            return Vec::new();
        };
        let chunk = vqe.chunk();
        let mic_ch = self.cfg.mic_channels.len();
        let spk_ch = self.cfg.reference_channels.len();
        let mut out = Vec::new();
        while self.pending_frames >= chunk {
            let mic_len = chunk * mic_ch;
            let spk_len = chunk * spk_ch;
            // VQE использует входные срезы только в течение вызова.
            let result = vqe.process(&self.pending_mics[..mic_len], &self.pending_spk[..spk_len]);
            self.pending_mics.drain(..mic_len);
            self.pending_spk.drain(..spk_len);
            self.pending_frames -= chunk;
            if let Err(e) = result {
                tracing::warn!("VQE: {e:#}; переключаюсь на собственный DSP");
                self.vqe = None;
                self.pending_mics.clear();
                self.pending_spk.clear();
                self.pending_frames = 0;
                return out;
            }
            let omni = match vqe.output(VQE_OMNI) {
                Ok(v) if !v.is_empty() => v,
                Ok(_) => {
                    tracing::warn!("VQE не отдал канал omni; собственный DSP");
                    self.vqe = None;
                    return out;
                }
                Err(e) => {
                    tracing::warn!("VQE output: {e:#}; собственный DSP");
                    self.vqe = None;
                    return out;
                }
            };
            let samples: Vec<i16> = omni
                .iter()
                .map(|v| (v.clamp(-1.0, 1.0) * 32767.0).round() as i16)
                .collect();
            let speech: Vec<i16> = match vqe.output(VQE_OMNI_WITH_GAIN) {
                Ok(v) if v.len() == omni.len() => v
                    .iter()
                    .map(|&x| (soft_limit(x) * 32767.0).round().clamp(-32768.0, 32767.0) as i16)
                    .collect(),
                _ => Vec::new(),
            };
            out.push(PcmFrame {
                samples,
                speech,
                reference: Vec::new(),
            });
        }
        out
    }

    fn push_fallback(&mut self, block: &CaptureBlock) -> Vec<PcmFrame> {
        let channels = block.channels;
        let n = block.frames;
        let mut mic48 = Vec::with_capacity(n);
        let mut ref48 = Vec::with_capacity(n);
        for frame in block.samples.chunks_exact(channels) {
            let m: i32 = self
                .cfg
                .mic_channels
                .iter()
                .map(|&c| i32::from(frame[c as usize]))
                .sum();
            mic48.push((m / self.cfg.mic_channels.len() as i32) as i16);
            if !self.cfg.reference_channels.is_empty() {
                let r: i32 = self
                    .cfg
                    .reference_channels
                    .iter()
                    .map(|&c| i32::from(frame[c as usize]))
                    .sum();
                ref48.push((r / self.cfg.reference_channels.len() as i32) as i16);
            }
        }
        let mut mic = self.mic_dec.process(&mic48);
        let reference = if ref48.is_empty() {
            Vec::new()
        } else {
            self.ref_dec.process(&ref48)
        };
        let samples = if let Some(aec) = self.aec.as_mut() {
            if reference.len() == mic.len() {
                let mut clean = Vec::with_capacity(mic.len());
                for (&m, &r) in mic.iter().zip(&reference) {
                    let r = self.delay.push(f32::from(r) / 32768.0);
                    let y = aec.process(f32::from(m) / 32768.0, r);
                    clean.push((y.clamp(-1.0, 1.0) * 32767.0).round() as i16);
                }
                mic = clean;
            }
            mic
        } else {
            mic
        };
        let samples = match self.denoise.as_mut() {
            Some(g) => g.process(&samples),
            None => samples,
        };
        vec![PcmFrame {
            samples,
            speech: Vec::new(),
            reference,
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> AudioConfig {
        AudioConfig::default()
    }

    fn block(tone_hz: f32, echo: bool, frames: usize) -> CaptureBlock {
        let mut samples = Vec::with_capacity(frames * 6);
        for i in 0..frames {
            let v = (2.0 * std::f32::consts::PI * tone_hz * i as f32 / 48_000.0).sin() * 8000.0;
            let v = v as i16;
            let e = if echo { v / 3 } else { 0 };
            samples.extend_from_slice(&[v, v, v, v, e, e]);
        }
        CaptureBlock {
            samples,
            frames,
            channels: 6,
            rate: 48_000,
        }
    }

    #[test]
    fn fallback_downmixes_and_resamples() {
        let c = cfg();
        let mut f = AudioFrontend::new(&c).unwrap();
        assert!(!f.uses_vqe());
        let out = f.push(&block(440.0, false, 960));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].samples.len(), 320);
        assert_eq!(out[0].reference.len(), 320);
    }

    fn echo_only_block(frames: usize) -> CaptureBlock {
        let mut samples = Vec::with_capacity(frames * 6);
        for i in 0..frames {
            let v = (2.0 * std::f32::consts::PI * 300.0 * i as f32 / 48_000.0).sin() * 6000.0;
            let e = v as i16;
            samples.extend_from_slice(&[0, 0, 0, 0, e, e]);
        }
        CaptureBlock {
            samples,
            frames,
            channels: 6,
            rate: 48_000,
        }
    }

    #[test]
    fn fallback_aec_reduces_echo() {
        let mut f = AudioFrontend::new(&cfg()).unwrap();
        for _ in 0..20 {
            let _ = f.push(&echo_only_block(960));
        }
        let out = f.push(&echo_only_block(960));
        let clean = &out[0].samples;
        let raw = &out[0].reference;
        let rms = |x: &[i16]| {
            (x.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / x.len() as f64).sqrt()
        };
        assert!(rms(clean) < rms(raw) * 0.5, "{} / {}", rms(clean), rms(raw));
    }

    #[test]
    fn queued_audio_extends_the_deadline_and_gap_restarts_it() {
        let mut state = PlaybackState::default();
        state.append(100, 50);
        assert_eq!(state.end_ms, 150);
        state.append(120, 30);
        assert_eq!(state.end_ms, 180);
        state.append(500, 40);
        assert_eq!(state.end_ms, 540);
    }

    #[test]
    fn playback_flag_clears_when_the_deadline_passes() {
        let mut h = PlaybackHandle::detached();
        assert!(!h.is_playing());
        h.play_pcm(vec![0; 240], 24_000);
        assert!(
            h.is_playing(),
            "сразу после постановки звук считается играющим"
        );
        // Очередь давно отыграла: признак не должен залипать.
        h.epoch = std::time::Instant::now() - std::time::Duration::from_secs(10);
        h.state.lock().unwrap().end_ms = 1;
        assert!(!h.is_playing());
        h.epoch = std::time::Instant::now();
        h.play_pcm(vec![0; 240], 24_000);
        assert!(h.is_playing());
        h.stop();
        assert!(!h.is_playing());
    }

    #[test]
    fn cancelled_source_cannot_queue_or_stop_new_audio() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let playback = PlaybackHandle::new(Some(tx));
        let old = playback.for_current_generation();
        playback.stop();
        assert_eq!(old.play_pcm(vec![1], 24_000), Duration::ZERO);
        old.stop();
        assert!(matches!(rx.try_recv().unwrap(), PlaybackMsg::Stop));
        assert!(rx.try_recv().is_err());
        assert!(!playback
            .for_current_generation()
            .play_pcm(vec![2], 24_000)
            .is_zero());
        assert!(matches!(
            rx.try_recv().unwrap(),
            PlaybackMsg::Pcm { generation: 1, .. }
        ));
    }

    #[test]
    fn short_chime_drains_without_waiting_for_more_pcm() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let playback = PlaybackHandle::new(Some(tx));
        playback.play_chime(vec![1; 240], 24_000);
        assert!(matches!(rx.try_recv().unwrap(), PlaybackMsg::Pcm { .. }));
        assert!(matches!(
            rx.try_recv().unwrap(),
            PlaybackMsg::Drain {
                revision: 1,
                done: None,
                ..
            }
        ));
    }

    #[test]
    fn drain_preserves_audio_enqueued_after_it() {
        let mut state = PlaybackState::default();
        state.append(10, 100);
        let revision = state.revision;
        state.append(20, 200);
        state.finish_drain(0, revision);
        assert_eq!(state.end_ms, 310);
        state.finish_drain(1, state.revision);
        assert_eq!(state.end_ms, 310);
        state.finish_drain(0, state.revision);
        assert_eq!(state.end_ms, 0);
    }

    #[test]
    fn mismatched_block_is_ignored() {
        let mut f = AudioFrontend::new(&cfg()).unwrap();
        let b = CaptureBlock {
            samples: vec![0; 10],
            frames: 5,
            channels: 2,
            rate: 16_000,
        };
        assert!(f.push(&b).is_empty());
    }
}

//! Нейросетевое шумоподавление (RNNoise / `nnnoiseless`), срез низкочастотного
//! гула (ПК, вентиляторы) и выравнивание громкости речи перед STT.
//!
//! Работает на 16 кГц моно: повышает частоту в 3 раза до 48 кГц (родная частота
//! RNNoise, кадр 480 сэмплов = 10 мс), пропускает через нейросеть, получает
//! одновременно очищенный звук и вероятность человеческой речи (`vad_prob`),
//! и возвращает 16 кГц моно.

use nnnoiseless::DenoiseState;

use crate::vad::dbfs;

/// Размер кадра RNNoise на 16 кГц: 160 сэмплов = 10 мс (480 на 48 кГц).
const FRAME_16K: usize = DenoiseState::FRAME_SIZE / 3;

/// Лёгкий потоковый фильтр верхних частот (~80 Гц при 16 кГц): убирает
/// постоянную составляющую и низкий гул, не трогая разборчивость речи.
pub struct HighPassFilter {
    alpha: f32,
    prev_x: f32,
    prev_y: f32,
}

impl HighPassFilter {
    pub fn new(sample_rate: u32, cutoff_hz: f32) -> Self {
        let sr = sample_rate.max(1) as f32;
        let alpha = 1.0 / (1.0 + 2.0 * std::f32::consts::PI * cutoff_hz / sr);
        Self {
            alpha,
            prev_x: 0.0,
            prev_y: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.prev_x = 0.0;
        self.prev_y = 0.0;
    }

    pub fn process(&mut self, samples: &[i16]) -> Vec<i16> {
        let mut out = Vec::with_capacity(samples.len());
        for &s in samples {
            let x = f32::from(s);
            let y = self.alpha * (self.prev_y + x - self.prev_x);
            self.prev_x = x;
            self.prev_y = y;
            out.push(y.round().clamp(-32768.0, 32767.0) as i16);
        }
        out
    }
}

/// Потоковый улучшитель речи: фильтр верхних частот (100 Гц) + RNNoise.
pub struct SpeechEnhancer {
    denoise: Box<DenoiseState<'static>>,
    /// Коэффициент 1-порядкового ФВЧ @ 100 Гц при 16 кГц.
    hp_alpha: f32,
    hp_prev_x: f32,
    hp_prev_y: f32,
    /// Доля очищенного сигнала (0.0..=1.0). Значение ~0.85 убирает ~90% гула,
    /// сохраняя тихие согласные речи из дальнего угла комнаты для Whisper.
    wet: f32,
    /// Предыдущий сэмпл 16 кГц для плавной линейной интерполяции в 48 кГц.
    prev_16k: f32,
    /// Предыдущий 10-мс кадр для фазового выравнивания dry/wet с задержкой RNNoise.
    prev_dry_frame: [f32; FRAME_16K],
    /// Накопитель неполного 10-мс кадра (16 кГц, после ФВЧ).
    pending: Vec<f32>,
    last_vad_prob: f32,
}

impl SpeechEnhancer {
    pub fn new(wet: f32) -> Self {
        let hp_alpha = 1.0 / (1.0 + 2.0 * std::f32::consts::PI * 100.0 / 16_000.0);
        Self {
            denoise: DenoiseState::new(),
            hp_alpha,
            hp_prev_x: 0.0,
            hp_prev_y: 0.0,
            wet: wet.clamp(0.0, 1.0),
            prev_16k: 0.0,
            prev_dry_frame: [0.0; FRAME_16K],
            pending: Vec::with_capacity(FRAME_16K * 2),
            last_vad_prob: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.denoise = DenoiseState::new();
        self.hp_prev_x = 0.0;
        self.hp_prev_y = 0.0;
        self.prev_16k = 0.0;
        self.prev_dry_frame = [0.0; FRAME_16K];
        self.pending.clear();
        self.last_vad_prob = 0.0;
    }

    pub fn last_vad_prob(&self) -> f32 {
        self.last_vad_prob
    }

    /// Обрабатывает очередной блок 16 кГц моно. Возвращает очищенные сэмплы
    /// (может быть кратно 160 сэмплам = 10 мс) и максимальную вероятность
    /// человеческой речи (`0.0..=1.0`) по обработанным кадрам.
    pub fn process(&mut self, samples: &[i16]) -> (Vec<i16>, f32) {
        for &s in samples {
            let x = f32::from(s);
            let y = self.hp_alpha * (self.hp_prev_y + x - self.hp_prev_x);
            self.hp_prev_x = x;
            self.hp_prev_y = y;
            self.pending.push(y);
        }

        let mut out = Vec::with_capacity(samples.len());
        let mut max_prob = 0.0f32;
        let mut ran = false;

        let mut in48 = [0.0f32; DenoiseState::FRAME_SIZE];
        let mut out48 = [0.0f32; DenoiseState::FRAME_SIZE];

        while self.pending.len() >= FRAME_16K {
            let chunk: [f32; FRAME_16K] = {
                let mut arr = [0.0f32; FRAME_16K];
                arr.copy_from_slice(&self.pending[..FRAME_16K]);
                self.pending.drain(..FRAME_16K);
                arr
            };

            // Повышение частоты 16 кГц → 48 кГц (3× линейная интерполяция).
            let mut prev = self.prev_16k;
            for (i, &cur) in chunk.iter().enumerate() {
                let base = i * 3;
                in48[base] = prev * (2.0 / 3.0) + cur * (1.0 / 3.0);
                in48[base + 1] = prev * (1.0 / 3.0) + cur * (2.0 / 3.0);
                in48[base + 2] = cur;
                prev = cur;
            }
            self.prev_16k = prev;

            let prob = self.denoise.process_frame(&mut out48, &in48);
            self.last_vad_prob = prob;
            if prob > max_prob {
                max_prob = prob;
            }
            ran = true;

            // Понижение 48 кГц → 16 кГц (усреднение 3 сэмплов) + фазово-выровненное
            // смешивание с задержанным на 1 кадр dry (компенсация overlap-add RNNoise).
            let dry_w = 1.0 - self.wet;
            for (i, &dry) in self.prev_dry_frame.iter().enumerate() {
                let base = i * 3;
                let clean = (out48[base] + out48[base + 1] + out48[base + 2]) * (1.0 / 3.0);
                let mixed = clean * self.wet + dry * dry_w;
                out.push(mixed.round().clamp(-32768.0, 32767.0) as i16);
            }
            self.prev_dry_frame = chunk;
        }

        let prob = if ran { max_prob } else { self.last_vad_prob };
        (out, prob)
    }

    /// Оценивает вероятность человеческой речи через RNNoise, не меняя исходный
    /// сигнал (нужно поверх штатного VQE прошивки, чтобы не было двойного шумодава).
    pub fn vad_prob(&mut self, samples: &[i16]) -> f32 {
        let (_, prob) = self.process(samples);
        prob
    }

    /// Довыгружает остаток буфера (если был неполный 10-мс хвост).
    pub fn flush(&mut self) -> Vec<i16> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let rem = self.pending.len();
        let pad = FRAME_16K - rem;
        let zeros = vec![0i16; pad];
        let (mut out, _) = self.process(&zeros);
        out.truncate(rem);
        out
    }
}

/// Выравнивает громкость фразы перед отправкой в STT.
///
/// Подтягивает тихую речь (например, из дальнего угла комнаты или без
/// аппаратного усиления) к комфортному для Whisper уровню (~−18 dBFS RMS),
/// не допуская клиппинга (потолок пика −1.5 dBFS) и не усиливая цифровую тишину.
pub fn normalize_speech(samples: &[i16]) -> Vec<i16> {
    if samples.is_empty() {
        return Vec::new();
    }
    let rms_db = dbfs(samples);
    let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    // Цифровую тишину и сверхтихий шум не раздуваем.
    if rms_db < -68.0 || peak < 16 {
        return samples.to_vec();
    }

    // Целевой RMS −18 dBFS, потолок пика −1.5 dBFS (~27550), максимум ×16 (+24 дБ).
    let target_rms_db = -18.0f32;
    let rms_gain = 10.0f32.powf((target_rms_db - rms_db) / 20.0);
    let peak_cap = 27_550.0 / f32::from(peak);
    let gain = rms_gain.min(peak_cap).clamp(0.5, 16.0);

    // Если громкость уже в норме (±2 дБ), лишний раз не трогаем.
    if (0.8..=1.25).contains(&gain) {
        return samples.to_vec();
    }

    samples
        .iter()
        .map(|&s| {
            let v = f32::from(s) * gain / 32768.0;
            (soft_limit(v) * 32767.0).round().clamp(-32768.0, 32767.0) as i16
        })
        .collect()
}

/// Мягкий ограничитель для float-сигнала: линейный до ±0.9, плавно сжимает
/// пики выше 0.9 вместо жёсткого хрипящего клиппинга.
#[inline]
pub fn soft_limit(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.9 {
        x
    } else {
        let over = (a - 0.9) / 0.1;
        let limited = 0.9 + 0.1 * over.tanh();
        limited.copysign(x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn white_noise(n: usize, amp: f32, seed: &mut u32) -> Vec<i16> {
        (0..n)
            .map(|_| {
                *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let v = ((*seed >> 16) as f32 / 32768.0 - 1.0) * amp;
                (v * 32767.0) as i16
            })
            .collect()
    }

    #[test]
    fn enhancer_suppresses_steady_noise_and_low_vad() {
        let mut enh = SpeechEnhancer::new(0.85);
        let mut seed = 42;
        let warmup = white_noise(16_000, 0.05, &mut seed);
        let _ = enh.process(&warmup);
        let test = white_noise(16_000, 0.05, &mut seed);
        let (clean, prob) = enh.process(&test);
        assert_eq!(clean.len(), test.len());
        assert!(
            dbfs(&clean) < dbfs(&test) - 8.0,
            "шум не подавлен: было {:.1}, стало {:.1}",
            dbfs(&test),
            dbfs(&clean)
        );
        assert!(prob < 0.5, "белый шум дал высокую вероятность речи: {prob}");
    }

    #[test]
    fn normalize_lifts_quiet_speech_without_clipping() {
        let quiet: Vec<i16> = (0..16_000)
            .map(|i| {
                let s = (2.0 * std::f32::consts::PI * 300.0 * i as f32 / 16_000.0).sin();
                (s * 300.0) as i16 // ~-44 dBFS
            })
            .collect();
        let norm = normalize_speech(&quiet);
        let db = dbfs(&norm);
        assert!(
            db > -25.0 && db < -14.0,
            "ожидался ~-18..-20 dBFS, получили {db:.1}"
        );
        assert!(norm.iter().all(|s| s.unsigned_abs() < 32_000));
    }

    #[test]
    fn normalize_leaves_digital_silence_alone() {
        let silence = vec![0i16; 3200];
        assert_eq!(normalize_speech(&silence), silence);
    }
}

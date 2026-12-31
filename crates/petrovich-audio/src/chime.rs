//! Четыре локальных сигнала. В памяти хранится по одной форме волны
//! на событие, амплитуда выбирается перед отправкой в ALSA.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use crate::frontend::PlaybackHandle;
use petrovich_core::errors::Result;
use petrovich_core::ports::{ChimeSound, VolumeControl};

const RATE: u32 = 24_000;

pub struct LocalChime {
    playback: PlaybackHandle,
    volume: Arc<dyn VolumeControl>,
}

impl LocalChime {
    pub fn new(playback: PlaybackHandle, volume: Arc<dyn VolumeControl>) -> Self {
        Self { playback, volume }
    }

    pub fn for_current_generation(&self) -> Self {
        Self {
            playback: self.playback.for_current_generation(),
            volume: self.volume.clone(),
        }
    }

    fn gain(&self) -> f32 {
        let percent = self.volume.cached_percent().unwrap_or(100).clamp(1, 100);
        volume_gain(percent)
    }

    pub fn play_timed(&self, sound: ChimeSound) -> Result<Duration> {
        self.play_scaled(sound, 100)
    }

    pub fn play_volume(&self, percent: i32) -> Result<Duration> {
        let samples = apply_gain(volume_samples(percent), self.gain());
        let duration = self.playback.play_chime(samples, RATE);
        if duration.is_zero() {
            return Err(petrovich_core::Error::Hardware(
                "очередь звуков ALSA закрыта".into(),
            ));
        }
        Ok(duration)
    }

    pub fn play_scaled(&self, sound: ChimeSound, percent: u8) -> Result<Duration> {
        // Оповещения используют весь допустимый диапазон без изменения
        // системной громкости музыки и речи.
        let gain = match sound {
            ChimeSound::Alarm | ChimeSound::Timer => 2.5,
            _ => self.gain(),
        };
        let mut samples = apply_gain(samples(sound), gain);
        if percent < 100 {
            for s in &mut samples {
                *s = (i32::from(*s) * i32::from(percent) / 100) as i16;
            }
        }
        let duration = self.playback.play_chime(samples, RATE);
        if duration.is_zero() {
            return Err(petrovich_core::Error::Hardware(
                "очередь звуков ALSA закрыта".into(),
            ));
        }
        Ok(duration)
    }
}

/// Потолок цифрового сигнала. Оставляем запас, чтобы округление и
/// наложение с TTS не срезали вершины в щелчок.
const PEAK_CEILING: f32 = 0.92;

/// Компенсация тихого Master ограничена примерно 6 дБ.
pub fn volume_gain(percent: i32) -> f32 {
    let percent = percent.clamp(1, 100) as f32;
    (55.0 / percent).sqrt().clamp(1.0, 2.0)
}

/// Усиливает сигнал, но не даёт вершине выйти за [`PEAK_CEILING`].
/// Масштабируется весь сигнал целиком: форма и тембр сохраняются, вместо
/// жёсткого клиппинга, который добавляет в звук неприятные гармоники.
fn apply_gain(mut samples: Vec<i16>, gain: f32) -> Vec<i16> {
    let peak = samples
        .iter()
        .map(|s| i32::from(*s).unsigned_abs())
        .max()
        .unwrap_or(0) as f32;
    if peak == 0.0 {
        return samples;
    }
    let ceiling = PEAK_CEILING * f32::from(i16::MAX);
    let scale = gain.min(ceiling / peak);
    if (scale - 1.0).abs() < f32::EPSILON {
        return samples;
    }
    for sample in &mut samples {
        let scaled = (f32::from(*sample) * scale).round();
        *sample = scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
    }
    samples
}

/// Мягкий удар по резонатору. Близкие частоты дают естественное
/// биение, верхние частичные тона затухают быстрее основного.
/// Поворот фазового вектора избавляет от sin/exp на каждом отсчёте.
fn strike(out: &mut [f32], at_ms: usize, hz: f32, decay_ms: f32, amplitude: f32) {
    let rate = RATE as f32;
    let start = at_ms * RATE as usize / 1000;
    let slice = &mut out[start..];
    let len = slice.len();
    for (ratio, weight, sustain) in [
        (1.0, 0.76, 1.0),
        (1.006, 0.24, 0.82),
        (2.015, 0.23, 0.48),
        (3.87, 0.085, 0.26),
        (5.36, 0.035, 0.12),
    ] {
        let (sin, cos) = (std::f32::consts::TAU * hz * ratio / rate).sin_cos();
        let damp = (-1000.0 / (rate * decay_ms * sustain)).exp();
        let (sin, cos) = (sin * damp, cos * damp);
        let (mut x, mut y) = (weight * amplitude, 0.0);
        for (i, dst) in slice.iter_mut().enumerate() {
            let attack = (i as f32 / (rate * 0.009)).min(1.0);
            let tail = ((len - 1 - i) as f32 / (rate * 0.040)).min(1.0);
            let ramp = attack.min(tail);
            *dst += y * ramp * ramp * (3.0 - 2.0 * ramp);
            (x, y) = (x * cos - y * sin, x * sin + y * cos);
        }
    }
}

fn render(ms: usize, peak: f32, hits: &[(usize, f32, f32, f32)]) -> Vec<i16> {
    let mut mix = vec![0.0f32; ms * RATE as usize / 1000];
    for &(at, hz, decay, gain) in hits {
        strike(&mut mix, at, hz, decay, gain);
    }
    let max = mix.iter().fold(0.0f32, |p, v| p.max(v.abs()));
    let scale = peak * f32::from(i16::MAX) / max.max(f32::EPSILON);
    mix.into_iter()
        .map(|v| (v * scale).round() as i16)
        .collect()
}

/// Короткий мягкий отклик изменения громкости в том же тембре резонатора.
/// Высота плавно растёт от 0% (~330 Гц) к 100% (~880 Гц), поэтому уровень
/// ощущается на слух даже без взгляда на экран.
pub fn volume_samples(percent: i32) -> Vec<i16> {
    let pct = percent.clamp(0, 100) as f32 / 100.0;
    let hz = 330.0 * (880.0f32 / 330.0).powf(pct);
    render(85, 0.30, &[(0, hz, 28.0, 1.0)])
}

pub fn samples(sound: ChimeSound) -> Vec<i16> {
    // Короткое раскрытие при вызове и более низкий, приглушённый отклик при ошибке.
    static WAKE: LazyLock<Vec<i16>> = LazyLock::new(|| {
        render(
            215,
            0.39,
            &[(0, 568.0, 54.0, 0.78), (34, 852.0, 58.0, 0.55)],
        )
    });
    static ERROR: LazyLock<Vec<i16>> = LazyLock::new(|| {
        render(
            360,
            0.36,
            &[(0, 466.0, 73.0, 0.72), (99, 348.0, 88.0, 0.90)],
        )
    });
    // Два ясных удара у таймера. У будильника более плотный двойной пульс.
    static TIMER: LazyLock<Vec<i16>> = LazyLock::new(|| {
        render(
            1390,
            0.68,
            &[
                (0, 782.0, 230.0, 1.0),
                (382, 782.0, 310.0, 0.95),
                (396, 1173.0, 235.0, 0.30),
            ],
        )
    });
    static ALARM: LazyLock<Vec<i16>> = LazyLock::new(|| {
        render(
            2190,
            0.68,
            &[
                (0, 618.0, 220.0, 0.88),
                (220, 927.0, 265.0, 0.90),
                (960, 618.0, 285.0, 1.0),
                (1180, 927.0, 350.0, 1.0),
                (1194, 618.0, 330.0, 0.54),
            ],
        )
    });
    match sound {
        ChimeSound::Listening => WAKE.clone(),
        ChimeSound::Error => ERROR.clone(),
        ChimeSound::Timer => TIMER.clone(),
        ChimeSound::Alarm => ALARM.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_master_compensates_chime_but_not_above_ceiling() {
        assert!((volume_gain(100) - 1.0).abs() < 0.001);
        assert!(volume_gain(25) > volume_gain(60));
        assert!(volume_gain(25) <= 4.0);
        assert_eq!(volume_gain(7), 2.0);
        let scaled = apply_gain(vec![20_000, -20_000], 2.0);
        let peak = scaled.iter().map(|v| v.unsigned_abs()).max().unwrap();
        let ceiling = (PEAK_CEILING * f32::from(i16::MAX)).ceil() as u16;
        assert!(peak <= ceiling, "пик {peak} выше потолка {ceiling}");
        assert_eq!(scaled[0], -scaled[1], "форма сигнала должна сохраниться");
    }

    #[test]
    fn activation_is_short_and_alerts_are_sustained() {
        assert!(samples(ChimeSound::Listening).len() < RATE as usize / 4);
        for sound in [ChimeSound::Timer, ChimeSound::Alarm] {
            let pcm = apply_gain(samples(sound), 2.5);
            assert!(pcm.len() > RATE as usize);
            let peak = pcm.iter().map(|v| v.unsigned_abs()).max().unwrap();
            assert!((30_000..=30_150).contains(&peak));
            assert!(
                pcm.chunks(RATE as usize / 10)
                    .filter(|chunk| chunk.iter().any(|v| v.unsigned_abs() > 4000))
                    .count()
                    >= 7
            );
        }
    }

    #[test]
    fn all_chimes_are_audible_bounded_and_distinct() {
        let sounds = [
            ChimeSound::Listening,
            ChimeSound::Timer,
            ChimeSound::Alarm,
            ChimeSound::Error,
        ];
        for (i, s) in sounds.iter().enumerate() {
            let v = samples(*s);
            assert!(!v.is_empty());
            assert!(v.len() < RATE as usize * 4);
            assert_eq!(v[0], 0);
            assert_eq!(*v.last().unwrap(), 0);
            let peak = v.iter().map(|v| v.unsigned_abs()).max().unwrap();
            assert!(
                (5_000..=24_000).contains(&peak),
                "сигнал {s:?} должен быть слышимым, но не клипповать: {peak}"
            );
            for other in &sounds[i + 1..] {
                assert_ne!(v, samples(*other), "{s:?} и {other:?} звучат одинаково");
            }
        }
    }

    #[test]
    fn volume_tick_is_short_bounded_and_pitch_varies() {
        let low = volume_samples(10);
        let mid = volume_samples(50);
        let high = volume_samples(90);
        for v in [&low, &mid, &high] {
            assert!(!v.is_empty());
            assert!(v.len() < RATE as usize / 8);
            assert_eq!(v[0], 0);
            assert_eq!(*v.last().unwrap(), 0);
            let peak = v.iter().map(|s| s.unsigned_abs()).max().unwrap();
            assert!((4_000..=16_000).contains(&peak), "пик {peak}");
        }
        assert_ne!(low, mid);
        assert_ne!(mid, high);
    }
}

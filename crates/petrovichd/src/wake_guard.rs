//! Защита от ложных срабатываний слова активации.
//!
//! Детектор иногда принимает за «Петрович» реплику из телевизора, чужой
//! разговор или гул. Здесь три слоя защиты поверх порога модели.
//!
//! 1. **Уровень звука.** Уровень хотя бы 60 мс звука за 1,2 с перед срабатыванием должен быть
//!    громче шумовой полки на `wakeword.min_snr_db`. Если слово произнесли
//!    рядом, оно громче фона. Тихий гул и далёкий телевизор после усиления
//!    `gain` выглядят для модели похоже, но по уровню не проходят. Порог
//!    10 дБ взят из журнала Станции Мини 2 за 05–13.12.2026: у 96
//!    активаций с ответом запас был не меньше 13 дБ, а все 13 активаций
//!    ниже 13 дБ оказались ложными (тишина или неразборчивая речь).
//! 2. **Адаптивный порог.** Каждая ложная активация (после неё тишина,
//!    неразборчивая речь или фраза не к ассистенту) поднимает порог на
//!    `adaptive_step`, не выше `adaptive_max`. Надбавка линейно спадает за
//!    `adaptive_decay_s`. Ложные срабатывания идут сериями от одного
//!    источника, поэтому после первого детектор становится строже.
//!    Настоящий запрос сбрасывает надбавку.
//! 3. **Ночной режим** добавляет к порогу `night_boost`.
//!
//! Тишину после ложной активации обеспечивает демон. Здесь хранится только
//! признак того, что активация голосом ещё не подтверждена запросом.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use petrovich_core::config::WakewordConfig;
use serde::Serialize;

/// Порог не поднимается выше: уверенное «Петрович» у самой колонки должно
/// проходить даже на пике надбавки.
const THRESHOLD_CAP: f32 = 0.95;

/// Окно перед срабатыванием. Более старые звуки не подтверждают имя.
pub const LEVEL_WINDOW_MS: u64 = 1_200;

/// Высокая уверенность модели: не отбрасываем такой хит по `min_snr_db`,
/// чтобы тихий голос с дальнего угла комнаты срабатывал с первого раза.
const HIGH_CONFIDENCE_SCORE: f32 = 0.75;

/// Гистограмма уровня фона (шаг 1 дБ, -90..=0 dBFS) по каналу активации.
const NOISE_BINS: usize = 91;
const NOISE_WINDOW_FRAMES: usize = 100; // ~2 с при кадрах 20 мс

/// Уровни последних кадров перед срабатыванием и собственная шумовая полка
/// канала `VQE_OMNI` (не смешивается с усиленным ×50 каналом VAD).
pub struct LevelWindow {
    levels: VecDeque<(f32, usize)>,
    samples: usize,
    capacity: usize,
    noise_counts: [u16; NOISE_BINS],
    noise_window: VecDeque<u8>,
    noise_db: f32,
}

impl LevelWindow {
    /// Окно `LEVEL_WINDOW_MS` при данной частоте дискретизации.
    pub fn for_rate(sample_rate: u32) -> Self {
        Self::new((u64::from(sample_rate) * LEVEL_WINDOW_MS / 1000) as usize)
    }

    pub fn new(capacity_samples: usize) -> Self {
        Self {
            levels: VecDeque::new(),
            samples: 0,
            capacity: capacity_samples.max(1),
            noise_counts: [0; NOISE_BINS],
            noise_window: VecDeque::with_capacity(NOISE_WINDOW_FRAMES),
            noise_db: -65.0,
        }
    }

    pub fn push(&mut self, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        // Большой блок с одним щелчком не должен считаться целиком громким.
        let frame_samples =
            self.capacity * petrovich_audio::vad::FRAME_MS as usize / LEVEL_WINDOW_MS as usize;
        for frame in samples.chunks(frame_samples.max(1)) {
            let db = petrovich_audio::vad::dbfs(frame);
            self.levels.push_back((db, frame.len()));
            self.observe_noise(db);
        }
        self.samples += samples.len();
        while self.samples > self.capacity && self.levels.len() > 1 {
            if let Some((_, n)) = self.levels.pop_front() {
                self.samples -= n;
            }
        }
    }

    fn observe_noise(&mut self, db: f32) {
        let bin = (((db.clamp(-90.0, 0.0) + 90.0).round()) as usize).min(NOISE_BINS - 1);
        if self.noise_window.len() >= NOISE_WINDOW_FRAMES {
            if let Some(old) = self.noise_window.pop_front() {
                let c = &mut self.noise_counts[old as usize];
                *c = c.saturating_sub(1);
            }
        }
        self.noise_window.push_back(bin as u8);
        self.noise_counts[bin] = self.noise_counts[bin].saturating_add(1);
        if self.noise_window.len() >= NOISE_WINDOW_FRAMES / 4 {
            let total: u32 = self.noise_counts.iter().map(|&c| u32::from(c)).sum();
            let target = (total / 10).max(1);
            let mut seen = 0u32;
            for (i, &c) in self.noise_counts.iter().enumerate() {
                seen += u32::from(c);
                if seen >= target {
                    self.noise_db = (i as f32 - 90.0).clamp(-90.0, -20.0);
                    break;
                }
            }
        }
    }

    /// Шумовая полка канала активации (нижний дециль последних ~2 с).
    pub fn noise_db(&self) -> f32 {
        self.noise_db
    }

    /// Уровень, который суммарно превышен хотя бы 60 мс в окне.
    pub fn sustained_db(&self, rate: u32) -> Option<f32> {
        if self.levels.is_empty() {
            return None;
        }
        let mut frames: Vec<_> = self.levels.iter().copied().collect();
        frames.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        let mut remaining = rate as usize * 60 / 1000;
        for (db, len) in frames {
            if len >= remaining {
                return Some(db);
            }
            remaining -= len;
        }
        Some(-120.0)
    }

    pub fn clear(&mut self) {
        self.levels.clear();
        self.samples = 0;
    }
}

/// Почему активация признана ложной.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FalseWake {
    /// После срабатывания никто не заговорил.
    Silence,
    /// Речь была, но STT ничего не разобрал.
    Unclear,
    /// Фраза разобрана, но обращена не к ассистенту.
    NotAddressed,
}

impl FalseWake {
    fn label(self) -> &'static str {
        match self {
            Self::Silence => "тишина",
            Self::Unclear => "неразборчиво",
            Self::NotAddressed => "не к ассистенту",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct WakeStats {
    /// Срабатывания, прошедшие проверку уровня.
    pub accepted: u64,
    /// Срабатывания, отклонённые по уровню звука.
    pub quiet_rejected: u64,
    /// Активации, после которых запроса не было.
    pub false_wakes: u64,
    /// Активации, подтверждённые запросом.
    pub confirmed: u64,
}

pub struct WakeGuard {
    min_snr_db: f32,
    step: f32,
    max: f32,
    decay: Duration,
    night_boost: f32,
    boost: f32,
    boost_at: Instant,
    pending: bool,
    stats: WakeStats,
}

impl WakeGuard {
    pub fn new(cfg: &WakewordConfig, now: Instant) -> Self {
        let mut guard = Self {
            min_snr_db: 0.0,
            step: 0.0,
            max: 0.0,
            decay: Duration::from_secs(1),
            night_boost: 0.0,
            boost: 0.0,
            boost_at: now,
            pending: false,
            stats: WakeStats::default(),
        };
        guard.update_config(cfg);
        guard
    }

    pub fn update_config(&mut self, cfg: &WakewordConfig) {
        self.min_snr_db = cfg.min_snr_db.max(0.0);
        self.step = cfg.adaptive_step.max(0.0);
        self.max = cfg.adaptive_max.max(0.0);
        self.decay = Duration::from_secs(cfg.adaptive_decay_s.max(1));
        self.night_boost = cfg.night_boost.max(0.0);
        self.boost = self.boost.min(self.max);
    }

    /// Проверка уровня в момент срабатывания. `false` — срабатывание
    /// отклонено: звук не громче фона и модель недостаточно уверена.
    pub fn admit(&mut self, score: f32, peak_db: Option<f32>, noise_db: f32) -> bool {
        let ok = match peak_db {
            Some(peak) if self.min_snr_db > 0.0 => {
                if score >= HIGH_CONFIDENCE_SCORE {
                    peak > -85.0
                } else {
                    peak >= noise_db + self.min_snr_db
                }
            }
            _ => true,
        };
        if ok {
            self.stats.accepted += 1;
        } else {
            self.stats.quiet_rejected += 1;
        }
        ok
    }

    /// Активация голосом началась; итог станет известен после фразы.
    pub fn begin(&mut self) {
        self.pending = true;
    }

    /// Активация голосом ещё не подтверждена запросом.
    pub fn is_pending(&self) -> bool {
        self.pending
    }

    /// Человек действительно обратился к ассистенту: надбавка не нужна.
    pub fn confirm(&mut self, now: Instant) {
        if std::mem::take(&mut self.pending) {
            self.stats.confirmed += 1;
            if self.boost > 0.0 {
                tracing::info!("активация подтверждена: надбавка к порогу снята");
            }
            self.boost = 0.0;
            self.boost_at = now;
        }
    }

    /// Активация оказалась ложной. Возвращает `true`, если она была
    /// голосовой и ещё не подтверждённой.
    pub fn reject(&mut self, why: FalseWake, now: Instant) -> bool {
        if !std::mem::take(&mut self.pending) {
            return false;
        }
        self.stats.false_wakes += 1;
        if self.step > 0.0 {
            self.boost = (self.boost_now(now) + self.step).min(self.max);
            self.boost_at = now;
        }
        tracing::info!(
            "ложная активация ({}): надбавка к порогу {:.2}",
            why.label(),
            self.boost
        );
        true
    }

    /// Итог неизвестен (ошибка, кнопка, отмена): ничего не учитываем.
    pub fn abandon(&mut self) {
        self.pending = false;
    }

    pub fn boost_now(&self, now: Instant) -> f32 {
        if self.boost <= 0.0 {
            return 0.0;
        }
        let elapsed = now.saturating_duration_since(self.boost_at).as_secs_f32();
        let left = 1.0 - elapsed / self.decay.as_secs_f32();
        (self.boost * left).max(0.0)
    }

    /// Действующий порог детектора.
    pub fn threshold(&self, base: f32, night: bool, now: Instant) -> f32 {
        if base >= THRESHOLD_CAP {
            return base;
        }
        let night = if night { self.night_boost } else { 0.0 };
        (base + self.boost_now(now) + night).min(THRESHOLD_CAP)
    }

    pub fn stats(&self) -> &WakeStats {
        &self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> WakewordConfig {
        WakewordConfig {
            min_snr_db: 6.0,
            adaptive_step: 0.1,
            adaptive_max: 0.3,
            adaptive_decay_s: 100,
            night_boost: 0.1,
            ..WakewordConfig::default()
        }
    }

    #[test]
    fn quiet_trigger_is_rejected_unless_high_confidence() {
        let mut g = WakeGuard::new(&cfg(), Instant::now());
        assert!(!g.admit(0.55, Some(-58.0), -60.0));
        assert!(g.admit(0.55, Some(-40.0), -60.0));
        // Уверенное распознавание (0.91) с дальнего расстояния проходит даже при малом SNR.
        assert!(g.admit(0.91, Some(-56.7), -66.0));
        assert_eq!(g.stats().quiet_rejected, 1);
        assert_eq!(g.stats().accepted, 2);
    }

    /// Точки из журнала Станции Мини 2: тихий голос из комнаты проходит,
    /// а слабые пограничные срабатывания близко к шумовой полке отсекаются.
    #[test]
    fn default_level_check_matches_device_log() {
        let mut g = WakeGuard::new(&WakewordConfig::default(), Instant::now());
        assert!(g.admit(0.58, Some(-56.5), -66.0));
        assert!(g.admit(0.91, Some(-56.7), -66.0));
        assert!(!g.admit(0.55, Some(-65.0), -68.0));
        assert!(!g.admit(0.52, Some(-78.0), -82.0));
    }

    #[test]
    fn level_check_can_be_disabled() {
        let mut c = cfg();
        c.min_snr_db = 0.0;
        let mut g = WakeGuard::new(&c, Instant::now());
        assert!(g.admit(0.5, Some(-60.0), -60.0));
        // Без замера уровня проверять нечего.
        let mut g = WakeGuard::new(&cfg(), Instant::now());
        assert!(g.admit(0.5, None, -60.0));
    }

    #[test]
    fn false_wakes_raise_threshold_up_to_cap_and_decay() {
        let t0 = Instant::now();
        let mut g = WakeGuard::new(&cfg(), t0);
        for _ in 0..5 {
            g.begin();
            assert!(g.reject(FalseWake::Silence, t0));
        }
        assert!((g.threshold(0.4, false, t0) - 0.7).abs() < 1e-4);
        let half = t0 + Duration::from_secs(50);
        assert!((g.threshold(0.4, false, half) - 0.55).abs() < 1e-3);
        let gone = t0 + Duration::from_secs(100);
        assert!((g.threshold(0.4, false, gone) - 0.4).abs() < 1e-4);
        assert_eq!(g.stats().false_wakes, 5);
    }

    #[test]
    fn genuine_request_clears_boost() {
        let t0 = Instant::now();
        let mut g = WakeGuard::new(&cfg(), t0);
        g.begin();
        g.reject(FalseWake::Unclear, t0);
        g.begin();
        g.confirm(t0);
        assert!((g.threshold(0.4, false, t0) - 0.4).abs() < 1e-4);
        assert_eq!(g.stats().confirmed, 1);
    }

    #[test]
    fn only_pending_voice_activation_is_counted() {
        let t0 = Instant::now();
        let mut g = WakeGuard::new(&cfg(), t0);
        // Кнопка и follow-up не начинают проверку.
        assert!(!g.reject(FalseWake::Silence, t0));
        g.begin();
        g.abandon();
        assert!(!g.reject(FalseWake::Silence, t0));
        assert_eq!(g.stats().false_wakes, 0);
        assert!((g.threshold(0.4, false, t0) - 0.4).abs() < 1e-4);
    }

    #[test]
    fn night_and_cap() {
        let t0 = Instant::now();
        let mut g = WakeGuard::new(&cfg(), t0);
        assert!((g.threshold(0.4, true, t0) - 0.5).abs() < 1e-4);
        for _ in 0..3 {
            g.begin();
            g.reject(FalseWake::NotAddressed, t0);
        }
        assert!((g.threshold(0.7, true, t0) - THRESHOLD_CAP).abs() < 1e-4);
        // Порог выше предела не трогаем.
        assert!((g.threshold(0.97, true, t0) - 0.97).abs() < 1e-4);
    }

    #[test]
    fn level_window_ignores_clicks_and_old_sounds() {
        let mut w = LevelWindow::for_rate(16000);
        let mut block = vec![0; 3200];
        block[500] = 32000;
        w.push(&block);
        assert!(w.sustained_db(16000).unwrap() < -90.0);
        w.push(&[1000; 1600]);
        assert!(w.sustained_db(16000).unwrap() > -40.0);
        w.push(&[0; 19200]);
        assert!(w.sustained_db(16000).unwrap() < -90.0);
        w.clear();
        assert_eq!(w.sustained_db(16000), None);
    }
}

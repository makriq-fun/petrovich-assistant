//! Часы Мини 2: по одному sysfs-светодиоду на сегмент,
//! `mini2:white:clock{A..G}{1..4}`, двоеточие PLUS1/PLUS2.
//!
//! Яркость двоеточия задаётся отдельно, поэтому его можно плавно гасить, а
//! не переключать рывком раз в секунду.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use petrovich_core::profile::HardwareProfile;

pub const DEFAULT_LED_DIR: &str = "/sys/class/leds/";

const DIGITS: [u8; 10] = [0x3f, 0x06, 0x5b, 0x4f, 0x66, 0x6d, 0x7d, 0x07, 0x7f, 0x6f];
const SEGS: usize = 7;

pub struct Clock {
    segments: Vec<File>,
    colon: Vec<File>,
    degree: Option<File>,
    minus: Option<File>,
    last_aux: [u8; 2],
    last: Vec<u8>,
    level: u8,
    enabled: bool,
    initialized: bool,
}

impl Clock {
    pub fn open(profile: &HardwareProfile, dir: &Path, brightness: f32) -> Self {
        let prefix = profile.clock_dir.rsplit('/').next().unwrap_or("clock");
        let mut segments = Vec::new();
        let mut paths: Vec<PathBuf> = Vec::new();
        for digit in 0..4 {
            for seg in 0..SEGS {
                paths.push(
                    dir.join(format!("{prefix}{}", profile.segment_name(digit, seg)))
                        .join("brightness"),
                );
            }
        }
        for p in &paths {
            match OpenOptions::new().write(true).open(p) {
                Ok(f) => segments.push(f),
                Err(_) => {
                    tracing::info!("часы: нет {}", p.display());
                    return Self::disabled();
                }
            }
        }
        let mut colon = Vec::new();
        for name in profile.clock_colon {
            let p = dir.join(format!("{prefix}{name}")).join("brightness");
            match OpenOptions::new().write(true).open(&p) {
                Ok(f) => colon.push(f),
                Err(_) => {
                    tracing::info!("часы: нет {}", p.display());
                    return Self::disabled();
                }
            }
        }
        // Вспомогательные сегменты: DEGREE и MINUS. Они нужны погоде и
        // отрицательным значениям, поэтому держим их открытыми.
        let mut aux = Vec::new();
        for name in profile.clock_aux {
            let p = dir.join(format!("{prefix}{name}")).join("brightness");
            match OpenOptions::new().write(true).open(p) {
                Ok(mut f) => {
                    let _ = f.write_all(b"0");
                    aux.push(Some(f));
                }
                Err(_) => aux.push(None),
            }
        }
        let mut aux = aux.into_iter();
        let degree = aux.next().flatten();
        let minus = aux.next().flatten();
        let level = (brightness.clamp(0.0, 1.0) * 255.0).round() as u8;
        Self {
            last: vec![0; segments.len() + colon.len()],
            segments,
            colon,
            degree,
            minus,
            last_aux: [0; 2],
            level,
            enabled: true,
            initialized: false,
        }
    }

    fn disabled() -> Self {
        Self {
            segments: Vec::new(),
            colon: Vec::new(),
            degree: None,
            minus: None,
            last_aux: [0; 2],
            last: Vec::new(),
            level: 0,
            enabled: false,
            initialized: false,
        }
    }

    /// Управляет вспомогательными светодиодами «градус» и «минус».
    pub fn set_aux(&mut self, degree: bool, minus: bool) -> Result<()> {
        for ((file, on), last) in [(&mut self.degree, degree), (&mut self.minus, minus)]
            .into_iter()
            .zip(&mut self.last_aux)
        {
            let level = if on { self.level } else { 0 };
            if level != *last {
                if let Some(f) = file {
                    store(f, level.to_string().as_bytes())?;
                }
                *last = level;
            }
        }
        Ok(())
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn level(&self) -> u8 {
        self.level
    }

    pub fn set_brightness(&mut self, brightness: f32) {
        self.level = (brightness.clamp(0.0, 1.0) * 255.0).round() as u8;
    }

    /// Показывает произвольные маски цифр. `colon_level` — яркость
    /// двоеточия, `level` — яркость сегментов.
    pub fn set_levels(&mut self, bytes: &[u8; 4], colon_level: u8, level: u8) -> Result<()> {
        self.set_aux(false, false)?;
        self.render_segments(bytes, colon_level, level)
    }

    fn render_segments(&mut self, bytes: &[u8; 4], colon_level: u8, level: u8) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let first = !self.initialized;
        for (i, f) in self.segments.iter_mut().enumerate() {
            let v = if bytes[i / SEGS] & (1 << (i % SEGS)) != 0 {
                level
            } else {
                0
            };
            if first || v != self.last[i] {
                store(f, v.to_string().as_bytes())?;
                self.last[i] = v;
            }
        }
        let off = self.segments.len();
        for (j, f) in self.colon.iter_mut().enumerate() {
            let v = colon_level;
            if first || v != self.last[off + j] {
                store(f, v.to_string().as_bytes())?;
                self.last[off + j] = v;
            }
        }
        self.initialized = true;
        Ok(())
    }

    /// Показывает маски с текущей яркостью.
    pub fn set_masks(&mut self, masks: &[u8; 4], colon_on: bool) -> Result<()> {
        let colon = if colon_on { self.level } else { 0 };
        self.set_levels(masks, colon, self.level)
    }

    fn set_digits(&mut self, digits: &[u8; 4], colon_level: u8, level: u8) -> Result<()> {
        let masks = [
            DIGITS[(digits[0] as usize).min(9)],
            DIGITS[(digits[1] as usize).min(9)],
            DIGITS[(digits[2] as usize).min(9)],
            DIGITS[(digits[3] as usize).min(9)],
        ];
        self.set_levels(&masks, colon_level, level)
    }

    /// Показывает HH:MM.
    pub fn show_time(&mut self, hour: u32, minute: u32, colon: bool) -> Result<()> {
        let level = if colon { self.level } else { 0 };
        self.show_time_level(hour, minute, level)
    }

    /// Показывает HH:MM с заданной яркостью двоеточия: нужно для плавного
    /// мигания.
    pub fn show_time_level(&mut self, hour: u32, minute: u32, colon_level: u8) -> Result<()> {
        let bytes = [
            ((hour / 10) % 10) as u8,
            (hour % 10) as u8,
            ((minute / 10) % 10) as u8,
            (minute % 10) as u8,
        ];
        self.set_digits(&bytes, colon_level, self.level)
    }

    /// Показывает MM:SS, для значений от 100 минут — HH:MM.
    pub fn show_timer(&mut self, seconds: u64) -> Result<()> {
        let (left, right) = if seconds < 6_000 {
            (seconds / 60, seconds % 60)
        } else {
            ((seconds / 3_600).min(99), seconds / 60 % 60)
        };
        self.show_time(left as u32, right as u32, true)
    }

    /// Громкость без двоеточия и букв. Ей соответствует дуга на кольце.
    pub fn show_volume(&mut self, percent: i32) -> Result<()> {
        let p = percent.clamp(0, 100) as u8;
        self.set_masks(
            &[
                0,
                if p == 100 { digit_mask(1) } else { 0 },
                if p >= 10 { digit_mask(p / 10 % 10) } else { 0 },
                digit_mask(p % 10),
            ],
            false,
        )
    }

    /// Пульсируют все цифры, время остаётся читаемым на минимуме.
    pub fn show_alert(&mut self, hour: u32, minute: u32, intensity: f32) -> Result<()> {
        let level = (self.level as f32 * intensity.clamp(0.35, 1.0)).round() as u8;
        let level = level.max(self.level.min(1));
        self.set_digits(
            &[
                (hour / 10) as u8,
                (hour % 10) as u8,
                (minute / 10) as u8,
                (minute % 10) as u8,
            ],
            level,
            level,
        )
    }

    pub fn all_off(&mut self) -> Result<()> {
        self.set_levels(&[0; 4], 0, 0)
    }

    /// Температура: знак, цифры и градус.
    pub fn show_temperature(&mut self, celsius: f32) -> Result<()> {
        let t = celsius.round().clamp(-99.0, 99.0) as i32;
        let abs = t.unsigned_abs() as u8;
        let masks = [
            if t < 0 && self.minus.is_none() {
                0x40
            } else {
                0
            },
            if abs >= 10 { digit_mask(abs / 10) } else { 0 },
            digit_mask(abs % 10),
            if self.degree.is_none() { 0x63 } else { 0 },
        ];
        self.set_aux(true, t < 0)?;
        self.render_segments(&masks, 0, self.level)
    }

    /// Позиция воспроизведения MM:SS; для длинных записей — часы и минуты.
    pub fn show_position(&mut self, position_s: u64) -> Result<()> {
        let secs = position_s % 86_400;
        let a = if secs >= 3_600 {
            secs / 3_600
        } else {
            secs / 60
        };
        let b = if secs >= 3_600 {
            (secs % 3_600) / 60
        } else {
            secs % 60
        };
        let a = a.min(99) as u8;
        let b = b.min(99) as u8;
        let bytes = [(a / 10) % 10, a % 10, (b / 10) % 10, b % 10];
        self.set_digits(&bytes, self.level, self.level)
    }
}

fn store(f: &mut File, value: &[u8]) -> std::io::Result<()> {
    let regular = f.metadata().map(|m| m.is_file()).unwrap_or(false);
    if regular {
        f.seek(SeekFrom::Start(0))?;
    }
    f.write_all(value)?;
    if regular {
        f.set_len(value.len() as u64)?;
    }
    f.flush()
}

/// Глифы цифр для тестов/диагностики.
pub fn digit_mask(d: u8) -> u8 {
    DIGITS[(d as usize).min(9)]
}

/// Собирает пути сегментов для тестов.
pub fn clock_paths(profile: &HardwareProfile, dir: &Path) -> HashMap<String, PathBuf> {
    let prefix = profile.clock_dir.rsplit('/').next().unwrap_or("clock");
    let mut out = HashMap::new();
    for d in 0..4 {
        for s in 0..SEGS {
            let name = profile.segment_name(d, s);
            out.insert(
                name.clone(),
                dir.join(format!("{prefix}{name}")).join("brightness"),
            );
        }
    }
    for c in profile.clock_colon.iter().chain(profile.clock_aux) {
        out.insert(
            (*c).to_owned(),
            dir.join(format!("{prefix}{c}")).join("brightness"),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use petrovich_core::profile::MINI2;

    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (_, p) in clock_paths(&MINI2, d.path()) {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "0").unwrap();
        }
        d
    }

    fn read(d: &tempfile::TempDir, n: &str) -> u8 {
        let paths = clock_paths(&MINI2, d.path());
        std::fs::read_to_string(&paths[n])
            .unwrap()
            .trim()
            .parse::<u8>()
            .unwrap()
    }

    #[test]
    fn shows_time_on_segments() {
        let d = tree();
        let mut c = Clock::open(&MINI2, d.path(), 1.0);
        assert!(c.enabled());
        c.show_time(12, 34, true).unwrap();
        // «1» = b+c, «2» = a+b+d+e+g, «3» = a+b+c+d+g, «4» = b+c+f+g.
        assert_eq!(read(&d, "A1"), 0);
        assert_ne!(read(&d, "B1"), 0);
        assert_ne!(read(&d, "C1"), 0);
        assert_eq!(read(&d, "A2"), 255);
        assert_eq!(read(&d, "PLUS1"), 255);
    }

    #[test]
    fn timer_preserves_seconds_beyond_one_minute() {
        let d = tree();
        let mut c = Clock::open(&MINI2, d.path(), 1.0);
        c.show_timer(65).unwrap();
        // 65 секунд → 01:05.
        assert_eq!(read(&d, "A1"), 255);
        assert_eq!(read(&d, "A2"), 0);
        assert_eq!(read(&d, "B2"), 255);
        assert_eq!(read(&d, "G4"), 255);
        assert_eq!(read(&d, "B4"), 0);
    }

    #[test]
    fn short_timer_shows_seconds() {
        let d = tree();
        let mut c = Clock::open(&MINI2, d.path(), 1.0);
        c.show_timer(42).unwrap();
        // 42 секунды → 00:42.
        assert_eq!(read(&d, "A3"), 0);
        assert_eq!(read(&d, "B3"), 255);
        assert_eq!(read(&d, "A4"), 255);
    }

    #[test]
    fn volume_is_shown_without_colon() {
        let d = tree();
        let mut c = Clock::open(&MINI2, d.path(), 1.0);
        c.show_volume(55).unwrap();
        assert_eq!(read(&d, "A1"), 0);
        assert_eq!(read(&d, "B1"), 0);
        assert_eq!(read(&d, "A3"), 255);
        assert_eq!(read(&d, "PLUS1"), 0);
        c.show_volume(100).unwrap();
        assert_eq!(read(&d, "A1"), 0);
        assert_eq!(read(&d, "B2"), 255);
    }

    #[test]
    fn timer_alert_stays_readable_at_minimum_brightness() {
        let d = tree();
        let mut c = Clock::open(&MINI2, d.path(), 1.0);
        c.show_alert(0, 0, 0.0).unwrap();
        for digit in 1..=4 {
            assert!(read(&d, &format!("A{digit}")) > 0);
            assert_eq!(read(&d, &format!("G{digit}")), 0);
        }
        let low = read(&d, "PLUS1");
        assert!(low > 0);
        c.show_alert(7, 30, 1.0).unwrap();
        assert_eq!(read(&d, "PLUS1"), 255);
        assert!(low < read(&d, "A2"));
        assert_eq!(read(&d, "D2"), 0);
    }

    #[test]
    fn colon_level_is_smoothly_adjustable() {
        let d = tree();
        let mut c = Clock::open(&MINI2, d.path(), 1.0);
        c.set_levels(&[0; 4], 200, 255).unwrap();
        assert_eq!(read(&d, "PLUS1"), 200);
        c.set_levels(&[0; 4], 40, 255).unwrap();
        assert_eq!(read(&d, "PLUS1"), 40);
        c.set_brightness(0.5);
        c.set_levels(&[digit_mask(8); 4], 0, c.level()).unwrap();
        assert_eq!(read(&d, "A1"), 128);
    }

    #[test]
    fn changing_from_weather_clears_the_degree_and_minus_segments() {
        let d = tree();
        let mut clock = Clock::open(&MINI2, d.path(), 1.0);
        clock.show_temperature(-7.0).unwrap();
        assert_eq!(read(&d, "DEGREE"), 255);
        assert_eq!(read(&d, "MINUS"), 255);
        clock.show_time(12, 34, true).unwrap();
        assert_eq!(read(&d, "DEGREE"), 0);
        assert_eq!(read(&d, "MINUS"), 0);
    }

    #[test]
    fn missing_panel_is_disabled() {
        let d = tempfile::tempdir().unwrap();
        let c = Clock::open(&MINI2, d.path(), 1.0);
        assert!(!c.enabled());
    }
}

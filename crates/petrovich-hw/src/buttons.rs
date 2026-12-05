//! Кнопки через evdev (с распознаванием жестов по 3 сенсорным кнопкам)
//! и аппаратный мут микрофонов через GPIO.
//!
//! Раскладка Станции Мини 2 (слева направо):
//! `KEY_VOLUMEDOWN` (114) — `KEY_VOICECOMMAND` (582, центр) — `KEY_VOLUMEUP` (115).
//!
//! Жесты:
//! - свайп по всем 3 кнопкам влево (`+` → центр → `-`) → [`ButtonEvent::SwipeLeft`] (трек назад);
//! - свайп по всем 3 кнопкам вправо (`-` → центр → `+`) → [`ButtonEvent::SwipeRight`] (трек вперёд);
//! - короткое нажатие центральной кнопки → [`ButtonEvent::ActionShort`] (пауза / стоп оповещения);
//! - удержание центральной кнопки → [`ButtonEvent::ActionLong`] (вызов ассистента).

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

pub const KEY_VOLUMEDOWN: u16 = 114;
pub const KEY_VOLUMEUP: u16 = 115;
pub const KEY_MUTE: u16 = 113;
pub const KEY_VOICECOMMAND: u16 = 582;

/// Защита от дребезга коротких нажатий центральной кнопки.
const ACTION_DEBOUNCE: Duration = Duration::from_millis(350);
/// Максимальная пауза между касанием боковой кнопки и переходом на центр в свайпе.
const SWIPE_STEP_MS: u64 = 260;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonEvent {
    /// Короткое нажатие центральной кнопки: пауза/продолжить медиа или стоп оповещения.
    ActionShort,
    /// Длинное удержание центральной кнопки: вызов ассистента.
    ActionLong,
    /// Проведение пальцем по всем 3 кнопкам влево: предыдущий трек.
    SwipeLeft,
    /// Проведение пальцем по всем 3 кнопкам вправо: следующий трек.
    SwipeRight,
    VolumeUp,
    VolumeDown,
    Mute(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchKey {
    Left,
    Center,
    Right,
    Mute,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwipeDir {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Idle,
    PendingVol {
        key: TouchKey,
        pressed_at: Instant,
        deadline: Instant,
    },
    SwipeMid {
        dir: SwipeDir,
        deadline: Instant,
    },
    CenterHeld {
        deadline: Instant,
        long_fired: bool,
    },
}

/// Детерминированный автомат жестов для 3 сенсорных кнопок.
pub struct GestureRecognizer {
    long_press: Duration,
    swipe_window: Duration,
    step_window: Duration,
    state: State,
    last_action: Option<Instant>,
}

impl GestureRecognizer {
    pub fn new(long_press_ms: u64, swipe_window_ms: u64) -> Self {
        let swipe_window = Duration::from_millis(swipe_window_ms.clamp(250, 3_000));
        let step_window = Duration::from_millis(SWIPE_STEP_MS).min(swipe_window);
        Self {
            long_press: Duration::from_millis(long_press_ms.clamp(200, 3_000)),
            swipe_window,
            step_window,
            state: State::Idle,
            last_action: None,
        }
    }

    /// Ближайший момент времени, когда нужно вызвать [`Self::tick`].
    pub fn next_deadline(&self) -> Option<Instant> {
        match self.state {
            State::Idle => None,
            State::PendingVol { deadline, .. } | State::SwipeMid { deadline, .. } => Some(deadline),
            State::CenterHeld {
                deadline,
                long_fired: false,
            } => Some(deadline),
            State::CenterHeld {
                long_fired: true, ..
            } => None,
        }
    }

    /// Обрабатывает истечение таймеров (длинное удержание, отложенная громкость, таймаут свайпа).
    pub fn tick(&mut self, now: Instant) -> Vec<ButtonEvent> {
        let mut out = Vec::new();
        match self.state {
            State::Idle => {}
            State::PendingVol { key, deadline, .. } if now >= deadline => {
                out.push(vol_event(key));
                self.state = State::Idle;
            }
            State::SwipeMid { deadline, .. } if now >= deadline => {
                self.state = State::Idle;
            }
            State::CenterHeld {
                deadline,
                long_fired: false,
            } if now >= deadline => {
                self.state = State::CenterHeld {
                    deadline,
                    long_fired: true,
                };
                self.last_action = Some(now);
                out.push(ButtonEvent::ActionLong);
            }
            _ => {}
        }
        out
    }

    /// Обрабатывает нажатие (`pressed = true`) или отпускание (`pressed = false`).
    pub fn on_key(&mut self, key: TouchKey, pressed: bool, now: Instant) -> Vec<ButtonEvent> {
        let mut out = self.tick(now);
        if key == TouchKey::Mute {
            if pressed {
                out.push(ButtonEvent::Mute(true));
            }
            return out;
        }
        if pressed {
            match self.state {
                State::Idle => match key {
                    TouchKey::Left | TouchKey::Right => {
                        self.state = State::PendingVol {
                            key,
                            pressed_at: now,
                            deadline: now + self.step_window,
                        };
                    }
                    TouchKey::Center => {
                        self.state = State::CenterHeld {
                            deadline: now + self.long_press,
                            long_fired: false,
                        };
                    }
                    TouchKey::Mute => {}
                },
                State::PendingVol {
                    key: prev,
                    pressed_at,
                    ..
                } => match (prev, key) {
                    (TouchKey::Left, TouchKey::Center) => {
                        self.state = State::SwipeMid {
                            dir: SwipeDir::Right,
                            deadline: pressed_at + self.swipe_window,
                        };
                    }
                    (TouchKey::Right, TouchKey::Center) => {
                        self.state = State::SwipeMid {
                            dir: SwipeDir::Left,
                            deadline: pressed_at + self.swipe_window,
                        };
                    }
                    (_, TouchKey::Left | TouchKey::Right) => {
                        out.push(vol_event(prev));
                        self.state = State::PendingVol {
                            key,
                            pressed_at: now,
                            deadline: now + self.step_window,
                        };
                    }
                    _ => {}
                },
                State::SwipeMid { dir, .. } => match (dir, key) {
                    (SwipeDir::Right, TouchKey::Right) => {
                        self.state = State::Idle;
                        out.push(ButtonEvent::SwipeRight);
                    }
                    (SwipeDir::Left, TouchKey::Left) => {
                        self.state = State::Idle;
                        out.push(ButtonEvent::SwipeLeft);
                    }
                    (_, TouchKey::Left | TouchKey::Right) => {
                        self.state = State::PendingVol {
                            key,
                            pressed_at: now,
                            deadline: now + self.step_window,
                        };
                    }
                    (_, TouchKey::Center) => {
                        // Повторный контакт центра в процессе свайпа: остаёмся в SwipeMid.
                    }
                    (_, TouchKey::Mute) => {}
                },
                State::CenterHeld { .. } => {
                    // Повторное событие или соседняя кнопка при удержании центра.
                }
            }
        } else {
            // Отпускание кнопки (`value == 0`).
            if key == TouchKey::Center {
                if let State::CenterHeld { long_fired, .. } = self.state {
                    self.state = State::Idle;
                    if !long_fired && accept_action(&mut self.last_action, now) {
                        out.push(ButtonEvent::ActionShort);
                    }
                }
            }
        }
        out
    }
}

fn vol_event(key: TouchKey) -> ButtonEvent {
    match key {
        TouchKey::Left => ButtonEvent::VolumeDown,
        TouchKey::Right => ButtonEvent::VolumeUp,
        TouchKey::Center => ButtonEvent::ActionShort,
        TouchKey::Mute => ButtonEvent::Mute(true),
    }
}

/// Ищет evdev-узел по имени в `/proc/bus/input/devices`.
pub fn find_event_node(name: &str, devices: &str) -> Option<PathBuf> {
    for block in devices.split("\n\n") {
        let mut this_name = "";
        let mut handler = None;
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("N: Name=") {
                this_name = rest.trim().trim_matches('"');
            }
            if let Some(rest) = line.strip_prefix("H: Handlers=") {
                handler = rest
                    .split_whitespace()
                    .find(|h| h.starts_with("event"))
                    .map(str::to_owned);
            }
        }
        if this_name == name {
            if let Some(h) = handler {
                return Some(PathBuf::from("/dev/input").join(h));
            }
        }
    }
    None
}

#[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
const EVENT_LEN: usize = if cfg!(target_arch = "arm") { 16 } else { 24 };
#[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
const EVENT_LEN: usize = 24;

/// Разбирает `struct input_event` текущей архитектуры.
pub fn parse_event(bytes: &[u8]) -> Option<(u16, u16, i32)> {
    if bytes.len() < EVENT_LEN {
        return None;
    }
    let (type_, code, value) = if cfg!(target_pointer_width = "32") {
        (
            u16::from_le_bytes([bytes[8], bytes[9]]),
            u16::from_le_bytes([bytes[10], bytes[11]]),
            i32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
        )
    } else {
        (
            u16::from_le_bytes([bytes[16], bytes[17]]),
            u16::from_le_bytes([bytes[18], bytes[19]]),
            i32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]),
        )
    };
    Some((type_, code, value))
}

fn map_key(code: u16, action_key: u16) -> Option<TouchKey> {
    if code == action_key || code == KEY_VOICECOMMAND {
        Some(TouchKey::Center)
    } else if code == KEY_VOLUMEUP {
        Some(TouchKey::Right)
    } else if code == KEY_VOLUMEDOWN {
        Some(TouchKey::Left)
    } else if code == KEY_MUTE {
        Some(TouchKey::Mute)
    } else {
        None
    }
}

/// Запускает поток чтения кнопок и распознавания жестов. Ошибки оборудования
/// только журналируются: без кнопок голосовой помощник продолжает работать.
pub fn start_buttons(
    device: Option<&str>,
    action_key: u16,
    long_press_ms: u64,
    swipe_window_ms: u64,
    tx: UnboundedSender<ButtonEvent>,
) {
    let Some(name) = device.map(str::to_owned) else {
        return;
    };
    let devices = std::fs::read_to_string("/proc/bus/input/devices").unwrap_or_default();
    let Some(path) = find_event_node(&name, &devices) else {
        tracing::warn!("кнопки: устройство {name} не найдено");
        return;
    };
    thread::Builder::new()
        .name("petrovich-buttons".into())
        .spawn(move || {
            let mut file = match File::open(&path) {
                Ok(f) => f,
                Err(e) => {
                    tracing::warn!("кнопки: {}: {e}", path.display());
                    return;
                }
            };
            let fd = file.as_raw_fd();
            let mut buf = [0u8; 64];
            let mut gestures = GestureRecognizer::new(long_press_ms, swipe_window_ms);
            loop {
                let timeout_ms = match gestures.next_deadline() {
                    Some(deadline) => deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis()
                        .min(i32::MAX as u128) as i32,
                    None => -1,
                };
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: валидный указатель на одиночный pollfd и открытый fd.
                let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    tracing::warn!("кнопки: poll: {err}");
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
                if rc == 0 {
                    for ev in gestures.tick(Instant::now()) {
                        if tx.send(ev).is_err() {
                            return;
                        }
                    }
                    continue;
                }
                match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let now = Instant::now();
                        for chunk in buf[..n].chunks_exact(EVENT_LEN) {
                            let Some((t, code, value)) = parse_event(chunk) else {
                                continue;
                            };
                            // Интересуют EV_KEY (t == 1), нажатие (1) и отпускание (0);
                            // автоповтор (2) игнорируем — удержание ведёт сам автомат.
                            if t != 1 || (value != 0 && value != 1) {
                                continue;
                            }
                            let Some(key) = map_key(code, action_key) else {
                                continue;
                            };
                            for ev in gestures.on_key(key, value == 1, now) {
                                if tx.send(ev).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        tracing::warn!("кнопки: чтение: {e}");
                        thread::sleep(Duration::from_millis(500));
                    }
                }
            }
        })
        .ok();
}

/// Опрашивает GPIO мута (активный низкий уровень) и сообщает изменения.
fn read_mute(path: &std::path::Path) -> Option<bool> {
    match std::fs::read_to_string(path).ok()?.trim() {
        "0" => Some(true),
        "1" => Some(false),
        _ => None,
    }
}

pub fn start_mute(gpio: Option<u32>, tx: UnboundedSender<ButtonEvent>) -> Option<bool> {
    let path = PathBuf::from(format!("/sys/class/gpio/gpio{}/value", gpio?));
    let initial = read_mute(&path);
    thread::Builder::new()
        .name("petrovich-mute".into())
        .spawn(move || {
            let mut last = initial;
            while !tx.is_closed() {
                if let Some(m) = read_mute(&path) {
                    if last != Some(m) {
                        last = Some(m);
                        if tx.send(ButtonEvent::Mute(m)).is_err() {
                            return;
                        }
                    }
                }
                thread::sleep(Duration::from_millis(400));
            }
        })
        .ok();
    initial
}

fn accept_action(last: &mut Option<Instant>, now: Instant) -> bool {
    if last.is_some_and(|t| now.saturating_duration_since(t) < ACTION_DEBOUNCE) {
        return false;
    }
    *last = Some(now);
    true
}

/// Проверка, что путь — символьное устройство (диагностика).
pub fn is_char_device(path: &std::path::Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.file_type().is_char_device())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_node_by_name() {
        let text = r#"I: Bus=0019 Vendor=0000 Product=0000 Version=0000
N: Name="sar0_pad0"
P: Phys=
H: Handlers=kbd event2

I: Bus=0000 Vendor=0000 Product=0000 Version=0000
N: Name="other"
H: Handlers=event3
"#;
        assert_eq!(
            find_event_node("sar0_pad0", text).unwrap(),
            PathBuf::from("/dev/input/event2")
        );
        assert!(find_event_node("missing", text).is_none());
    }

    #[test]
    fn rapid_action_presses_are_ignored() {
        let t0 = Instant::now();
        let mut last = None;
        assert!(accept_action(&mut last, t0));
        assert!(!accept_action(&mut last, t0 + Duration::from_millis(100)));
        assert!(!accept_action(&mut last, t0 + Duration::from_millis(300)));
        assert!(accept_action(&mut last, t0 + Duration::from_millis(400)));
    }

    #[test]
    fn parses_key_event_for_pointer_width() {
        let mut b = vec![0u8; EVENT_LEN];
        let off = if cfg!(target_pointer_width = "32") {
            8
        } else {
            16
        };
        b[off..off + 2].copy_from_slice(&1u16.to_le_bytes());
        b[off + 2..off + 4].copy_from_slice(&KEY_VOICECOMMAND.to_le_bytes());
        b[off + 4..off + 8].copy_from_slice(&1i32.to_le_bytes());
        assert_eq!(parse_event(&b), Some((1, KEY_VOICECOMMAND, 1)));
        assert_eq!(parse_event(&b[..4]), None);
    }

    #[test]
    fn center_short_press_emits_pause_and_long_hold_emits_assistant() {
        let mut g = GestureRecognizer::new(550, 900);
        let t0 = Instant::now();
        assert!(g.on_key(TouchKey::Center, true, t0).is_empty());
        assert_eq!(
            g.on_key(TouchKey::Center, false, t0 + Duration::from_millis(180)),
            vec![ButtonEvent::ActionShort]
        );

        let t1 = t0 + Duration::from_secs(1);
        assert!(g.on_key(TouchKey::Center, true, t1).is_empty());
        assert!(g.tick(t1 + Duration::from_millis(400)).is_empty());
        assert_eq!(
            g.tick(t1 + Duration::from_millis(550)),
            vec![ButtonEvent::ActionLong]
        );
        // Отпускание после длинного нажатия не должно повторно слать ActionShort.
        assert!(g
            .on_key(TouchKey::Center, false, t1 + Duration::from_millis(700))
            .is_empty());
    }

    #[test]
    fn swipe_right_and_left_across_three_buttons_suppress_volume() {
        let mut g = GestureRecognizer::new(550, 900);
        let t0 = Instant::now();
        // Свайп вправо: Left -> Center -> Right
        assert!(g.on_key(TouchKey::Left, true, t0).is_empty());
        assert!(g
            .on_key(TouchKey::Left, false, t0 + Duration::from_millis(70))
            .is_empty());
        assert!(g
            .on_key(TouchKey::Center, true, t0 + Duration::from_millis(130))
            .is_empty());
        assert!(g
            .on_key(TouchKey::Center, false, t0 + Duration::from_millis(200))
            .is_empty());
        assert_eq!(
            g.on_key(TouchKey::Right, true, t0 + Duration::from_millis(260)),
            vec![ButtonEvent::SwipeRight]
        );
        assert!(g
            .on_key(TouchKey::Right, false, t0 + Duration::from_millis(320))
            .is_empty());

        // Свайп влево: Right -> Center -> Left
        let t1 = t0 + Duration::from_secs(1);
        assert!(g.on_key(TouchKey::Right, true, t1).is_empty());
        assert!(g
            .on_key(TouchKey::Center, true, t1 + Duration::from_millis(120))
            .is_empty());
        assert_eq!(
            g.on_key(TouchKey::Left, true, t1 + Duration::from_millis(240)),
            vec![ButtonEvent::SwipeLeft]
        );
    }

    #[test]
    fn single_and_rapid_volume_taps_still_work() {
        let mut g = GestureRecognizer::new(550, 900);
        let t0 = Instant::now();
        assert!(g.on_key(TouchKey::Right, true, t0).is_empty());
        assert!(g
            .on_key(TouchKey::Right, false, t0 + Duration::from_millis(50))
            .is_empty());
        // Быстрое повторное нажатие сразу отдаёт первый шаг.
        assert_eq!(
            g.on_key(TouchKey::Right, true, t0 + Duration::from_millis(120)),
            vec![ButtonEvent::VolumeUp]
        );
        assert_eq!(
            g.tick(t0 + Duration::from_millis(500)),
            vec![ButtonEvent::VolumeUp]
        );
    }
}

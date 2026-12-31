//! Аппаратная индикация и ввод: светодиоды, часы, кнопки, мут.

pub mod buttons;
pub mod clock;
pub mod leds;
pub mod light;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use chrono::Timelike as _;
use petrovich_core::config::{HardwareConfig, IndicationConfig};
use petrovich_core::events::{AlarmEvent, TimerEvent, UiAlert, UiEvent, UiNotice, VoiceState};
use petrovich_core::profile::HardwareProfile;
use tokio::sync::mpsc;

pub use buttons::ButtonEvent;

pub struct Hardware {
    pub buttons: mpsc::UnboundedReceiver<ButtonEvent>,
    pub initial_mute: Option<bool>,
}

/// Запускает индикацию и ввод. Ошибки оборудования не фатальны: демон
/// продолжает голосовую работу, а диагностика сообщает причину.
pub fn start(
    profile: &'static HardwareProfile,
    cfg: &HardwareConfig,
    indication: &IndicationConfig,
    ui: mpsc::UnboundedReceiver<UiEvent>,
) -> Hardware {
    let (btn_tx, btn_rx) = mpsc::unbounded_channel();
    if cfg.buttons {
        let device = cfg
            .input_device
            .clone()
            .unwrap_or_else(|| profile.input_device.to_owned());
        buttons::start_buttons(
            Some(&device),
            cfg.action_key,
            cfg.long_press_ms,
            cfg.swipe_window_ms,
            btn_tx.clone(),
        );
    }
    let initial_mute = buttons::start_mute(cfg.mic_mute_gpio.or(profile.mute_gpio), btn_tx);
    let hardware = Hardware {
        buttons: btn_rx,
        initial_mute,
    };
    if !cfg.leds && !cfg.clock && !cfg.auto_brightness {
        tracing::info!("индикация выключена; UI-поток не запускается");
        return hardware;
    }
    let leds_on = cfg.leds;
    let clock_on = cfg.clock;
    let profile: &'static HardwareProfile = profile;
    let led_brightness = cfg.led_brightness;
    let clock_brightness = cfg.clock_brightness;
    let auto_brightness = cfg.auto_brightness;
    let light_sensor = cfg.light_sensor.clone();
    let night_brightness = cfg.night_brightness;
    let indication = indication.clone();
    // Светодиоды и часы — синхронные записи в sysfs каждые 20 мс. На
    // слабом ARM они не должны занимать потоки общего рантайма демона:
    // индикация живёт в собственном потоке с однопоточным рантаймом.
    if let Err(e) = std::thread::Builder::new()
        .name("petrovich-ui".into())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => {
                    rt.block_on(run_ui(
                        profile,
                        leds_on,
                        clock_on,
                        led_brightness,
                        clock_brightness,
                        auto_brightness,
                        light_sensor,
                        night_brightness,
                        indication,
                        ui,
                    ));
                }
                Err(e) => tracing::warn!("индикация: рантайм потока: {e:#}"),
            }
        })
    {
        tracing::warn!("индикация: поток не запущен: {e:#}");
    }
    hardware
}

// На четырёх цифрах всегда одно числовое значение. Новая подсказка
// заменяет предыдущую, поэтому за громкостью не всплывает старая погода.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Panel {
    Clock,
    Countdown(u64),
    Volume(i32),
    Temperature(f32),
    AlarmTime(u32, u32),
    Ringing(UiAlert),
}

#[derive(Default)]
struct Display {
    preview: Option<(Panel, tokio::time::Instant)>,
    timers: HashMap<u64, tokio::time::Instant>,
    alert: Option<(UiAlert, tokio::time::Instant)>,
}

impl Display {
    fn preview(&mut self, panel: Panel, until: tokio::time::Instant) {
        if self.alert.is_none() {
            self.preview = Some((panel, until));
        }
    }

    fn set_alert(&mut self, alert: Option<UiAlert>, now: tokio::time::Instant) {
        self.preview = None;
        if self.alert.map(|a| a.0) != alert {
            self.alert = alert.map(|a| (a, now));
        }
    }

    fn panel(&mut self, now: tokio::time::Instant) -> Panel {
        if let Some((alert, _)) = self.alert {
            return Panel::Ringing(alert);
        }
        if let Some((value, until)) = self.preview.take() {
            if now < until {
                self.preview = Some((value, until));
                return value;
            }
        }
        next_timer(&mut self.timers, now).map_or(Panel::Clock, Panel::Countdown)
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_ui(
    profile: &'static HardwareProfile,
    leds_on: bool,
    clock_on: bool,
    led_brightness: f32,
    clock_brightness: f32,
    auto_brightness: bool,
    light_sensor: Option<PathBuf>,
    night_brightness: f32,
    indication: IndicationConfig,
    mut ui: mpsc::UnboundedReceiver<UiEvent>,
) {
    let mut leds = if leds_on {
        match leds::Leds::open(
            profile,
            std::path::Path::new(leds::DEFAULT_LED_DIR),
            led_brightness,
        ) {
            Ok(l) => Some(l),
            Err(e) => {
                tracing::warn!("светодиоды: {e:#}");
                None
            }
        }
    } else {
        None
    };
    let mut clock = clock_on.then(|| {
        clock::Clock::open(
            profile,
            std::path::Path::new(clock::DEFAULT_LED_DIR),
            clock_brightness,
        )
    });
    if clock.as_ref().is_some_and(|c| !c.enabled()) {
        tracing::info!("часы не найдены; индикация времени отключена");
    }

    let mut night = false;
    let mut sensor = if auto_brightness {
        light::LightSensor::open(light_sensor.as_deref())
    } else {
        None
    };
    match (&sensor, auto_brightness) {
        (Some(s), _) => tracing::info!("датчик освещённости: {}", s.path().display()),
        (None, true) => {
            tracing::info!("датчик освещённости не найден; яркость фиксированная")
        }
        (None, false) => {}
    }

    let mut live = false;
    let mut state = VoiceState::Idle;
    let mut agent_color: Option<[u8; 3]> = None;
    let mut muted = false;
    let mut display = Display::default();
    let mut input_level = 0;
    let mut input_level_until = tokio::time::Instant::now();
    let mut notice: Option<(UiNotice, tokio::time::Instant)> = None;
    let mut playback_since = None;
    let hold = Duration::from_secs(indication.hold_s);
    let start = tokio::time::Instant::now();
    let mut last = start;
    let mut state_since = start;
    let mut light_target = 1.0f32;
    let mut light_factor = 1.0f32;
    let mut light_next = start;
    let mut shown = [[0.0f32; 3]; 6];
    let mut last_minute: Option<(u32, u32)> = None;
    let mut last_night_clock = night;
    let mut sleep_dur = Duration::from_millis(20);
    loop {
        if leds.is_none() && !clock.as_ref().is_some_and(clock::Clock::enabled) {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(sleep_dur) => {}
            ev = ui.recv() => {
                match ev {
                    None => return,
                    Some(UiEvent::Live(active)) => {
                        live = active;
                        notice = None;
                    }
                    Some(UiEvent::State(s)) => {
                        if state != s {
                            state = s;
                            state_since = tokio::time::Instant::now();
                            input_level = 0;
                            if state == VoiceState::Listening {
                                notice = None;
                            }
                        }
                    }
                    Some(UiEvent::Notice(n)) => {
                        notice = Some((n, tokio::time::Instant::now()));
                    }
                    Some(UiEvent::InputLevel(level)) => {
                        let now = tokio::time::Instant::now();
                        if state == VoiceState::Listening
                            && (level >= input_level || now >= input_level_until)
                        {
                            input_level = level;
                            input_level_until = now + Duration::from_millis(100);
                        }
                    }
                    Some(UiEvent::Alert(next)) => {
                        display.set_alert(next, tokio::time::Instant::now());
                        notice = None;
                    }
                    Some(UiEvent::Volume(v)) => {
                        display.preview(Panel::Volume(v), tokio::time::Instant::now() + Duration::from_millis(1500));
                    }
                    Some(UiEvent::Timer(TimerEvent::Started { id, deadline, .. })) => {
                        if indication.timer {
                            display.preview = None;
                            display.timers.insert(id, tokio::time::Instant::from_std(deadline));
                        }
                    }
                    Some(UiEvent::Timer(TimerEvent::Fired { id, .. } | TimerEvent::Cancelled { id })) => {
                        display.timers.remove(&id);
                    }
                    Some(UiEvent::Alarm(AlarmEvent::Started { hour, minute, .. })) => {
                        display.preview(Panel::AlarmTime(hour,minute), tokio::time::Instant::now()+Duration::from_secs(3));
                    }
                    Some(UiEvent::Alarm(AlarmEvent::Fired { .. })) => {}
                    Some(UiEvent::Emotion(e)) => {
                        notice = Some((UiNotice::Emotion(e), tokio::time::Instant::now()));
                    }
                    Some(UiEvent::Weather { temp_c, .. }) => {
                        if indication.weather {
                            display.preview(Panel::Temperature(temp_c), tokio::time::Instant::now()+hold);
                        }
                    }
                    Some(UiEvent::Playback { playing, .. }) => {
                        if playing && indication.playback {
                            playback_since.get_or_insert_with(tokio::time::Instant::now);
                        } else {
                            playback_since = None;
                        }
                    }
                    Some(UiEvent::PlaybackStopped) => playback_since = None,
                    Some(UiEvent::Night(active)) => night = active,
                    Some(UiEvent::Muted(m)) => muted = m,
                    Some(UiEvent::AgentColor(color)) => agent_color = color,
                }
            }
        }

        let now = tokio::time::Instant::now();
        let dt = now.duration_since(last).as_secs_f32().clamp(0.001, 0.2);
        last = now;
        let t = now.duration_since(start).as_secs_f32();
        let state_t = now.duration_since(state_since).as_secs_f32();

        if auto_brightness && now >= light_next {
            light_next = now + Duration::from_secs(1);
            if let Some(s) = sensor.as_mut() {
                if let Some(lux) = s.read() {
                    light_target = light::brightness_factor(lux, night_brightness);
                }
            }
        }
        let light_alpha = 1.0 - (-dt / 1.2).exp();
        light_factor += (light_target - light_factor) * light_alpha;

        if let Some((n, at)) = notice {
            if now.duration_since(at) > leds::notice_duration(n) {
                notice = None;
            }
        }
        let panel = display.panel(now);
        let alert_t = display
            .alert
            .map_or(0.0, |(_, at)| now.duration_since(at).as_secs_f32());
        let active_notice = notice.filter(|(n, _)| !live && show_notice(state, *n));
        let active_playback_glow = playback_since.filter(|at| now.duration_since(*at) < hold);
        let target = if let Panel::Ringing(alert) = panel {
            let kind = match alert {
                UiAlert::Timer => UiNotice::Timer,
                UiAlert::Alarm { .. } => UiNotice::Alarm,
            };
            leds::notice_colors(kind, alert_t)
        } else if muted {
            leds::mute_colors()
        } else if let Panel::Volume(percent) = panel {
            leds::volume_colors(percent)
        } else if let Some((n, at)) = active_notice {
            leds::notice_colors(n, now.duration_since(at).as_secs_f32())
        } else if state != VoiceState::Idle {
            let mut colors = leds::state_colors_for_agent(state, state_t, agent_color);
            if state == VoiceState::Listening && now < input_level_until {
                for channel in colors.iter_mut().flatten() {
                    *channel = channel.saturating_add(input_level.min(4) * 13);
                }
            }
            colors
        } else if let Panel::Temperature(temp) = panel {
            leds::weather_colors(temp, t)
        } else if let Some(at) = active_playback_glow {
            leds::playback_colors(now.duration_since(at).as_secs_f32())
        } else {
            leds::state_colors(VoiceState::Idle, t)
        };
        let alpha = 1.0 - (-dt / 0.06).exp();
        let mut animating = false;
        for i in 0..6 {
            for ch in 0..3 {
                let goal = f32::from(target[i][ch]);
                let next = shown[i][ch] + (goal - shown[i][ch]) * alpha;
                if (goal - next).abs() > 0.4 {
                    animating = true;
                }
                shown[i][ch] = if (goal - next).abs() <= 0.4 {
                    goal
                } else {
                    next
                };
            }
        }
        if let Some(l) = leds.as_mut() {
            l.set_brightness(
                (led_brightness
                    * if night {
                        night_brightness
                    } else {
                        light_factor
                    })
                .clamp(0.0, 1.0),
            );
            let out =
                shown.map(|pixel| pixel.map(|channel| channel.round().clamp(0.0, 255.0) as u8));
            if let Err(e) = l.set(&out) {
                tracing::warn!("светодиоды: {e:#}");
                leds = None;
            }
        }

        if let Some(c) = clock.as_mut().filter(|c| c.enabled()) {
            c.set_brightness(
                (clock_brightness
                    * if night {
                        night_brightness
                    } else {
                        light_factor
                    })
                .clamp(0.0, 1.0),
            );
            let r = match panel {
                Panel::Ringing(a) => {
                    last_minute = None;
                    let (h, m) = match a {
                        UiAlert::Timer => (0, 0),
                        UiAlert::Alarm { hour, minute } => (hour, minute),
                    };
                    c.show_alert(h, m, leds::alert_intensity(alert_t))
                }
                Panel::Volume(v) => {
                    last_minute = None;
                    c.show_volume(v)
                }
                Panel::Temperature(temp) => {
                    last_minute = None;
                    c.show_temperature(temp)
                }
                Panel::AlarmTime(h, m) => {
                    last_minute = None;
                    c.show_time(h, m, true)
                }
                Panel::Countdown(left) => {
                    last_minute = None;
                    c.show_timer(left)
                }
                Panel::Clock => {
                    let time = chrono::Local::now();
                    let hm = (time.hour(), time.minute());
                    let res = if last_minute != Some(hm)
                        || last_night_clock != night
                        || (light_target - light_factor).abs() > 0.005
                    {
                        c.show_time(hm.0, hm.1, true)
                    } else {
                        Ok(())
                    };
                    if res.is_ok() {
                        last_minute = Some(hm);
                        last_night_clock = night;
                    }
                    res
                }
            };
            if let Err(e) = r {
                tracing::warn!("часы: {e:#}");
                clock = None;
            }
        }

        let need_fast = animating
            || (light_target - light_factor).abs() > 0.005
            || state != VoiceState::Idle
            || active_notice.is_some()
            || active_playback_glow.is_some()
            || matches!(panel, Panel::Ringing(_) | Panel::Temperature(_));
        sleep_dur = if need_fast {
            Duration::from_millis(20)
        } else {
            Duration::from_millis(250)
        };
    }
}

fn show_notice(state: VoiceState, notice: UiNotice) -> bool {
    matches!(
        state,
        VoiceState::Idle | VoiceState::Thinking | VoiceState::Error
    ) && matches!(notice, UiNotice::Error | UiNotice::Emotion(_))
}

fn next_timer(
    timers: &mut HashMap<u64, tokio::time::Instant>,
    now: tokio::time::Instant,
) -> Option<u64> {
    timers.retain(|_, deadline| *deadline > now);
    let left = timers.values().min()?.duration_since(now);
    Some(left.as_secs() + u64::from(left.subsec_nanos() > 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    #[test]
    fn soonest_timer_remains_after_another_is_cancelled_or_expired() {
        let now = Instant::now();
        let mut timers = HashMap::from([
            (1, now + Duration::from_millis(1_100)),
            (2, now + Duration::from_secs(8)),
            (3, now + Duration::from_secs(15)),
        ]);
        assert_eq!(next_timer(&mut timers, now), Some(2));
        timers.remove(&2);
        assert_eq!(
            next_timer(&mut timers, now + Duration::from_secs(2)),
            Some(13)
        );
    }

    #[test]
    fn status_notices_do_not_cover_recording_or_speech() {
        for notice in [UiNotice::Done, UiNotice::Stopped, UiNotice::Error] {
            assert!(!show_notice(VoiceState::Listening, notice));
            assert!(!show_notice(VoiceState::Speaking, notice));
        }
        assert!(!show_notice(VoiceState::Listening, UiNotice::Listening));
        assert!(show_notice(VoiceState::Idle, UiNotice::Error));
    }

    #[test]
    fn one_preview_then_countdown_then_clock() {
        let mut d = Display::default();
        let now = Instant::now();
        d.timers.insert(1, now + Duration::from_secs(10));
        d.preview(Panel::Temperature(-5.0), now + Duration::from_secs(6));
        d.preview(Panel::Volume(32), now + Duration::from_secs(1));
        assert_eq!(d.panel(now), Panel::Volume(32));
        assert_eq!(d.panel(now + Duration::from_secs(1)), Panel::Countdown(9));
        d.set_alert(Some(UiAlert::Timer), now);
        d.preview(Panel::Volume(50), now + Duration::from_secs(2));
        assert_eq!(d.panel(now), Panel::Ringing(UiAlert::Timer));
        d.set_alert(None, now);
        assert_eq!(d.panel(now), Panel::Countdown(10));
        assert_eq!(d.panel(now + Duration::from_secs(10)), Panel::Clock);
    }
}

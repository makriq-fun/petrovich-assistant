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

    let mut state = VoiceState::Idle;
    let mut muted = false;
    let mut volume_percent = 0;
    let mut volume_until = tokio::time::Instant::now();
    let mut input_level = 0;
    let mut input_level_until = tokio::time::Instant::now();
    let mut alert = None;
    let mut notice: Option<(UiNotice, tokio::time::Instant)> = None;
    let mut timers = HashMap::new();
    let mut weather: Option<(f32, tokio::time::Instant)> = None;
    let mut glucose: Option<(f32, String, tokio::time::Instant)> = None;
    let mut playback: Option<(bool, String, u64, u64, tokio::time::Instant)> = None;
    let hold = Duration::from_secs(indication.hold_s);
    let mut alarm_time: Option<(u32, u32)> = None;
    let mut alarm_until = tokio::time::Instant::now();
    let start = tokio::time::Instant::now();
    let mut last = start;
    let mut state_since = start;
    let mut light_target = 1.0f32;
    let mut light_factor = 1.0f32;
    let mut light_next = start;
    let mut shown = [[0.0f32; 3]; 6];
    let mut interval = tokio::time::interval(Duration::from_millis(20));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if leds.is_none() && !clock.as_ref().is_some_and(clock::Clock::enabled) {
            return;
        }
        tokio::select! {
            _ = interval.tick() => {}
            ev = ui.recv() => {
                match ev {
                    None => return,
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
                        alert = next.map(|alert| (alert, tokio::time::Instant::now()));
                        if next.is_some() {
                            notice = None;
                        }
                    }
                    Some(UiEvent::Volume(v)) => {
                        volume_percent = v;
                        volume_until = tokio::time::Instant::now() + Duration::from_millis(1500);
                    }
                    Some(UiEvent::Timer(TimerEvent::Started { id, deadline, .. })) => {
                        if indication.timer {
                            timers.insert(id, tokio::time::Instant::from_std(deadline));
                        }
                    }
                    Some(UiEvent::Timer(TimerEvent::Fired { id, .. } | TimerEvent::Cancelled { id })) => {
                        timers.remove(&id);
                    }
                    Some(UiEvent::Alarm(AlarmEvent::Started { hour, minute, .. })) => {
                        alarm_time = Some((hour, minute));
                        alarm_until = tokio::time::Instant::now() + Duration::from_secs(3);
                    }
                    Some(UiEvent::Alarm(AlarmEvent::Fired { .. })) => {
                        alarm_time = None;
                    }
                    Some(UiEvent::Emotion(e)) => {
                        notice = Some((UiNotice::Emotion(e), tokio::time::Instant::now()));
                    }
                    Some(UiEvent::Weather { temp_c, .. }) => {
                        if indication.weather {
                            weather = Some((temp_c, tokio::time::Instant::now()));
                        }
                    }
                    Some(UiEvent::Glucose { mmol, trend, .. }) => {
                        if indication.glucose {
                            glucose = Some((mmol, trend, tokio::time::Instant::now()));
                        }
                    }
                    Some(UiEvent::Playback {
                        playing,
                        title,
                        position_s,
                        duration_s,
                    }) => {
                        if indication.playback {
                            playback = Some((
                                playing,
                                title,
                                position_s,
                                duration_s,
                                tokio::time::Instant::now(),
                            ));
                        }
                    }
                    Some(UiEvent::PlaybackStopped) => playback = None,
                    Some(UiEvent::Night(active)) => night = active,
                    Some(UiEvent::Muted(m)) => muted = m,
                }
                continue;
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
        if weather.is_some_and(|(_, at)| now.duration_since(at) > hold) {
            weather = None;
        }
        if glucose
            .as_ref()
            .is_some_and(|(_, _, at)| now.duration_since(*at) > hold)
        {
            glucose = None;
        }
        if playback
            .as_ref()
            .is_some_and(|(_, _, _, _, at)| now.duration_since(*at) > hold)
        {
            playback = None;
        }

        let notice =
            notice.filter(|(notice, _)| alert.is_none() && !muted && show_notice(state, *notice));
        let base = if let Some((alert, at)) = alert {
            let notice = match alert {
                UiAlert::Timer => UiNotice::Timer,
                UiAlert::Alarm { .. } => UiNotice::Alarm,
            };
            leds::notice_colors(notice, now.duration_since(at).as_secs_f32())
        } else if muted {
            leds::mute_colors(t)
        } else if state != VoiceState::Idle {
            leds::state_colors(state, state_t)
        } else if now < volume_until {
            leds::volume_colors(volume_percent)
        } else if let Some((temp, at)) = weather {
            leds::weather_colors(temp, now.duration_since(at).as_secs_f32())
        } else if let Some((mmol, trend, at)) = &glucose {
            leds::glucose_colors(*mmol, trend, now.duration_since(*at).as_secs_f32())
        } else if let Some((playing, _, _, _, at)) = &playback {
            leds::playback_colors(*playing, now.duration_since(*at).as_secs_f32())
        } else {
            leds::state_colors(state, state_t)
        };
        let mut target = [[0.0f32; 3]; 6];
        for (i, c) in base.iter().enumerate().take(6) {
            for ch in 0..3 {
                target[i][ch] = f32::from(c[ch]);
            }
        }
        if let Some((n, at)) = notice {
            let overlay = leds::notice_colors(n, now.duration_since(at).as_secs_f32());
            for (i, c) in overlay.iter().enumerate().take(6) {
                for ch in 0..3 {
                    target[i][ch] = (target[i][ch] + f32::from(c[ch])).min(255.0);
                }
            }
        }
        let alpha = 1.0 - (-dt / 0.06).exp();
        for i in 0..6 {
            for ch in 0..3 {
                shown[i][ch] += (target[i][ch] - shown[i][ch]) * alpha;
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
            let out: Vec<[u8; 3]> = shown
                .iter()
                .map(|p| {
                    [
                        p[0].round().clamp(0.0, 255.0) as u8,
                        p[1].round().clamp(0.0, 255.0) as u8,
                        p[2].round().clamp(0.0, 255.0) as u8,
                    ]
                })
                .collect();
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
            let notice_masks = notice.and_then(|(n, at)| {
                let masks = clock::notice_masks(n, now.duration_since(at).as_secs_f32());
                (masks != [0; 4]).then_some(masks)
            });
            let r = if let Some((alert, at)) = alert {
                let elapsed = now.duration_since(at).as_secs_f32();
                match alert {
                    UiAlert::Timer => {
                        c.set_masks(&clock::notice_masks(UiNotice::Timer, elapsed), false)
                    }
                    UiAlert::Alarm { hour, minute } => {
                        let level = (f32::from(c.level()) * (0.25 + 0.75 * pulse(elapsed, 0.8)))
                            .round() as u8;
                        c.show_time_level(hour, minute, level)
                    }
                }
            } else if muted {
                c.set_masks(&clock::MUTED_MASKS, false)
            } else if let Some(masks) = notice_masks {
                c.set_masks(&masks, false)
            } else if state == VoiceState::Listening {
                let level = if now < input_level_until {
                    input_level
                } else {
                    0
                };
                c.set_masks(&clock::listening_masks(level), false)
            } else if state == VoiceState::Thinking {
                c.set_masks(&clock::spinner_masks(state_t), false)
            } else if state == VoiceState::Speaking {
                c.set_masks(&clock::speaking_masks(state_t), false)
            } else if now < volume_until {
                c.show_volume(volume_percent)
            } else if let Some((hour, minute)) = alarm_time.filter(|_| now < alarm_until) {
                c.show_time(hour, minute, true)
            } else if let Some((temp, _)) = weather {
                c.show_temperature(temp)
            } else if let Some((mmol, _, _)) = &glucose {
                c.show_glucose(*mmol)
            } else if let Some(remaining) = next_timer(&mut timers, now) {
                c.show_timer(remaining)
            } else if let Some((true, _, pos, _, _)) = &playback {
                c.show_position(*pos)
            } else {
                clock_time(c, t)
            };
            if let Err(e) = r {
                tracing::warn!("часы: {e:#}");
                clock = None;
            }
        }
    }
}

fn show_notice(state: VoiceState, notice: UiNotice) -> bool {
    match state {
        VoiceState::Idle | VoiceState::Error => true,
        VoiceState::Listening => notice == UiNotice::Listening,
        VoiceState::Thinking => matches!(
            notice,
            UiNotice::Error | UiNotice::Heard | UiNotice::Emotion(_)
        ),
        VoiceState::Speaking => false,
    }
}

fn next_timer(
    timers: &mut HashMap<u64, tokio::time::Instant>,
    now: tokio::time::Instant,
) -> Option<u64> {
    timers.retain(|_, deadline| *deadline > now);
    let left = timers.values().min()?.duration_since(now);
    Some(left.as_secs() + u64::from(left.subsec_nanos() > 0))
}

fn clock_time(c: &mut clock::Clock, t: f32) -> anyhow::Result<()> {
    let now = chrono::Local::now();
    let level = (f32::from(c.level()) * (0.3 + 0.7 * pulse(t, 2.0))).round() as u8;
    c.show_time_level(now.hour(), now.minute(), level)
}

fn pulse(t: f32, period: f32) -> f32 {
    0.5 - 0.5 * (2.0 * std::f32::consts::PI * t / period).cos()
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
        assert!(show_notice(VoiceState::Listening, UiNotice::Listening));
    }
}

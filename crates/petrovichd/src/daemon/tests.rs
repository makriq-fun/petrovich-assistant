//! Тесты машины состояний, звуков, дедлайнов, бардж-ина и быстрых команд.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use petrovich_audio::spotter::Command;
use petrovich_audio::LocalChime;
use petrovich_core::chat::ChatMessage;
use petrovich_core::config::DialogConfig;
use petrovich_core::events::{UiAlert, UiEvent, VoiceState};
use petrovich_core::history::ConversationHistory;
use petrovich_hw::ButtonEvent;
use petrovich_tools::timers::TimerFired;
use petrovich_tools::{AlarmManager, ControlAction};
use tokio::sync::mpsc;

use crate::detector_worker::{self, AnalyzedAudio, DetectorControl};
use crate::ipc::{ControlCommand, ControlRequest};
use crate::turn::{NoRequest, TurnOutcome, TurnTimings};
use crate::wake_guard::{LevelWindow, WakeGuard};

use super::audio::listen_deadline;
use super::dialog::{error_reason, TurnEvent};
use super::settings::{CpuMeter, Settings};
use super::state::{accept_fast_command, stop_target, ListenReason, Mode, StopTarget};
use super::{AfterAnnouncement, Alert, App};

fn test_app() -> App {
    let turn = crate::turn::integration_tests::ctx("http://127.0.0.1:1".into());
    let playback = turn.playback.clone();
    let volume = Arc::new(crate::turn::integration_tests::FakeVolume);
    let chime = Arc::new(LocalChime::new(playback.clone(), volume));
    let (ui, _) = mpsc::unbounded_channel();
    let (alarms_tx, _) = mpsc::channel(1);
    let alarms = AlarmManager::new(ui.clone(), alarms_tx);
    let (task_tx, _) = mpsc::channel(1);
    let (speech_tx, _) = mpsc::unbounded_channel();
    let started = Instant::now();
    let (agents, _notif_rx) = petrovich_agents::build_agent_manager(
        &petrovich_core::config::AgentsConfig::default(),
        "",
        &petrovich_core::Secrets::default(),
        None,
        None,
    )
    .unwrap();
    let perms = petrovich_control::PermissionEngine::new(
        petrovich_core::config::ControlConfig::default(),
        std::collections::BTreeMap::new(),
        petrovich_core::config::PermissionTier::StationControl,
    );
    let executor = petrovich_control::AuthorizedToolExecutor::new(turn.tools.clone(), perms);
    let mcp_clients = petrovich_mcp::McpClientManager::new();
    App {
        settings: Settings::default(),
        initial_threshold: 0.4,
        reply: None,
        timings: VecDeque::new(),
        last_night: Some(false),
        cpu: CpuMeter::default(),
        config_path: PathBuf::new(),
        dialog: DialogConfig::default(),
        vad_follow_up_bonus_db: 2.5,
        mode: Mode::Idle,
        muted: false,
        follow_deadline: None,
        follow_up: false,
        retry_available: false,
        music_ducked: false,
        playback_displayed: false,
        last_playback_video: false,
        command_ignore_until: tokio::time::Instant::now(),
        vad_ignore_until: tokio::time::Instant::now(),
        pending_listen_stop: None,
        generation: 1,
        task: None,
        ui,
        playback,
        #[cfg(feature = "youtube")]
        youtube: None,
        alarms,
        live: None,
        live_pre_roll: VecDeque::new(),
        pre_roll: VecDeque::new(),
        pre_roll_samples: 6_400,
        vad_pre_roll_samples: 3_200,
        listening_samples_before_speech: 0,
        speech_hp: petrovich_audio::rnnoise::HighPassFilter::new(16_000, 80.0),
        enhancer: None,
        use_rnnoise_vad: false,
        volume_requests: mpsc::channel(1).0,
        music: None,
        chime,
        detect_ctrl: DetectorControl::new(started, true),
        vad: petrovich_audio::vad::Vad::new(16_000, 250, 800, 450, 1_500, 700, 6.0, 200, -55.0),
        echo_cancelled: false,
        uses_vqe: false,
        history: ConversationHistory::new("", 6, 6_000, Duration::from_secs(900)),
        memory: None,
        turn,
        task_tx,
        speech_tx,
        started,
        heartbeat: PathBuf::new(),
        announcement: None,
        pending_alerts: VecDeque::new(),
        volume_step: 5,
        ringing_alarm: None,
        last_answer: String::new(),
        last_timings: None,
        wake_guard: WakeGuard::new(
            &petrovich_core::config::WakewordConfig::default(),
            Instant::now(),
        ),
        wake_levels: LevelWindow::new(16_000),
        wake_base_threshold: 0.4,
        agents,
        executor,
        mcp_clients,
        mcp_server_addr: None,
    }
}

#[tokio::test]
async fn ask_returns_to_event_loop_and_is_interruptible() {
    let mut app = test_app();
    let (reply, mut rx) = tokio::sync::oneshot::channel();
    app.on_control(ControlRequest::local(
        ControlCommand::Ask {
            text: "Вопрос".into(),
            speak: false,
            agent: None,
        },
        reply,
    ))
    .await;
    assert!(app.task.is_some());
    assert!(rx.try_recv().is_err());
    let (reply, status) = tokio::sync::oneshot::channel();
    app.on_control(ControlRequest::local(ControlCommand::Status, reply))
        .await;
    assert!(status.await.unwrap().ok);
    app.abort_turn();
    assert!(!rx.await.unwrap().ok);
}

fn simulated_outcome(app: &mut App, not_heard: bool, control: Option<ControlAction>) {
    app.on_turn(TurnEvent {
        generation: app.generation,
        result: Ok(TurnOutcome {
            messages: Vec::new(),
            spoken: String::new(),
            control,
            no_request: not_heard.then_some(NoRequest::Unclear),
            keep_listening: true,
            timings: TurnTimings::default(),
        }),
        switched_agent: None,
    });
}

async fn finish_announcement(app: &mut App) {
    let result = (&mut app.announcement.as_mut().unwrap().task).await;
    app.on_announcement_finished(result);
}

#[tokio::test]
async fn empty_transcript_offers_one_retry_after_the_prompt() {
    let mut app = test_app();
    app.retry_available = true;
    simulated_outcome(&mut app, true, None);
    assert!(app.announcement.is_some());
    assert_eq!(app.follow_deadline, None);
    finish_announcement(&mut app).await;
    assert_eq!(app.mode, Mode::Listening);
    assert!(app.follow_deadline.is_some());
    assert!(!app.retry_available);

    simulated_outcome(&mut app, true, None);
    assert_eq!(app.mode, Mode::Idle);
    assert!(app.announcement.is_none());
    assert_eq!(app.follow_deadline, None);
}

#[tokio::test]
async fn wake_word_by_itself_keeps_listening_without_retry_prompt() {
    let mut app = test_app();
    app.dialog.wake_chime = false;
    app.activate(true);
    app.enter_processing();
    app.on_turn(TurnEvent {
        generation: app.generation,
        result: Ok(TurnOutcome {
            messages: Vec::new(),
            spoken: String::new(),
            control: None,
            no_request: Some(NoRequest::WakeOnly),
            keep_listening: false,
            timings: TurnTimings::default(),
        }),
        switched_agent: None,
    });
    assert_eq!(app.mode, Mode::Listening);
    assert!(app.announcement.is_none());
    assert!(app.retry_available);
}

#[tokio::test]
async fn wake_audio_is_kept_only_for_continuous_command_and_dropped_after_pause() {
    // Слитная команда (без паузы после имени): короткий пре-ролл сохраняется.
    {
        let mut app = test_app();
        app.dialog.wake_chime = false;
        app.wake_guard.begin();
        app.pre_roll.push_back(vec![2000; 6_400]);
        app.activate(true);
        assert!(!app.vad.in_speech());
        assert!(app.vad.push(&vec![3000; 8_000]).is_empty());
        let command = app.vad.finish().unwrap();
        assert_eq!(command.voiced_ms, 500);
        let audio = app.with_activation_audio(command.samples);
        assert!(audio.starts_with(&[2000; 1_000]));
        assert!(audio.ends_with(&[3000; 1_000]));
        assert!(app.pre_roll.is_empty());
    }
    // Пауза после имени > буфера VAD: старый шум до активации отбрасывается.
    for pause_ms in [500, 1800, 3200] {
        let mut app = test_app();
        app.dialog.wake_chime = false;
        app.wake_guard.begin();
        app.pre_roll.push_back(vec![2000; 6_400]);
        app.activate(true);
        app.listening_samples_before_speech = pause_ms * 16;
        assert!(app.vad.push(&vec![0; pause_ms * 16]).is_empty());
        assert!(app.vad.push(&vec![3000; 8_000]).is_empty());
        let command = app.vad.finish().unwrap();
        let orig_len = command.samples.len();
        let audio = app.with_activation_audio(command.samples);
        assert_eq!(
            audio.len(),
            orig_len,
            "пауза {pause_ms} мс: пре-ролл должен отбрасываться"
        );
        assert!(app.pre_roll.is_empty());
    }
}

#[tokio::test]
async fn only_explicit_activation_chimes() {
    for reason in [
        ListenReason::VoiceWake,
        ListenReason::Button,
        ListenReason::Retry,
        ListenReason::WakeOnly,
        ListenReason::FollowUp,
        ListenReason::BargeIn {
            preserve_utterance: true,
        },
    ] {
        let mut app = test_app();
        app.dialog.state_chimes = false;
        app.enter_listening(reason);
        assert_eq!(
            app.playback.is_playing(),
            matches!(reason, ListenReason::VoiceWake | ListenReason::Button)
        );
    }
}

fn voice_wake(app: &mut App) {
    app.dialog.wake_chime = false;
    app.wake_guard.begin();
    app.activate(true);
    app.enter_processing();
}

fn outcome(app: &mut App, no_request: Option<NoRequest>, spoken: &str) {
    app.on_turn(TurnEvent {
        generation: app.generation,
        result: Ok(TurnOutcome {
            messages: Vec::new(),
            spoken: spoken.into(),
            control: None,
            no_request,
            keep_listening: false,
            timings: TurnTimings::default(),
        }),
        switched_agent: None,
    });
}

#[tokio::test]
async fn unclear_speech_after_voice_wake_goes_quiet_and_raises_threshold() {
    let mut app = test_app();
    voice_wake(&mut app);
    outcome(&mut app, Some(NoRequest::Unclear), "");
    assert_eq!(app.mode, Mode::Idle);
    assert!(app.announcement.is_none(), "без голосового переспроса");
    assert_eq!(app.wake_guard.stats().false_wakes, 1);
    assert!(app.wake_threshold() > 0.45);
}

#[tokio::test]
async fn overheard_phrase_and_model_silence_stay_quiet() {
    let mut app = test_app();
    voice_wake(&mut app);
    outcome(&mut app, Some(NoRequest::NotAddressed), "");
    assert_eq!(app.mode, Mode::Idle);
    assert!(app.announcement.is_none());

    voice_wake(&mut app);
    outcome(&mut app, None, "");
    assert_eq!(app.mode, Mode::Idle);
    assert!(app.announcement.is_none(), "без «Не получилось ответить»");
}

#[tokio::test]
async fn silence_after_voice_wake_counts_as_false_wake() {
    let mut app = test_app();
    app.dialog.wake_chime = false;
    app.wake_guard.begin();
    app.activate(false);
    app.on_listen_timeout();
    assert_eq!(app.mode, Mode::Idle);
    assert_eq!(app.wake_guard.stats().false_wakes, 1);
}

#[tokio::test]
async fn genuine_request_clears_threshold_boost() {
    let mut app = test_app();
    voice_wake(&mut app);
    outcome(&mut app, Some(NoRequest::Unclear), "");
    voice_wake(&mut app);
    outcome(&mut app, None, "Сейчас полдень.");
    assert_eq!(app.wake_guard.stats().confirmed, 1);
    assert!((app.wake_threshold() - 0.4).abs() < 1e-4);
}

#[tokio::test]
async fn reprompt_after_voice_wake_is_opt_in() {
    let mut app = test_app();
    app.dialog.reprompt_unclear = true;
    voice_wake(&mut app);
    outcome(&mut app, Some(NoRequest::Unclear), "");
    assert!(app.announcement.is_some());
}

#[tokio::test]
async fn late_speech_from_a_cancelled_turn_cannot_change_display() {
    let mut app = test_app();
    let (ui, mut events) = mpsc::unbounded_channel();
    app.ui = ui;
    let cancelled = app.generation;
    app.abort_turn();
    app.enter_processing();
    assert!(matches!(
        events.try_recv(),
        Ok(UiEvent::State(VoiceState::Thinking))
    ));
    app.on_speech_started(cancelled);
    assert!(events.try_recv().is_err());
    app.on_speech_started(app.generation);
    assert!(matches!(
        events.try_recv(),
        Ok(UiEvent::State(VoiceState::Speaking))
    ));
}

#[tokio::test]
async fn multiple_timers_play_in_order_and_keep_working_with_muted_mic() {
    let mut app = test_app();
    app.pending_alerts.extend([1, 2].map(|id| {
        Alert::Timer(TimerFired {
            id,
            label: "таймер".into(),
        })
    }));
    app.start_next_alert();
    let generation = app.generation;
    app.on_button(ButtonEvent::Mute(true));
    app.start_next_alert();
    assert!(app.muted);
    assert_eq!(app.generation, generation);
    assert_eq!(app.pending_alerts.len(), 1);
    app.on_button(ButtonEvent::ActionShort);
    app.start_next_alert();
    assert!(app.generation > generation);
    assert!(app.pending_alerts.is_empty());
    assert_eq!(
        app.announcement.as_ref().unwrap().alert,
        Some(UiAlert::Timer)
    );
}

#[tokio::test]
async fn silent_follow_up_guards_vad_from_reply_echo() {
    let mut app = test_app();
    let before = tokio::time::Instant::now();
    app.command_ignore_until = before;
    app.listen_after_answer();
    assert_eq!(app.mode, Mode::Listening);
    assert!(app.follow_up);
    assert_eq!(app.command_ignore_until, before);
    assert!(!app.playback.is_playing());
    assert!(app.vad_ignore_until >= before + Duration::from_millis(280));
    let loud_tone: Vec<i16> = (0..1600)
        .map(|i| {
            ((2.0 * std::f32::consts::PI * 587.0 * i as f32 / 16_000.0).sin() * 12000.0) as i16
        })
        .collect();
    app.on_block(AnalyzedAudio {
        frames: vec![detector_worker::AnalyzedFrame {
            frame: petrovich_audio::frontend::PcmFrame {
                samples: loud_tone.clone(),
                speech: loud_tone,
                reference: Vec::new(),
            },
            wake_hit: None,
            commands: Vec::new(),
        }],
        echo_cancelled: true,
        uses_vqe: false,
    });
    assert!(!app.vad.in_speech(), "эхо ответа не должно запускать VAD");
}

#[tokio::test]
async fn stop_command_in_listening_cancels_at_start_but_ignores_mid_sentence() {
    let mut app = test_app();
    app.dialog.wake_chime = false;
    app.activate(false);
    app.vad_ignore_until = tokio::time::Instant::now();
    // Команда «Пауза» в начале прослушивания ставит отложенный стоп.
    app.on_block(AnalyzedAudio {
        frames: vec![detector_worker::AnalyzedFrame {
            frame: petrovich_audio::frontend::PcmFrame {
                samples: vec![0; 320],
                speech: vec![0; 320],
                reference: Vec::new(),
            },
            wake_hit: None,
            commands: vec![Command::Stop],
        }],
        echo_cancelled: true,
        uses_vqe: true,
    });
    assert!(app.pending_listen_stop.is_some());
    app.on_pending_listen_stop();
    assert_eq!(app.mode, Mode::Idle);

    // В середине фразы (> 900 мс речи) «пауза» игнорируется как часть вопроса.
    app.activate(false);
    app.vad_ignore_until = tokio::time::Instant::now();
    let speech_tone: Vec<i16> = (0..16_000)
        .map(|i| ((2.0 * std::f32::consts::PI * 300.0 * i as f32 / 16_000.0).sin() * 8000.0) as i16)
        .collect();
    let _ = app.vad.push(&speech_tone); // 1000 мс речи > 900 мс
    assert!(app.vad.speech_ms() > 900);
    app.on_block(AnalyzedAudio {
        frames: vec![detector_worker::AnalyzedFrame {
            frame: petrovich_audio::frontend::PcmFrame {
                samples: vec![0; 320],
                speech: vec![0; 320],
                reference: Vec::new(),
            },
            wake_hit: None,
            commands: vec![Command::Stop],
        }],
        echo_cancelled: true,
        uses_vqe: true,
    });
    assert!(app.pending_listen_stop.is_none());
    assert_eq!(app.mode, Mode::Listening);
}

#[tokio::test]
async fn repeat_arms_follow_up_only_when_the_announcement_finishes() {
    let mut app = test_app();
    app.last_answer = "Поставил таймер на пять минут.".into();
    simulated_outcome(&mut app, false, Some(ControlAction::RepeatLast));
    assert_eq!(app.follow_deadline, None);
    let before_finish = tokio::time::Instant::now();
    finish_announcement(&mut app).await;

    assert_eq!(app.mode, Mode::Listening);
    assert!(app.retry_available);
    assert!(
        app.follow_deadline.unwrap()
            >= before_finish + Duration::from_millis(app.dialog.follow_up_ms)
    );
}

#[tokio::test]
async fn stop_cancels_the_return_to_listening() {
    let mut app = test_app();
    app.dialog.state_chimes = false;
    app.announce("Ответ.", None, AfterAnnouncement::FollowUp);
    let old_generation = app.playback.generation();
    app.global_stop();

    assert!(app.playback.generation() > old_generation);
    assert!(app.announcement.is_none());
    assert_eq!(app.mode, Mode::Idle);
    assert_eq!(app.follow_deadline, None);
}

#[test]
fn short_blip_rearms_follow_up_instead_of_listening_forever() {
    let now = tokio::time::Instant::now();
    let d = listen_deadline(now, false, true, 10_000, 5_000)
        .expect("после короткого шума дедлайн должен остаться");
    assert_eq!(d.duration_since(now), Duration::from_millis(5_000));
}

#[test]
fn speech_keeps_extending_deadline_without_hard_cap() {
    let start = tokio::time::Instant::now();
    let later = start + Duration::from_secs(60);
    let d = listen_deadline(later, true, true, 10_000, 5_000)
        .expect("во время речи дедлайн должен сдвигаться вперёд");
    assert_eq!(d.duration_since(later), Duration::from_millis(10_000));
}

#[test]
fn no_speech_keeps_existing_deadline() {
    let now = tokio::time::Instant::now();
    assert!(listen_deadline(now, false, false, 10_000, 5_000).is_none());
}

#[test]
fn fast_volume_needs_aec_while_speaker_plays_but_stop_always_works() {
    assert!(!accept_fast_command(Command::VolumeUp, true, false));
    assert!(!accept_fast_command(Command::Next, true, false));
    assert!(accept_fast_command(Command::VolumeUp, true, true));
    assert!(accept_fast_command(Command::Stop, true, false));
    assert!(accept_fast_command(Command::Next, false, false));
}

#[test]
fn global_stop_targets_only_the_foreground() {
    use StopTarget::{Assistant, Media, None as Nothing};
    assert_eq!(stop_target(Mode::Thinking, true), Assistant);
    assert_eq!(stop_target(Mode::Thinking, false), Assistant);
    assert_eq!(stop_target(Mode::Listening, true), Media);
    assert_eq!(stop_target(Mode::Listening, false), Assistant);
    assert_eq!(stop_target(Mode::Idle, true), Media);
    assert_eq!(stop_target(Mode::Idle, false), Nothing);
}

#[test]
fn speaks_the_reason_instead_of_a_bare_error_chime() {
    assert_eq!(
        error_reason("LLM: tool_use_failed"),
        Some("Модель не смогла выполнить действие.")
    );
    assert_eq!(
        error_reason("распознавание: HTTP 503"),
        Some("Распознавание речи сейчас недоступно.")
    );
    assert_eq!(
        error_reason("превышено время ответа"),
        Some("Сервис не ответил вовремя.")
    );
    assert!(error_reason("HTTP 429").unwrap().contains("ограничил"));
    assert!(error_reason("HTTP 413").unwrap().contains("длинный"));
    assert_eq!(
        error_reason("LLM timeout 14290 ms"),
        Some("Сервис не ответил вовремя.")
    );
    assert_eq!(error_reason("поручение отменено"), None);
}

#[tokio::test]
async fn follow_up_unclear_noise_goes_idle_silently_without_nagging() {
    let mut app = test_app();
    app.follow_up = true;
    app.retry_available = true;
    simulated_outcome(&mut app, true, None);
    assert_eq!(app.mode, Mode::Idle);
    assert!(
        app.announcement.is_none(),
        "в follow-up шум не должен вызывать «Не расслышал»"
    );
}

#[tokio::test]
async fn end_dialog_and_completed_command_return_straight_to_idle() {
    let mut app = test_app();
    app.dialog.state_chimes = false;
    simulated_outcome(&mut app, false, Some(ControlAction::EndDialog));
    assert_eq!(app.mode, Mode::Idle);
    assert!(app.announcement.is_none());

    app.on_turn(TurnEvent {
        generation: app.generation,
        result: Ok(TurnOutcome {
            messages: vec![ChatMessage::user("включи лампу")],
            spoken: "Включил.".into(),
            control: None,
            no_request: None,
            keep_listening: false,
            timings: TurnTimings::default(),
        }),
        switched_agent: None,
    });
    assert_eq!(app.mode, Mode::Idle);
}

#[tokio::test]
async fn long_press_invokes_assistant_while_short_press_does_not() {
    let mut app = test_app();
    app.dialog.wake_chime = false;
    app.on_button(ButtonEvent::ActionShort);
    assert_eq!(app.mode, Mode::Idle);

    app.on_button(ButtonEvent::ActionLong);
    assert_eq!(app.mode, Mode::Listening);
}

#[tokio::test]
async fn listen_timeout_is_silent_and_still_counts_false_wakes() {
    let mut app = test_app();
    app.dialog.wake_chime = false;
    app.wake_guard.begin();
    app.activate(false);
    app.on_listen_timeout();
    assert_eq!(app.mode, Mode::Idle);
    assert_eq!(app.wake_guard.stats().false_wakes, 1);
    assert!(!app.playback.is_playing());
}

#[tokio::test]
async fn quiet_deactivation_and_end_dialog_are_silent() {
    for (setup_follow_up, no_request, control) in [
        (false, Some(NoRequest::NotAddressed), None),
        (false, Some(NoRequest::Unclear), None),
        (true, Some(NoRequest::Unclear), None),
        (true, None, None),
        (false, None, Some(ControlAction::EndDialog)),
    ] {
        let mut app = test_app();
        if setup_follow_up {
            app.follow_up = true;
        } else if no_request.is_some() {
            app.wake_guard.begin();
        }
        let before = tokio::time::Instant::now();
        app.command_ignore_until = before;
        app.on_turn(TurnEvent {
            generation: app.generation,
            result: Ok(TurnOutcome {
                messages: Vec::new(),
                spoken: String::new(),
                control,
                no_request,
                keep_listening: false,
                timings: TurnTimings::default(),
            }),
            switched_agent: None,
        });
        assert_eq!(app.mode, Mode::Idle);
        assert_eq!(app.command_ignore_until, before);
        assert!(!app.playback.is_playing());
    }
}

#[tokio::test]
async fn wake_and_error_settings_are_independent() {
    let mut silent = test_app();
    silent.dialog.state_chimes = false;
    silent.error_feedback();
    assert!(!silent.playback.is_playing());
    silent.dialog.state_chimes = true;
    silent.dialog.wake_chime = false;
    assert!(silent.wake_feedback().is_none());
    silent.error_feedback();
    assert!(silent.playback.is_playing());

    let mut night = test_app();
    night.turn.night.enabled = true;
    night.turn.night.start_hour = 0;
    night.turn.night.end_hour = 24;
    assert!(night.wake_feedback().is_none());
    night.error_feedback();
    assert!(!night.playback.is_playing());

    // Удалённый текстовый запрос (petrovichctl ask): без сигнала.
    let mut remote = test_app();
    let (tx, _rx) = tokio::sync::oneshot::channel();
    remote.reply = Some(tx);
    let before = remote.command_ignore_until;
    simulated_outcome(&mut remote, false, Some(ControlAction::EndDialog));
    assert_eq!(remote.mode, Mode::Idle);
    assert_eq!(remote.command_ignore_until, before);
}

#[tokio::test]
async fn control_agents_list_tools_and_permissions() {
    let mut app = test_app();
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.on_control(ControlRequest::local(ControlCommand::AgentsList, tx))
        .await;
    let resp = rx.await.unwrap();
    assert!(resp.ok);
    let data = resp.data.unwrap();
    assert_eq!(data["active"], "petrovich");
    assert!(!data["agents"].as_array().unwrap().is_empty());

    // Web UI (StationControl tier) can execute volume, but is denied Admin-only run_code.
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.on_control(ControlRequest::web(
        ControlCommand::Execute {
            tool: "run_code".into(),
            args: serde_json::json!({}),
            confirmed: false,
        },
        tx,
    ))
    .await;
    let denied = rx.await.unwrap();
    assert!(
        !denied.ok,
        "Web UI не должен вызывать run_code без прав Admin"
    );

    let (tx, rx) = tokio::sync::oneshot::channel();
    app.on_control(ControlRequest::web(
        ControlCommand::Execute {
            tool: "volume".into(),
            args: serde_json::json!({"action": "set", "value": 60}),
            confirmed: false,
        },
        tx,
    ))
    .await;
    let allowed = rx.await.unwrap();
    assert!(allowed.ok, "{:?}", allowed.message);
}

fn gemini_app() -> App {
    use petrovich_core::config::{AgentConfig, AgentType, AgentsConfig};
    let mut app = test_app();
    let mut cfg = AgentsConfig {
        default: "gemini".into(),
        ..Default::default()
    };
    cfg.entries.insert(
        "gemini".into(),
        AgentConfig {
            kind: AgentType::GeminiLive,
            ..Default::default()
        },
    );
    app.agents = petrovich_agents::build_agent_manager(&cfg, "", &Default::default(), None, None)
        .unwrap()
        .0;
    app
}

#[tokio::test]
async fn alerts_take_over_live_even_with_both_chime_settings_disabled() {
    use petrovich_core::ports::ChimeSound;
    for (alert, sound) in [
        (UiAlert::Timer, ChimeSound::Timer),
        (
            UiAlert::Alarm {
                hour: 7,
                minute: 30,
            },
            ChimeSound::Alarm,
        ),
    ] {
        let mut app = gemini_app();
        app.dialog.wake_chime = false;
        app.dialog.state_chimes = false;
        let (ui, mut events) = mpsc::unbounded_channel();
        app.ui = ui;
        app.activate(false);
        assert!(app.live.is_some());
        assert!(!app.playback.is_playing());
        app.on_live_event(petrovich_agents::LiveEvent::Audio(
            petrovich_agents::AgentAudio {
                pcm: vec![1; 24000 * 5],
                sample_rate: 24000,
            },
        ));
        let cancel = app.live.as_ref().unwrap().cancel.clone();
        app.start_announcement(None, Some(sound), AfterAnnouncement::Idle, Some(alert));
        assert!(cancel.load(std::sync::atomic::Ordering::Acquire));
        assert!(app.live.is_none());
        let duration = app.playback.queued_duration();
        assert!((Duration::from_secs(1)..Duration::from_secs(3)).contains(&duration));
        let mut seen = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let UiEvent::Alert(a) = event {
                seen.push(a);
            }
        }
        assert_eq!(seen, [Some(alert)]);
        app.on_button(ButtonEvent::ActionShort);
        assert!(!app.playback.is_playing());
        assert!(matches!(events.try_recv(), Ok(UiEvent::Alert(None))));
    }
}

#[tokio::test]
async fn duplex_owns_audio_and_confirms_wake_until_closed() {
    use petrovich_agents::{AgentAudio, LiveEvent};
    let mut app = gemini_app();
    let (ui, mut events) = mpsc::unbounded_channel();
    app.ui = ui;
    app.wake_guard.begin();
    app.activate(true);
    assert!(app.playback.is_playing());
    assert!(matches!(events.try_recv(), Ok(UiEvent::Live(true))));
    let (first_tx, mut first_rx) = mpsc::channel(1);
    app.live.as_mut().unwrap().mic_tx = first_tx;
    app.echo_cancelled = true;
    app.dialog.barge_in = false;
    app.on_audio_live(vec![15; 320]);
    assert!(
        first_rx.try_recv().is_ok(),
        "начало вопроса во время сигнала"
    );
    app.playback.stop();
    app.on_live_event(LiveEvent::UserTranscript("привет".into()));
    assert_eq!(app.wake_guard.stats().confirmed, 1);
    app.on_live_event(LiveEvent::Audio(AgentAudio {
        pcm: vec![5; 24000],
        sample_rate: 24000,
    }));
    app.on_live_event(LiveEvent::TurnComplete {
        text: "ответ".into(),
    });
    assert!(app.live.as_ref().unwrap().speaking);
    // Воспроизведение ещё идёт. Без AEC микрофон не должен отправить эхо,
    // с AEC передаём речь, если разрешено перебивание.
    let (mic, mut input) = mpsc::channel(4);
    app.live.as_mut().unwrap().mic_tx = mic;
    app.echo_cancelled = false;
    app.on_audio_live(vec![1; 320]);
    app.echo_cancelled = true;
    app.dialog.barge_in = false;
    app.on_audio_live(vec![2; 320]);
    assert!(input.try_recv().is_err());
    app.dialog.barge_in = true;
    app.on_audio_live(vec![3; 320]);
    assert_eq!(input.try_recv().unwrap(), vec![3; 320]);
    app.follow_deadline = None;
    app.on_live_event(LiveEvent::InputActivity);
    assert!(app.follow_deadline.is_some());
    assert!(
        app.playback.is_playing(),
        "частичная расшифровка не прерывает речь"
    );
    app.on_live_event(LiveEvent::Interrupted);
    assert!(!app.playback.is_playing());
    assert!(!app.live.as_ref().unwrap().speaking);
    app.on_button(ButtonEvent::ActionShort);
    assert!(app.live.is_none());
    assert!(!app.playback.is_playing());
    assert_eq!(app.mode, Mode::Idle);
}

#[tokio::test]
async fn timer_repeats_until_stopped_and_never_resumes() {
    let mut app = test_app();
    app.pending_alerts.push_back(Alert::Timer(TimerFired {
        id: 1,
        label: String::new(),
    }));
    app.start_next_alert();
    let first = app.playback.queued_duration();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(app.playback.queued_duration() > first);
    app.global_stop();
    assert!(app.announcement.is_none());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!app.playback.is_playing());
}

#[tokio::test]
async fn unknown_agent_history_and_clear_fail_without_touching_builtin() {
    let mut app = test_app();
    app.history.push_turn(vec![
        ChatMessage::user("привет"),
        ChatMessage::assistant("здарова"),
    ]);

    let (reply, rx) = tokio::sync::oneshot::channel();
    app.on_control(ControlRequest::local(
        ControlCommand::AgentHistory {
            agent: Some("nonexistent".into()),
        },
        reply,
    ))
    .await;
    assert!(!rx.await.unwrap().ok);

    let (reply, rx) = tokio::sync::oneshot::channel();
    app.on_control(ControlRequest::local(
        ControlCommand::AgentClearHistory {
            agent: Some("nonexistent".into()),
        },
        reply,
    ))
    .await;
    assert!(!rx.await.unwrap().ok);
    assert_eq!(app.history.snapshot().len(), 2);
}

#[tokio::test]
async fn execute_reset_dialog_clears_builtin_history_before_reply() {
    let mut app = test_app();
    let (ui, _ui_rx) = mpsc::unbounded_channel();
    let (ann, _ann_rx) = mpsc::channel(4);
    let (alarm_ann, _alarm_rx) = mpsc::channel(4);
    let tools = petrovich_tools::ToolContext::new(
        Arc::new(crate::turn::integration_tests::FakeVolume),
        None,
        petrovich_tools::TimerManager::new(ui.clone(), ann),
        AlarmManager::new(ui.clone(), alarm_ann),
        petrovich_tools::Web::new(5000, 100_000, true).unwrap(),
        ui,
        petrovich_core::config::ToolsConfig::default(),
        5,
    );
    app.turn.tools = tools.clone();
    app.executor.update_tools(tools);
    app.history.push_turn(vec![
        ChatMessage::user("вопрос"),
        ChatMessage::assistant("ответ"),
    ]);
    assert_eq!(app.history.snapshot().len(), 2);

    let (reply, rx) = tokio::sync::oneshot::channel();
    app.on_control(ControlRequest::local(
        ControlCommand::Execute {
            tool: "reset_dialog".into(),
            args: serde_json::json!({}),
            confirmed: false,
        },
        reply,
    ))
    .await;
    let resp = rx.await.unwrap();
    assert!(resp.ok, "{resp:?}");
    assert!(app.history.snapshot().is_empty());
}

#[tokio::test]
async fn volume_tick_plays_when_idle_and_skips_during_playback_or_night() {
    let mut app = test_app();
    app.play_volume_chime(50);
    assert!(app.playback.is_playing());
    app.play_volume_chime(60); // не накладывается поверх активного вывода
    app.playback.stop();

    app.turn.night.enabled = true;
    app.turn.night.start_hour = 0;
    app.turn.night.end_hour = 24;
    app.play_volume_chime(70);
    assert!(!app.playback.is_playing());
}

#[tokio::test]
async fn live_user_transcript_switches_agent_and_closes_live() {
    let mut app = gemini_app();
    app.dialog.wake_chime = false;
    app.activate(false);
    assert!(app.live.is_some());
    assert_eq!(app.agents.active_id(), "gemini");

    app.on_live_event(petrovich_agents::LiveEvent::UserTranscript(
        "переключись на Петровича".into(),
    ));
    assert!(app.live.is_none());
    assert_eq!(app.agents.active_id(), "petrovich");
    assert!(app.announcement.is_some());
}

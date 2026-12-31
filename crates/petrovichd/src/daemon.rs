//! Жизненный цикл демона и главный цикл событий.
//!
//! Логика разделена на независимые модули с одной ответственностью:
//! - [`bootstrap`] — инициализация подсистем при старте;
//! - [`state`] — единая машина состояний, звуки и индикация;
//! - [`audio`] — входящий звук, слово активации, быстрые команды и VAD;
//! - [`dialog`] — жизненный цикл запроса `STT → LLM → TTS`;
//! - [`announce`] — таймеры, будильники и служебные объявления;
//! - [`input`] — кнопки, жесты, громкость и глобальный стоп;
//! - [`control`] — команды из IPC-сокета и веб-панели;
//! - [`settings`] — горячая перезагрузка конфига и системные утилиты;
//! - [`check`] — диагностика конфигурации (`--check-config`).

mod announce;
mod audio;
mod bootstrap;
mod check;
mod control;
mod dialog;
mod input;
mod mcp_bridge;
mod settings;
mod state;
#[cfg(test)]
mod tests;

pub use check::check;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use petrovich_agents::AgentManager;
use petrovich_audio::frontend::PlaybackHandle;
use petrovich_audio::LocalChime;
use petrovich_control::AuthorizedToolExecutor;
use petrovich_core::config::{Config, DialogConfig, LoadedConfig};
use petrovich_core::events::{UiAlert, UiEvent};
use petrovich_core::history::ConversationHistory;
use petrovich_core::memory::SharedMemory;
use petrovich_core::ports::MusicControl;
use petrovich_mcp::McpClientManager;
use petrovich_tools::timers::{AlarmFired, TimerFired};
use petrovich_tools::AlarmManager;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::detector_worker::DetectorControl;
use crate::ipc::ControlResponse;
use crate::turn::{TurnContext, TurnTimings};
use crate::wake_guard::{LevelWindow, WakeGuard};
#[cfg(feature = "youtube")]
use crate::youtube::YouTubePlayer;

use audio::PendingListenStop;
use dialog::TurnEvent;
use settings::{write_heartbeat, write_pid, CpuMeter, Settings};
use state::Mode;

#[derive(Clone, Copy)]
enum AfterAnnouncement {
    Idle,
    FollowUp,
    Retry,
}

struct Announcement {
    task: JoinHandle<Result<()>>,
    after: AfterAnnouncement,
    alert: Option<UiAlert>,
}

enum Alert {
    Timer(TimerFired),
    Alarm(AlarmFired),
}

struct App {
    cpu: CpuMeter,
    settings: Settings,
    initial_threshold: f32,
    reply: Option<tokio::sync::oneshot::Sender<ControlResponse>>,
    timings: VecDeque<TurnTimings>,
    last_night: Option<bool>,
    config_path: PathBuf,
    dialog: DialogConfig,
    vad_follow_up_bonus_db: f32,
    mode: Mode,
    muted: bool,
    follow_deadline: Option<tokio::time::Instant>,
    /// Текущее прослушивание открыто как follow-up после ответа.
    follow_up: bool,
    retry_available: bool,
    music_ducked: bool,
    playback_displayed: bool,
    last_playback_video: bool,
    command_ignore_until: tokio::time::Instant,
    /// Короткая пауза для VAD после сигнала активации/ответа, чтобы эхо
    /// комнаты не запускало ложную запись.
    vad_ignore_until: tokio::time::Instant,
    /// Отложенная быстрая команда «Пауза/Стоп», полученная в начале `Listening`.
    pending_listen_stop: Option<PendingListenStop>,
    generation: u64,
    task: Option<JoinHandle<()>>,
    ui: mpsc::UnboundedSender<UiEvent>,
    playback: PlaybackHandle,
    #[cfg(feature = "youtube")]
    youtube: Option<Arc<YouTubePlayer>>,
    alarms: AlarmManager,
    /// Звук до активации: «Петрович, какая погода?» без паузы после имени.
    pre_roll: VecDeque<Vec<i16>>,
    /// Чистый буфер `VQE_OMNI` (без ×50 усиления) для полнодуплексной Live-сессии.
    live_pre_roll: VecDeque<Vec<i16>>,
    pre_roll_samples: usize,
    vad_pre_roll_samples: usize,
    listening_samples_before_speech: usize,
    /// ФВЧ 80 Гц для чистого речевого канала VQE (убирает гул без двойного шумодава).
    speech_hp: petrovich_audio::rnnoise::HighPassFilter,
    /// Потоковый RNNoise-шумодав + нейросетевой VAD (при VQE используется только как VAD).
    enhancer: Option<petrovich_audio::rnnoise::SpeechEnhancer>,
    use_rnnoise_vad: bool,
    volume_requests: mpsc::Sender<i32>,
    music: Option<Arc<dyn MusicControl>>,
    chime: Arc<LocalChime>,
    detect_ctrl: Arc<DetectorControl>,
    vad: petrovich_audio::vad::Vad,
    /// Есть ли эхоподавление (VQE или NLMS) у последнего кадра.
    echo_cancelled: bool,
    /// Работает ли штатный VQE прошивки (со своим шумодавом и beamforming).
    uses_vqe: bool,
    history: ConversationHistory,
    memory: Option<SharedMemory>,
    turn: TurnContext,
    task_tx: mpsc::Sender<TurnEvent>,
    speech_tx: mpsc::UnboundedSender<u64>,
    started: Instant,
    /// Файл в /run, который обновляется на каждом тике для супервизора.
    heartbeat: PathBuf,
    /// Активное объявление (таймер, будильник, «не понял»).
    announcement: Option<Announcement>,
    pending_alerts: VecDeque<Alert>,
    volume_step: i32,
    /// Будильник, который сейчас звонит: «стоп» его выключает.
    ringing_alarm: Option<AlarmFired>,
    /// Последний озвученный ответ: локальная команда «повтори».
    last_answer: String,
    /// Тайминги последнего хода диалога (для `petrovichctl live` и Web UI).
    last_timings: Option<TurnTimings>,
    /// Защита от ложных срабатываний: проверка уровня и адаптивный порог.
    wake_guard: WakeGuard,
    /// Уровень звука перед срабатыванием, для проверки `min_snr_db`.
    wake_levels: LevelWindow,
    /// Порог из конфигурации и настроек, без надбавок `wake_guard`.
    wake_base_threshold: f32,
    /// Менеджер подключаемых агентов Петровича 2.0 (активный + фоновые).
    agents: AgentManager,
    /// Единый авторизованный реестр инструментов (встроенные + плагины + MCP).
    executor: AuthorizedToolExecutor,
    /// Подключённые внешние MCP-серверы.
    mcp_clients: McpClientManager,
    /// Состояние встроенного MCP-сервера.
    mcp_server_addr: Option<String>,
    /// Активная полнодуплексная Live-сессия (Gemini Live).
    live: Option<ActiveLive>,
}

struct ActiveLive {
    worker: JoinHandle<()>,
    mic_tx: mpsc::Sender<Vec<i16>>,
    events_rx: mpsc::UnboundedReceiver<petrovich_agents::LiveEvent>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    speaker_playing: Arc<std::sync::atomic::AtomicBool>,
    agent_name: String,
    started_at: Instant,
    speaking: bool,
    first_audio_logged: bool,
}

async fn sleep_opt(at: Option<tokio::time::Instant>) {
    match at {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending::<()>().await,
    }
}

pub async fn run(loaded: LoadedConfig) -> Result<()> {
    let (mut app, mut rt) = bootstrap::bootstrap(loaded).await?;

    let mut have_buttons = true;
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut sigterm = signal(SignalKind::terminate()).context("SIGTERM")?;
    let mut sighup = signal(SignalKind::hangup()).context("SIGHUP")?;
    let shutdown = async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    };
    tokio::pin!(shutdown);

    write_pid(&rt.pid)?;
    write_heartbeat(&rt.heartbeat);
    tracing::info!("petrovichd {} готов", petrovich_core::BUILD_VERSION);

    loop {
        app.start_next_alert();
        app.sync_detector_state();
        let deadline = app.follow_deadline;
        let pending_stop = app.pending_listen_stop.map(|p| p.deadline);

        tokio::select! {
            _ = &mut shutdown => {
                tracing::info!("остановка по сигналу");
                break;
            }
            _ = sighup.recv() => {
                tracing::info!("SIGHUP: перечитываю конфигурацию");
                match app.reload_config() {
                    Ok(msg) => tracing::info!("перезагрузка конфига: {msg}"),
                    Err(e) => tracing::warn!("перезагрузка конфига не удалась: {e:#}"),
                }
            }
            Some(req) = rt.ipc_rx.recv() => app.on_control(req).await,
            _ = sleep_opt(pending_stop) => app.on_pending_listen_stop(),
            _ = sleep_opt(deadline) => app.on_listen_timeout(),
            _ = ticker.tick() => {
                app.tick();
                if app.ringing_alarm.as_ref().is_some_and(|alarm| !alarm.is_active()) {
                    app.ringing_alarm = None;
                    if app.announcement.as_ref().is_none_or(|a| a.alert.is_none()) {
                        let _ = app.ui.send(UiEvent::Alert(None));
                    }
                }
            }
            block = rt.analyzed.recv() => match block {
                Some(b) => app.on_block(b),
                None => break,
            },
            btn = rt.buttons.recv(), if have_buttons => match btn {
                Some(b) => app.on_button(b),
                None => have_buttons = false,
            },
            Some(text) = rt.notices.recv(), if app.mode == Mode::Idle && app.announcement.is_none() => {
                app.announce(text, None, AfterAnnouncement::Idle);
            }
            Some(text) = rt.schedule_notices.recv(), if app.mode == Mode::Idle && app.announcement.is_none() => {
                app.announce(text, None, AfterAnnouncement::Idle);
            }
            Some(notif) = rt.agent_notifications.recv(), if app.mode == Mode::Idle && app.announcement.is_none() => {
                let spoken = if notif.agent_id == "petrovich" {
                    notif.text
                } else {
                    format!("{}: {}", notif.agent_name, notif.text)
                };
                app.announce(spoken, None, AfterAnnouncement::Idle);
            }
            Some(fired) = rt.announce_rx.recv() => {
                app.pending_alerts.push_back(Alert::Timer(fired));
            }
            Some(alarm) = rt.alarm_rx.recv() => app.enqueue_alarm(alarm),
            result = async {
                match app.announcement.as_mut() {
                    Some(announcement) => (&mut announcement.task).await,
                    None => std::future::pending().await,
                }
            } => app.on_announcement_finished(result),
            Some(ev) = rt.task_rx.recv() => app.on_turn(ev),
            Some(ev) = async {
                match app.live.as_mut() {
                    Some(live) => live.events_rx.recv().await,
                    None => std::future::pending().await,
                }
            } => app.on_live_event(ev),
            Some(generation) = rt.speech_rx.recv() => app.on_speech_started(generation),
            Some(percent) = rt.volume_results.recv() => {
                let _ = app.ui.send(UiEvent::Volume(percent));
                app.play_volume_chime(percent);
            }
        }
    }

    app.stop_live_session();
    app.abort_turn();
    app.stop_announcement();
    app.playback.stop();
    #[cfg(feature = "youtube")]
    if let Some(yt) = &app.youtube {
        yt.stop_playback();
    }
    if let Some(music) = &app.music {
        if music.is_playing().unwrap_or(false) {
            let _ = music.pause();
        }
    }
    let _ = std::fs::remove_file(&rt.pid);
    let _ = std::fs::remove_file(&rt.heartbeat);
    Ok(())
}

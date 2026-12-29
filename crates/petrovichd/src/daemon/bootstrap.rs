//! Сборка всех подсистем демона при старте: аудио, детекторы, провайдеры,
//! медиа (Spotify / YouTube / ByeDPI), инструменты, железо, IPC и Web UI.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use petrovich_agents::{build_agent_manager, extract_agent_permissions, AgentNotification};
use petrovich_audio::frontend::AudioEngine;
use petrovich_audio::spotter::CommandSpotter;
use petrovich_audio::LocalChime;
use petrovich_control::{AuthorizedToolExecutor, PermissionEngine};
use petrovich_core::config::{Config, LoadedConfig, Secrets, ToolsConfig, VadMode};
use petrovich_core::events::UiEvent;
use petrovich_core::history::ConversationHistory;
use petrovich_core::memory::{Memory, SharedMemory};
use petrovich_core::ports::MusicControl;
use petrovich_hw::ButtonEvent;
use petrovich_mcp::{start_http_server, McpClientManager, McpDispatcher, McpServerGuard};
use petrovich_providers::llm::OpenAiLlm;
use petrovich_providers::{stt_from_config, tts_from_config};
use petrovich_tools::plugins::PluginRuntime;
use petrovich_tools::timers::{AlarmFired, TimerFired};
use petrovich_tools::{
    AlarmManager, Scheduler, SmartHome, TimerManager, ToolContext, Weather, Web,
};
use petrovich_wakeword::WakeWord;
use tokio::sync::mpsc;

#[cfg(feature = "byedpi")]
use crate::byedpi::ByeDpi;
use crate::detector_worker::{self, AnalyzedAudio, DetectorControl};
use crate::ipc::{self, ControlRequest};
#[cfg(feature = "spotify")]
use crate::netbridge::HttpConnectBridge;
#[cfg(feature = "spotify")]
use crate::spotify::start_resilient;
use crate::turn::{TurnContext, TurnOrigin};
use crate::wake_guard::{LevelWindow, WakeGuard};
#[cfg(feature = "youtube")]
use crate::youtube::YouTubePlayer;

use super::dialog::TurnEvent;
use super::mcp_bridge::{DaemonBuiltinRunner, DaemonStationBridge};
use super::settings::{
    heartbeat_path, load_settings, volume_worker, CpuMeter, Settings, VolumeUpdate,
};
use super::state::{IdleReason, Mode};
use super::App;

/// Каналы и фоновые ресурсы, живущие на время работы главного цикла `run()`.
pub(super) struct RuntimeHandles {
    pub(super) analyzed: mpsc::Receiver<AnalyzedAudio>,
    pub(super) buttons: mpsc::UnboundedReceiver<ButtonEvent>,
    pub(super) notices: mpsc::Receiver<String>,
    pub(super) schedule_notices: mpsc::Receiver<String>,
    pub(super) agent_notifications: mpsc::UnboundedReceiver<AgentNotification>,
    pub(super) announce_rx: mpsc::Receiver<TimerFired>,
    pub(super) alarm_rx: mpsc::Receiver<AlarmFired>,
    pub(super) task_rx: mpsc::Receiver<TurnEvent>,
    pub(super) speech_rx: mpsc::UnboundedReceiver<u64>,
    pub(super) ipc_rx: mpsc::Receiver<ControlRequest>,
    pub(super) volume_results: mpsc::Receiver<VolumeUpdate>,
    pub(super) pid: PathBuf,
    pub(super) heartbeat: PathBuf,
    _ipc_guard: Option<ipc::IpcGuard>,
    _mcp_guard: Option<McpServerGuard>,
    #[cfg(feature = "web-ui")]
    _webui_guard: Option<crate::webui::WebUiGuard>,
    #[cfg(feature = "spotify")]
    _spotify_bridge: Option<HttpConnectBridge>,
}

pub(super) async fn bootstrap(loaded: LoadedConfig) -> Result<(App, RuntimeHandles)> {
    let config_path = loaded.path.clone();
    let mut cfg = loaded.config;
    load_settings(&mut cfg)?;
    setup_process(&cfg)?;

    let profile = petrovich_core::profile::resolve(&cfg.hardware.model)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    tracing::info!("модель: {} ({})", profile.model_name, profile.codename);

    let wake = load_wakeword(&cfg)?;
    apply_mic_gain(&cfg);
    let AudioEngine {
        capture,
        playback,
        volume,
    } = AudioEngine::start(&cfg.audio, profile, cfg.hardware.volume_step)?;

    let Providers { stt, tts, llm } = build_providers(&cfg, &loaded.secrets)?;

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (announce_tx, announce_rx) = mpsc::channel(4);
    let (alarm_tx, alarm_rx) = mpsc::channel(4);
    let timers = TimerManager::new(ui_tx.clone(), announce_tx).with_state(cfg.timer_state_path());
    let alarms = AlarmManager::with_config(
        cfg.alarms.clone(),
        Some(cfg.alarm_state_path()),
        ui_tx.clone(),
        alarm_tx,
    );
    timers.restore().await;
    alarms.restore().await;

    let chime = Arc::new(LocalChime::new(playback.clone(), volume.clone()));
    let (web, search_keys) = build_web(&cfg, &loaded.secrets)?;

    #[cfg(feature = "spotify")]
    let (music, spotify_bridge) = init_spotify(&cfg, &loaded.secrets, &search_keys).await;
    #[cfg(not(feature = "spotify"))]
    let music = init_spotify_disabled(&cfg);

    let commands = load_command_spotter(&cfg);
    #[allow(unused_mut)]
    let mut tools_cfg = cfg.tools.clone();
    #[cfg(feature = "youtube")]
    let youtube = init_youtube_and_byedpi(&cfg, &mut tools_cfg).await?;

    let memory = load_memory(&cfg);
    let (schedule_notice_tx, schedule_notices) = mpsc::channel(16);
    let mut tools = build_tools(
        &cfg,
        &loaded.secrets,
        &tools_cfg,
        volume.clone(),
        music.clone(),
        timers,
        alarms.clone(),
        web,
        chime.clone(),
        ui_tx.clone(),
        memory.clone(),
        schedule_notice_tx.clone(),
        #[cfg(feature = "youtube")]
        youtube.as_ref(),
    )
    .await?;

    let hardware = petrovich_hw::start(profile, &cfg.hardware, &cfg.hardware.indication, ui_rx);
    let tts_cache = crate::tts_cache::TtsCache::with_disk(
        cfg.tts.cache_max_entries,
        cfg.tts_cache_dir(),
        cfg.tts.cache_disk_max_bytes,
    )
    .for_voice(&cfg.tts.model, &cfg.tts.voice);

    let routines = crate::routines::Routines::open(cfg.daemon.state_dir.join("routines.json"))?;
    let notices = routines.spawn(tools.clone().with_volume_chimes(false));
    let routine_tool = routines.clone().into_tool(tools.clone());
    tools = tools.with_routines(routine_tool);

    // Петрович 2.0: единая политика разрешений, MCP-клиент и авторизованный шлюз инструментов.
    let permissions = PermissionEngine::new(
        cfg.control.clone(),
        extract_agent_permissions(&cfg.agents),
        cfg.mcp.server.permission_tier,
    );
    let mcp_clients = McpClientManager::new();
    if !cfg.mcp.clients.is_empty() {
        let statuses = mcp_clients
            .sync_from_config(&cfg.mcp.clients, &cfg.network.proxy, &loaded.secrets)
            .await;
        let ok_count = statuses.iter().filter(|s| s.connected).count();
        tracing::info!("MCP-клиенты: подключено {ok_count} из {}", statuses.len());
    }
    let executor = AuthorizedToolExecutor::new(tools.clone(), permissions)
        .with_external(Arc::new(mcp_clients.clone()));

    let turn = TurnContext {
        agents: (!cfg.tools.is_disabled("subagent"))
            .then(|| crate::turn::agents::Agents::new(schedule_notice_tx)),
        routines,
        recent: Default::default(),
        night: cfg.night.clone(),
        llm,
        stt,
        tts,
        tts_cache,
        tools,
        executor: Some(executor.clone()),
        playback: playback.clone(),
        speech_started: None,
        max_tool_rounds: cfg.dialog.max_tool_rounds,
        local_intents: cfg.dialog.local_intents,
        follow_up_after_command: cfg.dialog.follow_up_after_command,
        cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        origin: TurnOrigin::Direct,
        addressee_check: cfg.dialog.addressee_check,
        guard_after_web: cfg.tools.guard_after_web,
    };

    let (vad, enhancer, use_rnnoise_vad) = init_vad(&cfg);
    let history = ConversationHistory::new(
        cfg.llm.system_prompt.clone(),
        cfg.dialog.history_turns,
        cfg.dialog.history_chars,
        Duration::from_secs(cfg.dialog.history_ttl_s),
    );
    let started = Instant::now();
    let detect_ctrl = DetectorControl::new(started, cfg.dialog.barge_in);
    let settings = Settings::from_config(&cfg, wake.as_ref().map(|w| w.threshold()).unwrap_or(0.5));
    let analyzed = detector_worker::spawn(capture, wake, commands, detect_ctrl.clone())?;

    let (ipc_tx, ipc_rx) = mpsc::channel::<ControlRequest>(16);
    let ipc_guard = match ipc::start(&cfg.control_socket_path(), ipc_tx.clone()) {
        Ok(g) => Some(g),
        Err(e) => {
            tracing::warn!("IPC-сокет не запущен: {e:#}");
            None
        }
    };
    #[cfg(feature = "web-ui")]
    let webui_guard = if cfg.web_ui.enabled {
        match crate::webui::start(&cfg.web_ui, &loaded.secrets, ipc_tx.clone()).await {
            Ok(g) => Some(g),
            Err(e) => {
                tracing::warn!("Web UI не запущен: {e:#}");
                None
            }
        }
    } else {
        None
    };

    let builtin_runner = Arc::new(DaemonBuiltinRunner::new(
        turn.clone(),
        cfg.llm.system_prompt.clone(),
    ));
    let (agent_manager, agent_notifications) = build_agent_manager(
        &cfg.agents,
        &cfg.network.proxy,
        &loaded.secrets,
        Some(cfg.daemon.state_dir.clone()),
        Some(builtin_runner),
    )?;
    tracing::info!(
        "активный агент: {} (всего включено: {})",
        agent_manager.active_id(),
        agent_manager.list_statuses().await.len()
    );

    let (mcp_guard, mcp_server_addr) = if cfg.mcp.server.enabled {
        let bridge = Arc::new(DaemonStationBridge::new(
            ipc_tx.clone(),
            cfg.mcp.server.client_id.clone(),
        ));
        let dispatcher = McpDispatcher::new(
            executor.clone(),
            Some(bridge),
            cfg.mcp.server.client_id.clone(),
            cfg.mcp.server.expose_station_controls,
        );
        match start_http_server(&cfg.mcp.server, &loaded.secrets, dispatcher).await {
            Ok(g) => {
                let addr = format!("http://{}/mcp", g.local_addr());
                (Some(g), Some(addr))
            }
            Err(e) => {
                tracing::warn!("MCP-сервер не запущен: {e:#}");
                (None, None)
            }
        }
    } else {
        (None, None)
    };

    let (task_tx, task_rx) = mpsc::channel(4);
    let (speech_tx, speech_rx) = mpsc::unbounded_channel();
    let (volume_requests, volume_results) = volume_worker(volume);
    let heartbeat = heartbeat_path(&cfg.daemon.pid_file);
    let initial_wake_threshold = settings.threshold;

    let mut app = App {
        initial_threshold: settings.threshold,
        settings,
        reply: None,
        timings: VecDeque::new(),
        last_night: None,
        cpu: CpuMeter::default(),
        config_path,
        dialog: cfg.dialog.clone(),
        vad_follow_up_bonus_db: cfg.vad.follow_up_margin_bonus_db,
        mode: Mode::Idle,
        muted: hardware.initial_mute.unwrap_or(false),
        follow_deadline: None,
        follow_up: false,
        retry_available: false,
        music_ducked: false,
        playback_displayed: false,
        last_playback_video: false,
        command_ignore_until: tokio::time::Instant::now(),
        vad_ignore_until: tokio::time::Instant::now(),
        pending_listen_stop: None,
        generation: 0,
        task: None,
        ui: ui_tx,
        playback,
        #[cfg(feature = "youtube")]
        youtube,
        alarms,
        pre_roll: VecDeque::new(),
        progress_at: None,
        pre_roll_samples: (cfg.audio.sample_rate as u64 * cfg.vad.activation_pre_roll_ms / 1000)
            as usize,
        vad_pre_roll_samples: (cfg.audio.sample_rate as u64 * cfg.vad.pre_roll_ms / 1000) as usize,
        listening_samples_before_speech: 0,
        speech_hp: petrovich_audio::rnnoise::HighPassFilter::new(cfg.audio.sample_rate, 80.0),
        enhancer,
        use_rnnoise_vad,
        volume_requests,
        music,
        chime,
        detect_ctrl,
        vad,
        echo_cancelled: false,
        uses_vqe: false,
        history,
        memory,
        turn,
        task_tx,
        speech_tx,
        started,
        heartbeat: heartbeat.clone(),
        announcement: None,
        pending_alerts: VecDeque::new(),
        volume_step: cfg.hardware.volume_step,
        ringing_alarm: None,
        last_answer: String::new(),
        last_timings: None,
        wake_guard: WakeGuard::new(&cfg.wakeword, Instant::now()),
        wake_levels: LevelWindow::for_rate(cfg.audio.sample_rate),
        wake_base_threshold: initial_wake_threshold,
        agents: agent_manager,
        executor,
        mcp_clients,
        mcp_server_addr,
    };
    app.detect_ctrl.set_muted(app.muted);
    let _ = app.ui.send(UiEvent::Muted(app.muted));
    let _ = app
        .ui
        .send(UiEvent::AgentColor(app.agents.active_color_rgb()));
    app.apply_wake_threshold();
    app.enter_idle(IdleReason::Silent);

    let handles = RuntimeHandles {
        analyzed,
        buttons: hardware.buttons,
        notices,
        schedule_notices,
        agent_notifications,
        announce_rx,
        alarm_rx,
        task_rx,
        speech_rx,
        ipc_rx,
        volume_results,
        pid: cfg.daemon.pid_file.clone(),
        heartbeat,
        _ipc_guard: ipc_guard,
        _mcp_guard: mcp_guard,
        #[cfg(feature = "web-ui")]
        _webui_guard: webui_guard,
        #[cfg(feature = "spotify")]
        _spotify_bridge: spotify_bridge,
    };
    Ok((app, handles))
}

fn setup_process(cfg: &Config) -> Result<()> {
    if let Some(tz) = &cfg.daemon.timezone {
        std::env::set_var("TZ", tz);
    }
    if let Some(gid) = cfg.daemon.run_gid {
        // SAFETY: setgid до создания потоков и сокетов; UID остаётся root,
        // чтобы сохранить доступ к sysfs/GPIO.
        let rc = unsafe { libc::setgid(gid) };
        if rc != 0 {
            bail!("setgid({gid}): {}", std::io::Error::last_os_error());
        }
        tracing::info!("группа процесса: {gid}");
    }
    Ok(())
}

fn load_wakeword(cfg: &Config) -> Result<Option<WakeWord>> {
    if !cfg.wakeword.enabled {
        tracing::warn!("активация отключена в конфигурации");
        return Ok(None);
    }
    let wake = WakeWord::load(
        &cfg.wakeword.model,
        &cfg.wakeword.assets,
        cfg.wakeword.threshold,
        0.0,
        cfg.wakeword.gain,
        cfg.wakeword.refractory_ms,
    )?;
    tracing::info!(
        "активация: «{}», порог {:.3}",
        wake.name(),
        wake.threshold()
    );
    Ok(Some(wake))
}

fn apply_mic_gain(cfg: &Config) {
    if cfg.audio.mic_gain == 0 {
        return;
    }
    if let Err(e) = petrovich_audio::volume::set_mic_gain(0, cfg.audio.mic_gain) {
        tracing::warn!("усиление микрофона: {e:#}");
    } else {
        tracing::info!("микрофон: PDM Gain {}%", cfg.audio.mic_gain);
    }
}

struct Providers {
    stt: Arc<dyn petrovich_providers::stt::Stt>,
    tts: Arc<dyn petrovich_providers::tts::Tts>,
    llm: Arc<OpenAiLlm>,
}

fn build_providers(cfg: &Config, secrets: &Secrets) -> Result<Providers> {
    // Явный proxy компонента важнее общего `[network] proxy`.
    let mut stt_cfg = cfg.stt.clone();
    stt_cfg.proxy = cfg.proxy_for(&stt_cfg.proxy).to_owned();
    let mut tts_cfg = cfg.tts.clone();
    tts_cfg.proxy = cfg.proxy_for(&tts_cfg.proxy).to_owned();
    let mut llm_cfg = cfg.llm.clone();
    llm_cfg.proxy = cfg.proxy_for(&llm_cfg.proxy).to_owned();
    let stt = Arc::from(stt_from_config(&stt_cfg, secrets)?);
    let tts = Arc::from(tts_from_config(&tts_cfg, secrets)?);
    let llm = Arc::new(OpenAiLlm::new(&llm_cfg, secrets)?);
    Ok(Providers { stt, tts, llm })
}

fn build_web(cfg: &Config, secrets: &Secrets) -> Result<(Web, petrovich_core::ApiKeys)> {
    let search_keys = if cfg.tools.web.enabled && !cfg.tools.is_disabled("web_search") {
        petrovich_core::ApiKeys::from_secrets(
            secrets,
            &cfg.tools.web.search_api_key_env,
            &cfg.tools.web.search_api_key_envs,
        )
    } else {
        tracing::info!("веб-поиск выключен в конфигурации");
        petrovich_core::ApiKeys::default()
    };
    let search_proxy = cfg.proxy_for(&cfg.tools.web.search_proxy);
    let web = Web::with_search_proxy(
        cfg.tools.web.timeout_ms,
        cfg.tools.web.max_bytes,
        cfg.tools.web.allow_private,
        search_proxy,
    )?
    .with_fetch_client_proxy(cfg.tools.web.timeout_ms, cfg.network.proxy.trim())?
    .with_search_api_keys(search_keys.clone());
    Ok((web, search_keys))
}

#[cfg(feature = "spotify")]
async fn init_spotify(
    cfg: &Config,
    secrets: &Secrets,
    search_keys: &petrovich_core::ApiKeys,
) -> (Option<Arc<dyn MusicControl>>, Option<HttpConnectBridge>) {
    if !cfg.tools.spotify.enabled || cfg.tools.is_disabled("music") {
        tracing::info!("Spotify выключен в конфигурации");
        return (None, None);
    }
    let mut scfg = cfg.tools.spotify.clone();
    if scfg.cache_dir.is_none() {
        scfg.cache_dir = Some(cfg.spotify_cache_dir());
    }
    if scfg.proxy.trim().is_empty() {
        scfg.proxy = cfg.network.proxy.clone();
    }
    let mut bridge_holder = None;
    // librespot умеет только HTTP CONNECT. Для SOCKS5 поднимаем локальный мост.
    if scfg.proxy.starts_with("socks5://") || scfg.proxy.starts_with("socks5h://") {
        match HttpConnectBridge::start(&scfg.proxy).await {
            Ok(bridge) => {
                tracing::info!(
                    "Spotify: SOCKS5 через локальный HTTP CONNECT {}",
                    bridge.url()
                );
                scfg.proxy = bridge.url().to_owned();
                bridge_holder = Some(bridge);
            }
            Err(e) => tracing::warn!("Spotify: SOCKS5-мост не запущен: {e:#}"),
        }
    }
    let music = match start_resilient(
        scfg,
        secrets.clone(),
        cfg.audio.playback_pcm.clone(),
        Some(cfg.daemon.state_dir.join("spotify.json")),
        search_keys.clone(),
    )
    .await
    {
        Some(spotify) => Some(spotify as Arc<dyn MusicControl>),
        None => {
            tracing::warn!("Spotify включён, но нет учётных данных; модуль не запущен");
            None
        }
    };
    (music, bridge_holder)
}

#[cfg(not(feature = "spotify"))]
fn init_spotify_disabled(cfg: &Config) -> Option<Arc<dyn MusicControl>> {
    if cfg.tools.spotify.enabled && !cfg.tools.is_disabled("music") {
        tracing::warn!("Spotify включён в конфиге, но бинарник собран без feature `spotify`");
    } else {
        tracing::info!("Spotify выключен в конфигурации");
    }
    None
}

fn load_command_spotter(cfg: &Config) -> Option<CommandSpotter> {
    if !cfg.commands.enabled {
        return None;
    }
    match CommandSpotter::open(&cfg.commands.model) {
        Ok(spotter) => {
            tracing::info!("быстрые команды: {}", cfg.commands.model.display());
            Some(spotter)
        }
        Err(e) => {
            tracing::warn!(
                "быстрые команды недоступны ({}): {e:#}",
                cfg.commands.model.display()
            );
            None
        }
    }
}

#[cfg(feature = "youtube")]
async fn init_youtube_and_byedpi(
    cfg: &Config,
    tools_cfg: &mut ToolsConfig,
) -> Result<Option<Arc<YouTubePlayer>>> {
    let youtube_on = cfg.tools.youtube.enabled && !cfg.tools.is_disabled("youtube");
    #[cfg(feature = "byedpi")]
    let byedpi = if youtube_on
        && cfg.tools.youtube.byedpi.enabled
        && cfg.tools.youtube.proxy.trim().is_empty()
    {
        match ByeDpi::start(&cfg.tools.youtube.byedpi, cfg.byedpi_state_path()).await {
            Ok(b) => Some(b),
            Err(e) => {
                tracing::warn!("ByeDPI недоступен: {e:#}");
                None
            }
        }
    } else {
        if cfg.tools.youtube.byedpi.enabled && !cfg.tools.youtube.proxy.trim().is_empty() {
            tracing::info!("YouTube: внешний прокси важнее встроенного ByeDPI");
        }
        None
    };
    #[cfg(feature = "byedpi")]
    if let Some(b) = &byedpi {
        if b.is_direct() {
            tracing::info!("YouTube: выбран passthrough, прокси прозрачен");
        }
        tools_cfg.youtube.proxy = b.proxy_url();
    }
    let youtube = if youtube_on {
        Some(
            YouTubePlayer::new(tools_cfg, cfg.audio.playback_pcm.clone())?
                .with_state_path(cfg.youtube_state_path()),
        )
    } else {
        tracing::info!("YouTube выключен в конфигурации");
        None
    };
    #[cfg(feature = "byedpi")]
    if let (Some(bp), Some(yt)) = (byedpi, youtube.clone()) {
        spawn_byedpi_probe(bp, yt, tools_cfg.clone());
    }
    Ok(youtube)
}

#[cfg(all(feature = "youtube", feature = "byedpi"))]
fn spawn_byedpi_probe(bp: Arc<ByeDpi>, yt: Arc<YouTubePlayer>, tools: ToolsConfig) {
    let video = bp.probe_video().to_owned();
    let busy = Arc::new(move || yt.is_playing());
    tokio::spawn(async move {
        let probe = {
            let tools = tools.clone();
            let video = video.clone();
            move || {
                let tools = tools.clone();
                let video = video.clone();
                async move { crate::youtube::check(&tools, &video).await }
            }
        };
        match bp.probe(probe).await {
            Ok(label) => tracing::info!("ByeDPI: выбрана стратегия «{label}»"),
            Err(e) => tracing::warn!("ByeDPI: проверка не удалась: {e:#}"),
        }
        let video = bp.probe_video().to_owned();
        let probe = move || {
            let tools = tools.clone();
            let video = video.clone();
            async move { crate::youtube::check(&tools, &video).await }
        };
        bp.refresh_loop(probe, busy).await;
    });
}

fn load_memory(cfg: &Config) -> Option<SharedMemory> {
    if !cfg.memory.enabled {
        return None;
    }
    let path = cfg.memory_path();
    let memory = Memory::load(
        &path,
        cfg.memory.max_entries,
        cfg.memory.max_chars,
        cfg.memory.prompt_chars,
    );
    tracing::info!("память: {} фактов ({})", memory.len(), path.display());
    Some(Arc::new(RwLock::new(memory)))
}

#[allow(clippy::too_many_arguments)]
async fn build_tools(
    cfg: &Config,
    secrets: &Secrets,
    tools_cfg: &ToolsConfig,
    volume: Arc<dyn petrovich_core::ports::VolumeControl>,
    music: Option<Arc<dyn MusicControl>>,
    timers: TimerManager,
    alarms: AlarmManager,
    web: Web,
    chime: Arc<LocalChime>,
    ui_tx: mpsc::UnboundedSender<UiEvent>,
    memory: Option<SharedMemory>,
    schedule_notice_tx: mpsc::Sender<String>,
    #[cfg(feature = "youtube")] youtube: Option<&Arc<YouTubePlayer>>,
) -> Result<ToolContext> {
    let scheduler = Scheduler::new(Some(schedule_notice_tx));
    let mut tools = ToolContext::new(
        volume,
        music,
        timers,
        alarms,
        web,
        chime,
        ui_tx,
        tools_cfg.clone(),
        cfg.hardware.volume_step,
    )
    .with_scheduler(scheduler)
    .with_volume_chimes(cfg.dialog.state_chimes);

    let plugin_runtime = PluginRuntime::from_config(
        cfg.plugins_state_dir(),
        secrets.clone(),
        cfg.network.proxy.clone(),
        &cfg.plugins,
    );
    if let Err(e) = tools.reload_plugins_with_runtime(&cfg.plugins, plugin_runtime) {
        tracing::warn!("{e:#}");
    }
    #[cfg(feature = "youtube")]
    if let Some(yt) = youtube {
        tools = tools.with_youtube(yt.clone());
    }
    if cfg.tools.weather.enabled && !cfg.tools.weather.url.is_empty() {
        let weather = match (cfg.tools.weather.latitude, cfg.tools.weather.longitude) {
            (Some(lat), Some(lon)) => Weather::new(
                cfg.tools.weather.url.clone(),
                lat,
                lon,
                cfg.tools.weather.place.clone(),
                cfg.tools.web.timeout_ms,
                cfg.tools.web.allow_private,
            )?,
            _ => Weather::without_coordinates(
                cfg.tools.weather.url.clone(),
                cfg.tools.web.timeout_ms,
                cfg.tools.web.allow_private,
            )?,
        };
        tools = tools.with_weather(
            weather
                .with_geocoding(cfg.tools.weather.geocoding_url.clone())
                .with_proxy(cfg.network.proxy.trim()),
        );
    }
    if let Some(memory) = memory {
        tools = tools.with_memory(memory);
    }
    if cfg.tools.smart_home.enabled
        && !cfg.tools.is_disabled("smart_home")
        && SmartHome::session_present(&cfg.daemon.state_dir)
    {
        match SmartHome::open(
            cfg.tools.smart_home.clone(),
            &cfg.daemon.state_dir,
            cfg.proxy_for(&cfg.tools.smart_home.proxy),
        )
        .await
        {
            Ok(home) => {
                let home = Arc::new(home);
                home.spawn_cloud_refresh();
                home.spawn_discovery();
                tracing::info!("умный дом Tuya: локальное управление готово");
                tools = tools.with_smart_home(home);
            }
            Err(e) => tracing::warn!("умный дом Tuya: {e}"),
        }
    } else if cfg.tools.smart_home.enabled {
        tracing::debug!("умный дом Tuya: нет сохранённой сессии");
    }
    Ok(tools)
}

fn init_vad(
    cfg: &Config,
) -> (
    petrovich_audio::vad::Vad,
    Option<petrovich_audio::rnnoise::SpeechEnhancer>,
    bool,
) {
    let mut vad = petrovich_audio::vad::Vad::new(
        cfg.audio.sample_rate,
        cfg.vad.min_speech_ms,
        cfg.vad.silence_ms,
        cfg.vad.short_silence_ms,
        cfg.vad.short_utterance_ms,
        cfg.vad.resume_pause_ms,
        cfg.vad.energy_margin_db,
        cfg.vad.pre_roll_ms,
        cfg.vad.absolute_db,
    );
    vad.set_activation_boost(cfg.vad.activation_boost_db, cfg.vad.activation_boost_ms);
    vad.set_neural_threshold(cfg.vad.rnnoise_threshold);
    let enhancer = (cfg.audio.speech_denoise || cfg.vad.mode == VadMode::Rnnoise)
        .then(|| petrovich_audio::rnnoise::SpeechEnhancer::new(cfg.audio.speech_denoise_mix));
    let use_rnnoise_vad = cfg.vad.mode == VadMode::Rnnoise && enhancer.is_some();
    if cfg.vad.mode == VadMode::Tflite {
        if let Some(model_path) = &cfg.vad.tflite_model {
            match petrovich_audio::tflite_vad::TfliteVad::load(model_path, cfg.vad.tflite_threshold)
            {
                Ok(tf) => {
                    tracing::info!(
                        "VAD: нейросетевой TFLite ({}, порог {:.2})",
                        model_path.display(),
                        tf.threshold()
                    );
                    vad = vad.with_tflite(tf);
                }
                Err(e) => {
                    tracing::warn!(
                        "VAD: TFLite недоступен ({e:#}); используется энергетический VAD"
                    );
                }
            }
        }
    }
    tracing::info!(
        "VAD: стартовый порог {:.1} dBFS, шумовая полка {:.1} dBFS, режим={}, шумодав={}",
        vad.threshold_db(),
        vad.noise_db(),
        if use_rnnoise_vad {
            "rnnoise"
        } else if vad.uses_tflite() {
            "tflite"
        } else {
            "energy"
        },
        if enhancer.is_some() {
            format!("rnnoise({:.0}%)", cfg.audio.speech_denoise_mix * 100.0)
        } else {
            "выкл".into()
        }
    );
    (vad, enhancer, use_rnnoise_vad)
}

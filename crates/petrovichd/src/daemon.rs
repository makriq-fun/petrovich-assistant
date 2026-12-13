//! Жизненный цикл демона и голосовой автомат.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use petrovich_audio::frontend::{AudioEngine, PlaybackHandle};
use petrovich_audio::spotter::{Command, CommandSpotter};
use petrovich_audio::LocalChime;
use petrovich_core::chat::ChatMessage;
use petrovich_core::config::{Config, DialogConfig, LoadedConfig, VadMode};
use petrovich_core::events::{UiAlert, UiEvent, UiNotice, VoiceState};
use petrovich_core::history::ConversationHistory;
use petrovich_core::memory::{inject_shared, Memory, SharedMemory};
use petrovich_core::ports::{ChimeSound, MusicControl, VolumeControl};
use petrovich_core::profile::HardwareProfile;
use petrovich_hw::ButtonEvent;
use petrovich_providers::llm::OpenAiLlm;
use petrovich_providers::{stt_from_config, tts_from_config};
use petrovich_tools::timers::{AlarmFired, TimerFired};
use petrovich_tools::{
    AlarmManager, Computer, ControlAction, Nightscout, SmartHome, TimerManager, ToolContext,
    Weather, Web,
};
use petrovich_wakeword::WakeWord;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

#[cfg(feature = "byedpi")]
use crate::byedpi::ByeDpi;
use crate::detector_worker::{self, AnalyzedAudio, DetectStage, DetectorControl};
use crate::ipc::{self, ControlCommand, ControlRequest, ControlResponse};
use crate::music::CommandMusic;
#[cfg(feature = "spotify")]
use crate::netbridge::HttpConnectBridge;
#[cfg(feature = "spotify")]
use crate::spotify::start_resilient;
use crate::turn::{
    run_text_turn, run_turn, speak_text, NoRequest, TurnContext, TurnOrigin, TurnOutcome,
    TurnTimings,
};
use crate::wake_guard::{FalseWake, LevelWindow, WakeGuard};
#[cfg(feature = "youtube")]
use crate::youtube::YouTubePlayer;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Idle,
    Listening,
    Thinking,
}

/// Что именно останавливает глобальная «пауза». Только одно, самое
/// «переднее»: активный ход ассистента (`Thinking`) важнее музыки/видео;
/// звучащая музыка или видео важнее пассивного `Listening`; если медиа нет,
/// останавливается и пассивное ожидание.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopTarget {
    Assistant,
    Media,
    None,
}

fn accept_fast_command(command: Command, speaker_playing: bool, aec: bool) -> bool {
    matches!(command, Command::Stop) || !speaker_playing || aec
}

fn stop_target(mode: Mode, media_playing: bool) -> StopTarget {
    match mode {
        Mode::Thinking => StopTarget::Assistant,
        Mode::Listening if media_playing => StopTarget::Media,
        Mode::Listening => StopTarget::Assistant,
        Mode::Idle if media_playing => StopTarget::Media,
        Mode::Idle => StopTarget::None,
    }
}

enum RequestInput {
    Voice(Vec<i16>),
    Text(String, bool),
}
struct TurnEvent {
    generation: u64,
    result: std::result::Result<TurnOutcome, String>,
}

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

struct VolumeUpdate {
    percent: i32,
    changed: bool,
    up: bool,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
struct Settings {
    llm: String,
    stt: String,
    tts: String,
    voice: String,
    threshold: f32,
}
impl Settings {
    fn apply(&self, cfg: &mut Config) -> Result<()> {
        if !(0.05..=0.999).contains(&self.threshold)
            || [&self.llm, &self.stt, &self.tts, &self.voice]
                .iter()
                .any(|s| s.len() > 200 || s.chars().any(char::is_control))
        {
            bail!("недопустимые параметры")
        }
        cfg.llm.model = self.llm.clone();
        cfg.stt.model = self.stt.clone();
        cfg.tts.model = self.tts.clone();
        cfg.tts.voice = self.voice.clone();
        cfg.wakeword.threshold = Some(self.threshold);
        cfg.wakeword.sensitivity = 0.;
        cfg.validate()?;
        Ok(())
    }
    fn from_config(cfg: &Config, threshold: f32) -> Self {
        Self {
            llm: cfg.llm.model.clone(),
            stt: cfg.stt.model.clone(),
            tts: cfg.tts.model.clone(),
            voice: cfg.tts.voice.clone(),
            threshold,
        }
    }
}
fn load_settings(cfg: &mut Config) -> Result<()> {
    match std::fs::read(cfg.daemon.state_dir.join("settings.json")) {
        Ok(data) => serde_json::from_slice::<Settings>(&data)?.apply(cfg),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Процент одного ядра за последний интервал между тиками.
#[derive(Default)]
struct CpuMeter {
    previous: Option<(Instant, f64)>,
    percent: Option<f64>,
}
impl CpuMeter {
    fn sample(&mut self) {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: ts живёт до конца вызова, процессный счётчик охватывает все потоки.
        if unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) } != 0 {
            return;
        }
        let seconds = ts.tv_sec as f64 + (ts.tv_nsec as f64) * 1e-9;
        let now = Instant::now();
        if let Some((at, cpu)) = self.previous.replace((now, seconds)) {
            let elapsed = now.duration_since(at).as_secs_f64();
            if elapsed > 0.0 {
                self.percent = Some(((seconds - cpu) * 1000.0 / elapsed).round() / 10.0);
            }
        }
    }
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
    /// Жёсткий предел текущего прослушивания: не даёт VAD и шуму
    /// продлевать сессию бесконечно.
    hard_deadline: Option<tokio::time::Instant>,
    /// Текущее прослушивание открыто как follow-up после ответа.
    follow_up: bool,
    retry_available: bool,
    music_ducked: bool,
    playback_displayed: bool,
    last_playback_video: bool,
    command_ignore_until: tokio::time::Instant,
    max_utterance_ms: u64,
    generation: u64,
    task: Option<JoinHandle<()>>,
    ui: mpsc::UnboundedSender<UiEvent>,
    playback: PlaybackHandle,
    #[cfg(feature = "youtube")]
    youtube: Option<Arc<YouTubePlayer>>,
    alarms: AlarmManager,
    /// Звук до активации: «Петрович, какая погода?» без паузы после имени.
    pre_roll: VecDeque<Vec<i16>>,
    pre_roll_samples: usize,
    volume_requests: mpsc::Sender<i32>,
    music: Option<Arc<dyn MusicControl>>,
    chime: Arc<LocalChime>,
    detect_ctrl: Arc<DetectorControl>,
    vad: petrovich_audio::vad::Vad,
    /// Есть ли эхоподавление (VQE или NLMS) у последнего кадра. Обработка
    /// идёт в потоке захвата, демону приходит готовый признак.
    echo_cancelled: bool,
    history: ConversationHistory,
    memory: Option<SharedMemory>,
    turn: TurnContext,
    task_tx: mpsc::Sender<TurnEvent>,
    speech_tx: mpsc::UnboundedSender<u64>,
    started: Instant,
    /// Файл в /run, который обновляется на каждом тике. Супервизор по его
    /// возрасту отличает занятый демон от зависшего.
    heartbeat: PathBuf,
    /// Звучит объявление (таймер, будильник, «не понял»). Оно не является
    /// ходом диалога, но должно останавливаться кнопкой и словом «стоп»,
    /// иначе помощник невозможно заткнуть во время звонка.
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
}

pub async fn run(loaded: LoadedConfig) -> Result<()> {
    let config_path = loaded.path.clone();
    let mut cfg = loaded.config;
    load_settings(&mut cfg)?;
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
    let profile = petrovich_core::profile::resolve(&cfg.hardware.model)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    tracing::info!("модель: {} ({})", profile.model_name, profile.codename);
    let wake = if cfg.wakeword.enabled {
        Some(WakeWord::load(
            &cfg.wakeword.model,
            &cfg.wakeword.assets,
            cfg.wakeword.threshold,
            cfg.wakeword.sensitivity,
            cfg.wakeword.gain,
            cfg.wakeword.refractory_ms,
        )?)
    } else {
        tracing::warn!("активация отключена в конфигурации");
        None
    };
    if let Some(w) = &wake {
        tracing::info!("активация: «{}», порог {:.3}", w.name(), w.threshold());
    }
    if cfg.audio.mic_gain > 0 {
        if let Err(e) = petrovich_audio::volume::set_mic_gain(0, cfg.audio.mic_gain) {
            tracing::warn!("усиление микрофона: {e:#}");
        } else {
            tracing::info!("микрофон: PDM Gain {}%", cfg.audio.mic_gain);
        }
    }
    let audio = AudioEngine::start(&cfg.audio, profile, cfg.hardware.volume_step)?;
    let AudioEngine {
        capture,
        playback,
        volume,
    } = audio;

    // Явный proxy компонента важнее общего `[network] proxy`.
    let mut stt_cfg = cfg.stt.clone();
    stt_cfg.proxy = cfg.proxy_for(&stt_cfg.proxy).to_owned();
    let mut tts_cfg = cfg.tts.clone();
    tts_cfg.proxy = cfg.proxy_for(&tts_cfg.proxy).to_owned();
    let mut llm_cfg = cfg.llm.clone();
    llm_cfg.proxy = cfg.proxy_for(&llm_cfg.proxy).to_owned();
    let stt = Arc::from(stt_from_config(&stt_cfg, &loaded.secrets)?);
    let tts = Arc::from(tts_from_config(&tts_cfg, &loaded.secrets)?);
    let llm = Arc::new(OpenAiLlm::new(&llm_cfg, &loaded.secrets)?);

    let (ui_tx, ui_rx) = mpsc::unbounded_channel();
    let (announce_tx, mut announce_rx) = mpsc::channel(4);
    let (alarm_tx, mut alarm_rx) = mpsc::channel(4);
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
    let search_key = if cfg.modules.web_search {
        loaded
            .secrets
            .get(&cfg.tools.search_api_key_env)
            .map(str::to_owned)
            .unwrap_or_default()
    } else {
        tracing::info!("веб-поиск выключен в конфигурации");
        String::new()
    };
    let search_proxy = cfg.proxy_for(&cfg.tools.search_proxy);
    let web = Web::with_search_proxy(
        cfg.tools.web_timeout_ms,
        cfg.tools.web_max_bytes,
        cfg.tools.web_allow_private,
        search_proxy,
    )?
    .with_fetch_client_proxy(cfg.tools.web_timeout_ms, cfg.network.proxy.trim())?
    .with_search_api(search_key.clone());
    #[cfg(feature = "spotify")]
    let mut spotify_bridge = None;
    let command_music = || {
        CommandMusic::new(cfg.tools.music_command.clone()).map(|m| {
            let backend = Arc::new(m);
            backend.monitor_status();
            backend as Arc<dyn MusicControl>
        })
    };
    let music: Option<Arc<dyn MusicControl>> = if cfg.modules.spotify {
        #[cfg(feature = "spotify")]
        {
            let mut scfg = cfg.spotify.clone();
            if scfg.cache_dir.is_none() {
                scfg.cache_dir = Some(cfg.spotify_cache_dir());
            }
            if scfg.proxy.trim().is_empty() {
                scfg.proxy = cfg.network.proxy.clone();
            }
            // librespot умеет только HTTP CONNECT. Для SOCKS5 поднимаем
            // локальный мост в этом же процессе и отдаём librespot его URL.
            if scfg.proxy.starts_with("socks5://") || scfg.proxy.starts_with("socks5h://") {
                match HttpConnectBridge::start(&scfg.proxy).await {
                    Ok(bridge) => {
                        tracing::info!(
                            "Spotify: SOCKS5 через локальный HTTP CONNECT {}",
                            bridge.url()
                        );
                        scfg.proxy = bridge.url().to_owned();
                        spotify_bridge = Some(bridge);
                    }
                    Err(e) => tracing::warn!("Spotify: SOCKS5-мост не запущен: {e:#}"),
                }
            }
            // Демон стартует раньше hysteria2: первая попытка может не пройти.
            // Тогда музыкальный backend остаётся доступен и подключается в фоне.
            match start_resilient(
                scfg,
                loaded.secrets.clone(),
                cfg.audio.playback_pcm.clone(),
                Some(cfg.daemon.state_dir.join("spotify.json")),
                search_key.clone(),
            )
            .await
            {
                Some(spotify) => Some(spotify),
                None => {
                    tracing::warn!("Spotify включён, но нет учётных данных; модуль не запущен");
                    command_music()
                }
            }
        }
        #[cfg(not(feature = "spotify"))]
        {
            tracing::warn!("Spotify включён в конфиге, но бинарник собран без feature `spotify`");
            command_music()
        }
    } else {
        tracing::info!("Spotify выключен в конфигурации");
        command_music()
    };
    // Мост должен жить столько же, сколько демон: librespot держит
    // постоянные TCP-соединения к Spotify.
    #[cfg(feature = "spotify")]
    let _spotify_bridge = spotify_bridge;
    let app_music = music.clone();
    let commands = if cfg.commands.enabled {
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
    } else {
        None
    };
    #[cfg(feature = "youtube")]
    let youtube_on = cfg.modules.youtube && cfg.tools.enabled.iter().any(|t| t == "youtube");
    #[allow(unused_mut)]
    let mut tools_cfg = cfg.tools.clone();
    #[cfg(all(feature = "youtube", feature = "byedpi"))]
    let byedpi = if youtube_on && cfg.modules.byedpi && cfg.tools.youtube_proxy.trim().is_empty() {
        match ByeDpi::start(&cfg.byedpi, cfg.byedpi_state_path()).await {
            Ok(b) => Some(b),
            Err(e) => {
                tracing::warn!("ByeDPI недоступен: {e:#}");
                None
            }
        }
    } else {
        if cfg.modules.byedpi && !cfg.tools.youtube_proxy.trim().is_empty() {
            tracing::info!("YouTube: внешний прокси важнее встроенного ByeDPI");
        }
        None
    };
    #[cfg(all(feature = "youtube", feature = "byedpi"))]
    if let Some(b) = &byedpi {
        if b.is_direct() {
            tracing::info!("YouTube: выбран passthrough, прокси прозрачен");
        }
        tools_cfg.youtube_proxy = b.proxy_url();
    }
    #[cfg(feature = "youtube")]
    let youtube = if youtube_on {
        Some(
            YouTubePlayer::new(&tools_cfg, cfg.audio.playback_pcm.clone())?
                .with_state_path(cfg.youtube_state_path()),
        )
    } else {
        tracing::info!("YouTube выключен в конфигурации");
        None
    };
    #[cfg(all(feature = "youtube", feature = "byedpi"))]
    if let (Some(bp), Some(yt)) = (byedpi.clone(), youtube.clone()) {
        let tools = tools_cfg.clone();
        let video = bp.probe_video().to_owned();
        let bp_probe = bp.clone();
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
            match bp_probe.probe(probe.clone()).await {
                Ok(label) => tracing::info!("ByeDPI: выбрана стратегия «{label}»"),
                Err(e) => tracing::warn!("ByeDPI: проверка не удалась: {e:#}"),
            }
            let video = bp_probe.probe_video().to_owned();
            let tools = tools.clone();
            let probe = move || {
                let tools = tools.clone();
                let video = video.clone();
                async move { crate::youtube::check(&tools, &video).await }
            };
            bp_probe.refresh_loop(probe, busy).await;
        });
    }
    let memory = if cfg.memory.enabled {
        let path = cfg.memory_path();
        let memory = Memory::load(
            &path,
            cfg.memory.max_entries,
            cfg.memory.max_chars,
            cfg.memory.prompt_chars,
        );
        tracing::info!("память: {} фактов ({})", memory.len(), path.display());
        Some(Arc::new(RwLock::new(memory)))
    } else {
        None
    };
    let app_alarms = alarms.clone();
    let mut tools = ToolContext::new(
        volume.clone(),
        music,
        timers,
        alarms,
        web,
        chime.clone(),
        ui_tx.clone(),
        tools_cfg.clone(),
        cfg.hardware.volume_step,
    )
    .with_volume_chimes(cfg.dialog.state_chimes);
    #[cfg(feature = "youtube")]
    if let Some(yt) = &youtube {
        tools = tools.with_youtube(yt.clone());
    }
    if cfg.modules.weather && !cfg.tools.weather_url.is_empty() {
        let weather = match (cfg.tools.weather_latitude, cfg.tools.weather_longitude) {
            (Some(lat), Some(lon)) => Weather::new(
                cfg.tools.weather_url.clone(),
                lat,
                lon,
                cfg.tools.weather_place.clone(),
                cfg.tools.web_timeout_ms,
                cfg.tools.web_allow_private,
            )?,
            _ => Weather::without_coordinates(
                cfg.tools.weather_url.clone(),
                cfg.tools.web_timeout_ms,
                cfg.tools.web_allow_private,
            )?,
        };
        tools = tools.with_weather(
            weather
                .with_geocoding(cfg.tools.weather_geocoding_url.clone())
                .with_proxy(cfg.network.proxy.trim()),
        );
    }
    if cfg.modules.nightscout && !cfg.tools.nightscout_url.is_empty() {
        let token = loaded
            .secrets
            .get(&cfg.tools.nightscout_token_env)
            .unwrap_or_default();
        if !cfg.tools.nightscout_token_env.is_empty() && token.is_empty() {
            tracing::warn!(
                "Nightscout: {} не задан в secrets.env; запросы без токена",
                cfg.tools.nightscout_token_env
            );
        }
        tools = tools.with_nightscout(
            Nightscout::new(
                cfg.tools.nightscout_url.clone(),
                token,
                cfg.tools.web_timeout_ms,
                cfg.tools.web_allow_private,
            )?
            .with_proxy(cfg.network.proxy.trim()),
        );
    }
    if cfg.tools.enabled.iter().any(|t| t == "computer") {
        match &cfg.tools.computer {
            Some(pc) => tools = tools.with_computer(Computer::new(pc.clone())?),
            None => tracing::warn!(
                "инструмент computer включён, но [tools.computer] не задан; ПК не управляется"
            ),
        }
    }
    if let Some(memory) = &memory {
        tools = tools.with_memory(memory.clone());
    }
    if cfg.modules.smart_home
        && cfg.tools.enabled.iter().any(|t| t == "smart_home")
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
    } else if cfg.modules.smart_home {
        tracing::debug!("умный дом Tuya: нет сохранённой сессии");
    }
    let mut hw_cfg = cfg.hardware.clone();
    let mut indication = cfg.indication.clone();
    if !cfg.modules.display {
        hw_cfg.leds = false;
        hw_cfg.clock = false;
        hw_cfg.auto_brightness = false;
        indication.weather = false;
        indication.glucose = false;
        indication.playback = false;
        indication.timer = false;
        tracing::info!("экран и светодиоды выключены в конфигурации");
    }
    let hardware = petrovich_hw::start(profile, &hw_cfg, &indication, ui_rx);
    let mut buttons = hardware.buttons;

    let tts_cache = crate::tts_cache::TtsCache::with_disk(
        cfg.tts.cache_max_entries,
        cfg.tts_cache_dir(),
        cfg.tts.cache_disk_max_bytes,
    )
    .for_voice(&cfg.tts.model, &cfg.tts.voice);
    let routines = crate::routines::Routines::open(cfg.daemon.state_dir.join("routines.json"))?;
    let mut notices = routines.spawn(tools.clone().with_volume_chimes(false));
    let turn = TurnContext {
        routines,
        recent: Default::default(),
        night: cfg.night.clone(),
        llm,
        stt,
        tts,
        tts_cache,
        tools,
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
    let mut vad = petrovich_audio::vad::Vad::new(
        cfg.audio.sample_rate,
        cfg.vad.min_speech_ms,
        cfg.vad.silence_ms,
        cfg.vad.short_silence_ms,
        cfg.vad.short_utterance_ms,
        cfg.vad.resume_pause_ms,
        cfg.vad.max_utterance_ms,
        cfg.vad.energy_margin_db,
        cfg.vad.pre_roll_ms,
        cfg.vad.absolute_db,
    );
    vad.set_activation_boost(cfg.vad.activation_boost_db, cfg.vad.activation_boost_ms);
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
        "VAD: стартовый порог {:.1} dBFS, шумовая полка {:.1} dBFS, режим={}",
        vad.threshold_db(),
        vad.noise_db(),
        if vad.uses_tflite() {
            "tflite"
        } else {
            "energy"
        }
    );
    let history = ConversationHistory::new(
        cfg.llm.system_prompt.clone(),
        cfg.dialog.history_turns,
        cfg.dialog.history_chars,
        Duration::from_secs(cfg.dialog.history_ttl_s),
    );
    let started = Instant::now();
    let detect_ctrl = DetectorControl::new(started, cfg.dialog.barge_in);
    let settings = Settings::from_config(&cfg, wake.as_ref().map(|w| w.threshold()).unwrap_or(0.4));
    let mut analyzed = detector_worker::spawn(capture, wake, commands, detect_ctrl.clone())?;
    let (ipc_tx, mut ipc_rx) = mpsc::channel::<ControlRequest>(16);
    let _ipc_guard = match ipc::start(&cfg.control_socket_path(), ipc_tx.clone()) {
        Ok(g) => Some(g),
        Err(e) => {
            tracing::warn!("IPC-сокет не запущен: {e:#}");
            None
        }
    };
    #[cfg(feature = "web-ui")]
    let _webui_guard = if cfg.modules.web_ui {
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
    let (task_tx, mut task_rx) = mpsc::channel(4);
    let (speech_tx, mut speech_rx) = mpsc::unbounded_channel();
    let (volume_requests, mut volume_results) = volume_worker(volume);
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
        hard_deadline: None,
        follow_up: false,
        retry_available: false,
        music_ducked: false,
        playback_displayed: false,
        last_playback_video: false,
        command_ignore_until: tokio::time::Instant::now(),
        max_utterance_ms: cfg.vad.max_utterance_ms.max(1_000),
        generation: 0,
        task: None,
        ui: ui_tx,
        playback,
        #[cfg(feature = "youtube")]
        youtube,
        alarms: app_alarms,
        pre_roll: VecDeque::new(),
        pre_roll_samples: (cfg.audio.sample_rate as u64 * cfg.vad.activation_pre_roll_ms / 1000)
            as usize,
        volume_requests,
        music: app_music,
        chime,
        detect_ctrl,
        vad,
        echo_cancelled: false,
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
        // Срабатывание приходит в конце слова; секунды хватает, чтобы в
        // окно попало всё «Петрович» целиком.
        wake_levels: LevelWindow::new(cfg.audio.sample_rate as usize),
        wake_base_threshold: initial_wake_threshold,
    };
    app.detect_ctrl.set_muted(app.muted);
    let _ = app.ui.send(UiEvent::Muted(app.muted));
    app.apply_wake_threshold();
    app.enter_idle();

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
    let pid = cfg.daemon.pid_file.clone();
    write_pid(&pid)?;
    write_heartbeat(&heartbeat);
    tracing::info!("petrovichd {} готов", petrovich_core::VERSION);
    loop {
        app.start_next_alert();
        app.sync_detector_state();
        let deadline = match (app.follow_deadline, app.hard_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let follow = async move {
            match deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending::<()>().await,
            }
        };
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
            Some(req) = ipc_rx.recv() => {
                app.on_control(req).await;
            }
            _ = ticker.tick() => {
                app.tick();
                if app.ringing_alarm.as_ref().is_some_and(|alarm| !alarm.is_active()) {
                    app.ringing_alarm = None;
                }
            }
            _ = follow => {
                app.on_listen_timeout();
            }
            block = analyzed.recv() => {
                match block {
                    Some(b) => app.on_block(b),
                    None => break,
                }
            }
            btn = buttons.recv(), if have_buttons => {
                if let Some(b) = btn {
                    app.on_button(b);
                } else {
                    have_buttons = false;
                }
            }
            Some(text)=notices.recv(), if app.mode==Mode::Idle && app.announcement.is_none()=>{
                app.announce(text,None,AfterAnnouncement::Idle);
            }
            fired = announce_rx.recv() => {
                if let Some(f) = fired {
                    app.pending_alerts.push_back(Alert::Timer(f));
                }
            }
            alarm = alarm_rx.recv() => {
                if let Some(a) = alarm {
                    app.enqueue_alarm(a);
                }
            }
            result = async {
                match app.announcement.as_mut() {
                    Some(announcement) => (&mut announcement.task).await,
                    None => std::future::pending().await,
                }
            } => {
                app.on_announcement_finished(result);
            }
            ev = task_rx.recv() => {
                if let Some(ev) = ev {
                    app.on_turn(ev);
                }
            }
            started = speech_rx.recv() => {
                if let Some(generation) = started {
                    app.on_speech_started(generation);
                }
            }
            Some(update) = volume_results.recv() => {
                let _ = app.ui.send(UiEvent::Volume(update.percent));
                if update.changed {
                    app.volume_tick(update.up);
                }
            }
        }
    }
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
    let _ = std::fs::remove_file(&pid);
    let _ = std::fs::remove_file(&heartbeat);
    Ok(())
}

fn volume_worker(
    mixer: Arc<dyn VolumeControl>,
) -> (mpsc::Sender<i32>, mpsc::Receiver<VolumeUpdate>) {
    let (requests, mut pending) = mpsc::channel(16);
    let (updates, results) = mpsc::channel(16);
    tokio::spawn(async move {
        let initial_mixer = mixer.clone();
        let _ = tokio::task::spawn_blocking(move || initial_mixer.get()).await;
        while let Some(delta) = pending.recv().await {
            let mixer = mixer.clone();
            match tokio::task::spawn_blocking(move || mixer.step_with_change(delta)).await {
                Ok(Ok((status, changed))) => {
                    let update = VolumeUpdate {
                        percent: status.percent,
                        changed,
                        up: delta > 0,
                    };
                    if updates.send(update).await.is_err() {
                        break;
                    }
                }
                Ok(Err(e)) => tracing::warn!("громкость: {e}"),
                Err(e) => tracing::warn!("задача регулировки громкости: {e}"),
            }
        }
    });
    (requests, results)
}

/// Короткая причина для озвучки. Технический текст остаётся в журнале, а
/// пользователь слышит, что именно сломалось, а не только сигнал ошибки.
fn error_reason(error: &str) -> Option<&'static str> {
    let e = error.to_lowercase();
    if e.contains("отмен") || e.contains("tts") || e.contains("alsa") {
        return None;
    }
    if e.contains("tool_use_failed") || e.contains("did not match schema") {
        Some("Модель не смогла выполнить действие.")
    } else if e.contains("распознаван") {
        Some("Распознавание речи сейчас недоступно.")
    } else if e.contains("тайм-аут")
        || e.contains("timeout")
        || e.contains("время ответа")
        || e.contains("молчит дольше")
    {
        Some("Сервис не ответил вовремя.")
    } else if e.contains("llm") || e.contains("модел") {
        Some("Не смог получить ответ от модели.")
    } else if e.contains("connect")
        || e.contains("dns")
        || e.contains("network")
        || e.contains("сеть")
        || e.contains("связ")
    {
        Some("Нет связи с сервисом.")
    } else {
        Some("Запрос не выполнен из-за внутренней ошибки.")
    }
}

impl App {
    fn sync_detector_state(&self) {
        let stage = match self.mode {
            Mode::Idle => DetectStage::Idle,
            Mode::Listening if self.follow_up => DetectStage::ListeningFollowUp,
            Mode::Listening => DetectStage::Listening,
            Mode::Thinking => DetectStage::Thinking,
        };
        self.detect_ctrl.set_stage(stage);
        self.detect_ctrl.set_muted(self.muted);
        self.detect_ctrl
            .set_announcement(self.announcement.is_some());
        self.detect_ctrl.set_barge_in(self.dialog.barge_in);
        self.detect_ctrl.set_playback_state(
            self.playback.is_playing(),
            self.media_playing(),
            self.vad.in_speech(),
        );
    }

    fn reload_config(&mut self) -> Result<String> {
        self.configure(None, false)
    }
    fn configure(&mut self, settings: Option<Settings>, reset: bool) -> Result<String> {
        let loaded = Config::load(&self.config_path).map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut cfg = loaded.config;
        if let Some(ref values) = settings {
            values.apply(&mut cfg)?
        } else if !reset {
            load_settings(&mut cfg)?
        }
        let mut stt_cfg = cfg.stt.clone();
        stt_cfg.proxy = cfg.proxy_for(&stt_cfg.proxy).to_owned();
        let mut tts_cfg = cfg.tts.clone();
        tts_cfg.proxy = cfg.proxy_for(&tts_cfg.proxy).to_owned();
        let mut llm_cfg = cfg.llm.clone();
        llm_cfg.proxy = cfg.proxy_for(&llm_cfg.proxy).to_owned();
        let stt = Arc::from(stt_from_config(&stt_cfg, &loaded.secrets)?);
        let tts = Arc::from(tts_from_config(&tts_cfg, &loaded.secrets)?);
        let llm = Arc::new(OpenAiLlm::new(&llm_cfg, &loaded.secrets)?);
        if let Some(ref values) = settings {
            petrovich_core::jsonfile::write_atomic(
                &cfg.daemon.state_dir.join("settings.json"),
                values,
            )?;
        }
        if reset {
            if let Err(e) = std::fs::remove_file(cfg.daemon.state_dir.join("settings.json")) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(e.into());
                }
            }
        }
        let threshold = cfg
            .wakeword
            .threshold
            .map(|v| (v + cfg.wakeword.sensitivity).clamp(0.05, 0.999))
            .unwrap_or(self.initial_threshold);
        self.wake_base_threshold = threshold;
        self.wake_guard.update_config(&cfg.wakeword);
        self.settings = Settings::from_config(&cfg, threshold);
        self.turn.night = cfg.night.clone();
        self.apply_wake_threshold();
        self.turn.addressee_check = cfg.dialog.addressee_check;
        self.turn.guard_after_web = cfg.tools.guard_after_web;
        self.turn.tts_cache = crate::tts_cache::TtsCache::with_disk(
            cfg.tts.cache_max_entries,
            cfg.tts_cache_dir(),
            cfg.tts.cache_disk_max_bytes,
        )
        .for_voice(&cfg.tts.model, &cfg.tts.voice);
        self.turn.stt = stt;
        self.turn.tts = tts;
        self.turn.llm = llm;
        self.turn.max_tool_rounds = cfg.dialog.max_tool_rounds;
        self.turn.local_intents = cfg.dialog.local_intents;
        self.turn.follow_up_after_command = cfg.dialog.follow_up_after_command;
        self.dialog = cfg.dialog.clone();
        self.vad_follow_up_bonus_db = cfg.vad.follow_up_margin_bonus_db;
        self.max_utterance_ms = cfg.vad.max_utterance_ms.max(1_000);
        self.volume_step = cfg.hardware.volume_step;
        self.vad.update_params(
            cfg.vad.min_speech_ms,
            cfg.vad.silence_ms,
            cfg.vad.short_silence_ms,
            cfg.vad.short_utterance_ms,
            cfg.vad.resume_pause_ms,
            cfg.vad.max_utterance_ms,
            cfg.vad.energy_margin_db,
            cfg.vad.absolute_db,
            cfg.vad.activation_boost_db,
            cfg.vad.activation_boost_ms,
        );
        self.history.set_system_prompt(cfg.llm.system_prompt);
        if let Some(memory) = &self.memory {
            if let Ok(mut guard) = memory.write() {
                guard.update_limits(
                    cfg.memory.max_entries,
                    cfg.memory.max_chars,
                    cfg.memory.prompt_chars,
                );
            }
        }
        self.detect_ctrl.set_barge_in(self.dialog.barge_in);
        Ok(format!(
            "конфигурация обновлена (LLM {}, STT {:?}, TTS {:?})",
            cfg.llm.model, cfg.stt.provider, cfg.tts.provider
        ))
    }

    async fn on_control(&mut self, req: ControlRequest) {
        let resp = match req.command {
            ControlCommand::Status => {
                let (mem_pinned, mem_facts) = self
                    .memory
                    .as_ref()
                    .and_then(|m| m.read().ok())
                    .map(|m| (m.pinned().len(), m.facts().len()))
                    .unwrap_or((0, 0));
                let timers = self.turn.tools.timer_manager().count().await;
                let alarms = self.alarms.count().await;
                ControlResponse::ok_data(serde_json::json!({
                    "version": petrovich_core::VERSION,
                    "mode": format!("{:?}", self.mode),
                    "cpu_percent":self.cpu.percent,
                    "uptime_s": self.started.elapsed().as_secs(),
                    "muted": self.muted,
                    "follow_up": self.follow_up,
                    "media_playing": self.media_playing(),
                    "vad_noise_db": (self.vad.noise_db() * 10.0).round() / 10.0,
                    "vad_threshold_db": (self.vad.threshold_db() * 10.0).round() / 10.0,
                    "vad_tflite": self.vad.uses_tflite(),
                    "timers": timers,
                    "alarms": alarms,
                    "memory_pinned": mem_pinned,
                    "memory_facts": mem_facts,
                    "last_timings": self.last_timings,
                    "timings":self.timings,
                    "night":self.turn.night.active(),
                    "wake": {
                        "threshold_base": (self.wake_base_threshold * 100.0).round() / 100.0,
                        "threshold": (self.wake_threshold() * 100.0).round() / 100.0,
                        "stats": self.wake_guard.stats(),
                    },
                }))
            }
            ControlCommand::Say { text } => {
                let text = text.trim().to_owned();
                if text.is_empty() {
                    ControlResponse::err("пустой текст для озвучки")
                } else {
                    self.announce(text, None, AfterAnnouncement::Idle);
                    ControlResponse::ok_msg("поставлено в озвучку")
                }
            }
            ControlCommand::Ask { text, speak } => {
                if text.trim().is_empty() {
                    ControlResponse::err("пустой вопрос")
                } else if self.mode != Mode::Idle || self.announcement.is_some() {
                    ControlResponse::err("Петрович занят")
                } else {
                    self.reply = Some(req.reply);
                    self.start_request(RequestInput::Text(text.trim().to_owned(), speak));
                    return;
                }
            }
            ControlCommand::ResetSettings => match self.configure(None, true) {
                Ok(msg) => ControlResponse::ok_msg(msg),
                Err(e) => ControlResponse::err(e.to_string()),
            },
            ControlCommand::Settings => ControlResponse::ok_data(serde_json::json!(self.settings)),
            ControlCommand::Configure {
                llm,
                stt,
                tts,
                voice,
                threshold,
            } => match self.configure(
                Some(Settings {
                    llm,
                    stt,
                    tts,
                    voice,
                    threshold,
                }),
                false,
            ) {
                Ok(msg) => ControlResponse::ok_msg(msg),
                Err(e) => ControlResponse::err(e.to_string()),
            },
            ControlCommand::History => {
                self.history.expire_if_idle();
                let messages: Vec<_> = self
                    .history
                    .snapshot()
                    .into_iter()
                    .filter(|m| {
                        matches!(
                            m.role,
                            petrovich_core::chat::Role::User
                                | petrovich_core::chat::Role::Assistant
                        ) && m.content.is_some()
                    })
                    .map(|m| serde_json::json!({"role":m.role,"text":m.content}))
                    .collect();
                ControlResponse::ok_data(serde_json::json!(messages))
            }
            ControlCommand::ClearHistory => {
                if self.task.is_some() {
                    ControlResponse::err("дождитесь конца ответа")
                } else {
                    self.history.reset();
                    self.last_answer.clear();
                    self.turn.recent.clear();
                    ControlResponse::ok_msg("История очищена")
                }
            }
            ControlCommand::Routines => {
                ControlResponse::ok_data(serde_json::json!(self.turn.routines.list().await))
            }
            ControlCommand::EditRoutine { id, text } => {
                match self.turn.routines.edit(id, text.as_deref()).await {
                    Ok(msg) => ControlResponse::ok_msg(msg),
                    Err(e) => ControlResponse::err(e.to_string()),
                }
            }
            ControlCommand::Execute { tool, args } => {
                if !matches!(
                    tool.as_str(),
                    "music" | "youtube" | "timer" | "alarm" | "volume"
                ) {
                    ControlResponse::err("недоступная команда")
                } else {
                    let tools =
                        self.turn.tools.clone().with_volume_chimes(
                            self.dialog.state_chimes && !self.turn.night.active(),
                        );
                    tokio::spawn(async move {
                        let resp = match tools.execute(&tool, &args.to_string()).await {
                            Ok(r) => ControlResponse::ok_msg(r.content),
                            Err(e) => ControlResponse::err(e.to_string()),
                        };
                        let _ = req.reply.send(resp);
                    });
                    return;
                }
            }
            ControlCommand::Reload => match self.reload_config() {
                Ok(msg) => ControlResponse::ok_msg(msg),
                Err(e) => ControlResponse::err(format!("{e:#}")),
            },
            ControlCommand::EditFact { old, text, pinned } => match &self.memory {
                Some(memory) => match memory
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .edit_exact(&old, text.as_deref(), pinned)
                {
                    Ok(true) => ControlResponse::ok_msg("Память обновлена"),
                    Ok(false) => ControlResponse::err("Запись изменилась или уже есть"),
                    Err(e) => ControlResponse::err(e.to_string()),
                },
                None => ControlResponse::err("память выключена"),
            },
            ControlCommand::MemoryList => match &self.memory {
                Some(m) => {
                    let g = m.read().unwrap_or_else(|e| e.into_inner());
                    ControlResponse::ok_data(serde_json::json!({
                        "pinned": g.pinned(),
                        "facts": g.facts(),
                    }))
                }
                None => ControlResponse::err("память выключена"),
            },
            ControlCommand::MemoryAdd { text, pinned } => match &self.memory {
                Some(m) => {
                    let res = {
                        let mut g = m.write().unwrap_or_else(|e| e.into_inner());
                        g.add_pinned(&text, pinned)
                    };
                    match res {
                        Ok(true) => ControlResponse::ok_msg("сохранено"),
                        Ok(false) => ControlResponse::ok_msg("уже есть в памяти"),
                        Err(e) => ControlResponse::err(e.to_string()),
                    }
                }
                None => ControlResponse::err("память выключена"),
            },
            ControlCommand::MemoryForget { text } => match &self.memory {
                Some(m) => {
                    let res = {
                        let mut g = m.write().unwrap_or_else(|e| e.into_inner());
                        g.forget(&text)
                    };
                    match res {
                        Ok(n) => ControlResponse::ok_msg(format!("удалено записей: {n}")),
                        Err(e) => ControlResponse::err(e.to_string()),
                    }
                }
                None => ControlResponse::err("память выключена"),
            },
            ControlCommand::MemoryPin { text, pinned } => match &self.memory {
                Some(m) => {
                    let res = {
                        let mut g = m.write().unwrap_or_else(|e| e.into_inner());
                        if pinned {
                            g.pin(&text)
                        } else {
                            g.unpin(&text)
                        }
                    };
                    match res {
                        Ok(n) => ControlResponse::ok_msg(format!("обновлено записей: {n}")),
                        Err(e) => ControlResponse::err(e.to_string()),
                    }
                }
                None => ControlResponse::err("память выключена"),
            },
            ControlCommand::Timers => {
                let timers: Vec<serde_json::Value> = self
                    .turn
                    .tools
                    .timer_manager()
                    .list()
                    .await
                    .into_iter()
                    .map(|t| {
                        serde_json::json!({
                            "id": t.id,
                            "label": t.label,
                            "remaining_s": t.remaining_s,
                        })
                    })
                    .collect();
                let alarms: Vec<serde_json::Value> = self
                    .alarms
                    .list()
                    .await
                    .into_iter()
                    .map(|a| {
                        serde_json::json!({
                            "id": a.id,
                            "label": a.label,
                            "hour": a.hour,
                            "minute": a.minute,
                            "repeat": a.repeat,
                            "ringing": a.ringing,
                        })
                    })
                    .collect();
                ControlResponse::ok_data(serde_json::json!({
                    "timers": timers,
                    "alarms": alarms,
                }))
            }
            ControlCommand::Logs { lines } => {
                let log_path = self
                    .config_path
                    .parent()
                    .unwrap_or(Path::new("/data/petrovich"))
                    .join("log/petrovichd.log");
                match std::fs::read_to_string(&log_path) {
                    Ok(content) => {
                        let all: Vec<&str> = content.lines().collect();
                        let take = lines.clamp(1, 500);
                        let start = all.len().saturating_sub(take);
                        ControlResponse::ok_data(serde_json::json!({
                            "path": log_path.display().to_string(),
                            "lines": &all[start..],
                        }))
                    }
                    Err(e) => ControlResponse::err(format!("{}: {e}", log_path.display())),
                }
            }
        };
        let _ = req.reply.send(resp);
    }

    fn tick(&mut self) {
        write_heartbeat(&self.heartbeat);
        self.cpu.sample();
        let night = self.turn.night.active();
        if self.last_night != Some(night) {
            self.last_night = Some(night);
            let _ = self.ui.send(UiEvent::Night(night));
        }
        self.apply_wake_threshold();
        self.update_media_display();
    }

    /// Действующий порог детектора: базовый, плюс надбавка после ложных
    /// срабатываний (спадает со временем), плюс ночная надбавка.
    fn wake_threshold(&self) -> f32 {
        self.wake_guard.threshold(
            self.wake_base_threshold,
            self.turn.night.active(),
            Instant::now(),
        )
    }

    fn apply_wake_threshold(&self) {
        self.detect_ctrl.threshold.store(
            self.wake_threshold().to_bits(),
            std::sync::atomic::Ordering::Release,
        );
    }

    /// Активация голосом подтвердилась настоящим запросом.
    fn wake_confirmed(&mut self) {
        self.wake_guard.confirm(Instant::now());
        self.apply_wake_threshold();
    }

    /// Активация оказалась ложной. Возвращает `true`, если это была
    /// неподтверждённая активация голосом: тогда отвечать нельзя ничем.
    fn wake_false(&mut self, why: FalseWake) -> bool {
        let was_wake = self.wake_guard.reject(why, Instant::now());
        if was_wake {
            self.apply_wake_threshold();
            tracing::info!("порог активации сейчас {:.2}", self.wake_threshold());
        }
        was_wake
    }

    fn update_media_display(&mut self) {
        #[cfg(feature = "youtube")]
        let video = self.youtube.as_ref().filter(|yt| yt.is_playing());
        #[cfg(not(feature = "youtube"))]
        let video: Option<&()> = None;
        let music = self
            .music
            .as_ref()
            .filter(|music| music.is_playing().unwrap_or(false));
        // Одно достоверное состояние плеера вместо событий от разных инструментов.
        let position = if let Some(_video) = video {
            #[cfg(feature = "youtube")]
            {
                self.last_playback_video = true;
                _video.position_now()
            }
            #[cfg(not(feature = "youtube"))]
            None
        } else if let Some(music) = music {
            self.last_playback_video = false;
            music.position().ok().flatten()
        } else {
            None
        };
        if let Some((position_s, duration_s)) = position {
            let _ = self.ui.send(UiEvent::Playback {
                playing: true,
                title: String::new(),
                position_s,
                duration_s,
            });
            self.playback_displayed = true;
        } else if std::mem::take(&mut self.playback_displayed) {
            let _ = self.ui.send(UiEvent::PlaybackStopped);
        }
    }

    fn enter_idle(&mut self) {
        self.mode = Mode::Idle;
        #[cfg(feature = "youtube")]
        if let Some(yt) = &self.youtube {
            yt.unduck();
        }
        self.release_music_duck();
        self.pre_roll.clear();
        self.wake_levels.clear();
        // Итог активации, если он не учтён раньше, уже не узнать.
        self.wake_guard.abandon();
        self.detect_ctrl.request_wake_reset();
        self.follow_deadline = None;
        self.hard_deadline = None;
        self.follow_up = false;
        self.vad.reset_utterance();
        let _ = self.ui.send(UiEvent::State(VoiceState::Idle));
    }

    fn enter_processing(&mut self) {
        self.mode = Mode::Thinking;
        self.follow_deadline = None;
        self.hard_deadline = None;
        self.pre_roll.clear();
        self.vad.reset_utterance();
        self.detect_ctrl.request_wake_reset();
        let _ = self.ui.send(UiEvent::State(VoiceState::Thinking));
    }

    fn enter_listening(&mut self, follow_up: bool, preserve_utterance: bool) {
        self.mode = Mode::Listening;
        self.follow_up = follow_up;
        if !preserve_utterance {
            self.vad.reset_utterance();
        }
        // После явной активации снижаем порог, чтобы не приходилось кричать.
        // В пассивном follow-up, наоборот, НЕ снижаем порог и даём запас
        // сверху, чтобы фоновый шум/ТВ не вызывали случайные реплики.
        if follow_up {
            self.vad.set_follow_up_bonus(self.vad_follow_up_bonus_db);
        } else {
            self.vad.set_follow_up_bonus(0.0);
            self.vad.arm_activation_boost();
        }
        tracing::info!(
            "VAD: порог {:.1} dBFS (шум {:.1} dBFS, follow_up={})",
            self.vad.threshold_db(),
            self.vad.noise_db(),
            follow_up
        );
        let ms = if follow_up {
            self.dialog.follow_up_ms
        } else {
            self.dialog.listen_timeout_ms
        };
        let now = tokio::time::Instant::now();
        self.follow_deadline = Some(now + Duration::from_millis(ms));
        // Даже если VAD будет постоянно слышать «речь», сессия закончится:
        // тайм-аут можно продлить не дольше, чем на одну максимальную фразу.
        let cap_ms = ms
            .saturating_add(self.max_utterance_ms)
            .saturating_add(1_000);
        self.hard_deadline = Some(now + Duration::from_millis(cap_ms));
        self.detect_ctrl.request_wake_reset();
        let _ = self.ui.send(UiEvent::State(VoiceState::Listening));
    }

    fn feedback(&mut self, sound: ChimeSound, notice: UiNotice) {
        let _ = self.ui.send(UiEvent::Notice(notice));
        if self.dialog.state_chimes {
            self.play_feedback(sound);
        }
    }

    fn play_feedback(&mut self, sound: ChimeSound) {
        if self.turn.night.active() {
            return;
        }
        match self.chime.play_timed(sound) {
            Ok(duration) => {
                let ignore = duration + Duration::from_millis(120);
                self.command_ignore_until = tokio::time::Instant::now() + ignore;
                self.detect_ctrl.ignore_commands_for(ignore);
            }
            Err(e) => tracing::warn!("сигнал {sound:?}: {e}"),
        }
    }

    fn on_listen_timeout(&mut self) {
        if self.mode != Mode::Listening {
            return;
        }
        if let Some(utterance) = self.vad.finish() {
            self.start_turn(utterance.samples);
            return;
        }
        tracing::info!("ожидание речи истекло");
        // После срабатывания на голосовую активацию никто не заговорил:
        // скорее всего, детектор ошибся. Уходим молча, без сигнала.
        let false_wake = self.wake_false(FalseWake::Silence);
        if !self.follow_up && !false_wake && self.dialog.state_chimes {
            self.play_feedback(ChimeSound::ListeningEnd);
        }
        self.enter_idle();
    }

    fn activate(&mut self, use_pre_roll: bool) {
        if self.muted {
            return;
        }
        tracing::info!("активация: начинаю слушать");
        self.retry_available = true;
        self.duck_for_listening();
        self.enter_listening(false, false);
        let _ = self.ui.send(UiEvent::Notice(UiNotice::Listening));
        if self.dialog.wake_chime {
            self.play_feedback(ChimeSound::Listening);
        }
        if !use_pre_roll {
            self.pre_roll.clear();
            return;
        }
        let buffered: Vec<Vec<i16>> = self.pre_roll.drain(..).collect();
        let pre_db = buffered
            .iter()
            .map(|b| petrovich_audio::vad::dbfs(b))
            .fold(-120.0f32, f32::max);
        tracing::info!(
            "активация: пре-ролл {} блоков, максимум {pre_db:.1} dBFS",
            buffered.len()
        );
        for samples in buffered {
            let was_in_speech = self.vad.in_speech();
            let utts = self.vad.push(&samples);
            if let Some(d) = listen_deadline(
                tokio::time::Instant::now(),
                self.vad.in_speech(),
                was_in_speech,
                self.hard_deadline,
                self.max_utterance_ms,
                self.dialog.follow_up_ms,
            ) {
                self.follow_deadline = Some(d);
            }
            if let Some(u) = utts.into_iter().next() {
                tracing::info!("фраза из пре-ролла: {} мс, отправляю в STT", u.speech_ms);
                self.start_turn(u.samples);
                return;
            }
        }
    }

    fn duck_for_listening(&mut self) {
        #[cfg(feature = "youtube")]
        if let Some(yt) = &self.youtube {
            yt.duck();
        }
        if let Some(music) = &self.music {
            if !self.music_ducked {
                music.duck();
                self.music_ducked = true;
            }
        }
    }

    fn youtube_playing(&self) -> bool {
        #[cfg(feature = "youtube")]
        {
            self.youtube.as_ref().is_some_and(|yt| yt.is_playing())
        }
        #[cfg(not(feature = "youtube"))]
        {
            false
        }
    }

    fn media_playing(&self) -> bool {
        self.youtube_playing()
            || self
                .music
                .as_ref()
                .is_some_and(|m| m.is_playing().unwrap_or(false))
    }

    fn release_music_duck(&mut self) {
        if std::mem::take(&mut self.music_ducked) {
            if let Some(music) = &self.music {
                music.unduck();
            }
        }
    }

    fn remember_pre_roll(&mut self, samples: &[i16]) {
        if self.pre_roll_samples == 0 {
            return;
        }
        self.pre_roll.push_back(samples.to_vec());
        let mut total: usize = self.pre_roll.iter().map(Vec::len).sum();
        while total > self.pre_roll_samples {
            if let Some(front) = self.pre_roll.pop_front() {
                total = total.saturating_sub(front.len());
            } else {
                break;
            }
        }
    }

    fn on_block(&mut self, input: AnalyzedAudio) {
        let AnalyzedAudio {
            frames,
            echo_cancelled,
        } = input;
        self.echo_cancelled = echo_cancelled;
        for item in frames {
            if self.muted {
                continue;
            }
            let frame = item.frame;
            let media_playing = self.media_playing();
            for command in item.commands {
                if (self.mode == Mode::Listening || self.announcement.is_some())
                    && command != Command::Stop
                {
                    continue;
                }
                if !accept_fast_command(
                    command,
                    self.playback.is_playing() || media_playing,
                    self.echo_cancelled,
                ) {
                    tracing::debug!(
                        "быстрая команда {command:?}: нет AEC, пропускаю во время звука"
                    );
                    continue;
                }
                self.on_command(command);
            }
            if self.announcement.is_some() {
                continue;
            }
            match self.mode {
                Mode::Idle => {
                    if self.playback.is_playing() {
                        self.pre_roll.clear();
                        continue;
                    }
                    // Фон обновляет шумовую полку до активации.
                    if !media_playing {
                        self.vad.observe_background(&frame.samples);
                    }
                    self.remember_pre_roll(&frame.samples);
                    self.wake_levels.push(&frame.samples);
                    if let Some(d) = item.wake_hit {
                        let peak = self.wake_levels.peak_db();
                        let noise = self.vad.noise_db();
                        if !self.wake_guard.admit(peak, noise) {
                            tracing::info!(
                                "слово активации отклонено: score {:.4}, уровень {:.1} dBFS \
                                 при шуме {noise:.1} dBFS",
                                d.score,
                                peak.unwrap_or(-120.0)
                            );
                            continue;
                        }
                        tracing::info!(
                            "слово активации: score {:.4}, уровень {:.1} dBFS при шуме \
                             {noise:.1} dBFS, порог {:.2}",
                            d.score,
                            peak.unwrap_or(-120.0),
                            self.wake_threshold()
                        );
                        // До activate: фраза из пре-ролла может сразу уйти в
                        // STT, и ход должен знать, что активация не подтверждена.
                        self.wake_guard.begin();
                        self.activate(true);
                    }
                }
                Mode::Listening => {
                    if self.playback.is_playing() && !self.echo_cancelled {
                        continue;
                    }
                    let level_db = petrovich_audio::vad::dbfs(&frame.samples);
                    let level = ((level_db - self.vad.threshold_db()) / 6.0)
                        .ceil()
                        .clamp(0.0, 4.0) as u8;
                    let _ = self.ui.send(UiEvent::InputLevel(level));
                    if self.follow_up && item.wake_hit.is_some() {
                        tracing::info!("слово активации в follow-up: продлеваю окно");
                        let now = tokio::time::Instant::now();
                        let ms = self.dialog.follow_up_ms;
                        self.follow_deadline = Some(now + Duration::from_millis(ms));
                        self.hard_deadline = Some(
                            now + Duration::from_millis(
                                ms.saturating_add(self.max_utterance_ms)
                                    .saturating_add(1_000),
                            ),
                        );
                        self.vad.set_follow_up_bonus(0.0);
                        self.vad.arm_activation_boost();
                    }
                    let was_in_speech = self.vad.in_speech();
                    let utts = self.vad.push(&frame.samples);
                    if let Some(d) = listen_deadline(
                        tokio::time::Instant::now(),
                        self.vad.in_speech(),
                        was_in_speech,
                        self.hard_deadline,
                        self.max_utterance_ms,
                        self.dialog.follow_up_ms,
                    ) {
                        self.follow_deadline = Some(d);
                    }
                    if !was_in_speech && self.vad.in_speech() {
                        tracing::info!("VAD: речь пошла");
                    } else if was_in_speech && !self.vad.in_speech() {
                        tracing::info!("VAD: речь закончилась");
                    }
                    if let Some(u) = utts.into_iter().next() {
                        tracing::info!(
                            "фраза: {} мс (речь {} мс), отправляю в STT",
                            u.speech_ms,
                            u.voiced_ms
                        );
                        self.start_turn(u.samples);
                    }
                }
                Mode::Thinking => {
                    if !self.dialog.barge_in {
                        continue;
                    }
                    if self.dialog.barge_in_voice
                        && self.playback.is_playing()
                        && self.echo_cancelled
                    {
                        let _ = self.vad.push(&frame.samples);
                        if self.vad.in_speech() {
                            tracing::info!("бардж-ин по голосу");
                            self.abort_turn();
                            self.playback.stop();
                            self.duck_for_listening();
                            self.enter_listening(true, true);
                            continue;
                        }
                    }
                    if self.playback.is_playing() && !self.echo_cancelled {
                        continue;
                    }
                    if item.wake_hit.is_some() {
                        tracing::info!("бардж-ин");
                        self.abort_turn();
                        self.playback.stop();
                        self.duck_for_listening();
                        self.enter_listening(true, false);
                    }
                }
            }
        }
    }

    fn start_turn(&mut self, pcm: Vec<i16>) {
        self.start_request(RequestInput::Voice(pcm));
    }
    fn start_request(&mut self, input: RequestInput) {
        self.history.expire_if_idle();
        let mut snapshot = self.history.snapshot();
        if let Some(memory) = &self.memory {
            inject_shared(memory, &mut snapshot);
        }
        tracing::info!("ход диалога: STT → LLM → TTS");
        let origin = match input {
            RequestInput::Voice(_) if self.wake_guard.is_pending() => TurnOrigin::Wake,
            RequestInput::Voice(_) if self.follow_up => TurnOrigin::FollowUp,
            _ => TurnOrigin::Direct,
        };
        self.enter_processing();
        if matches!(input, RequestInput::Voice(_)) {
            self.feedback(ChimeSound::Heard, UiNotice::Heard);
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.turn.cancelled = Arc::default();
        let mut ctx = self.turn.clone();
        ctx.origin = origin;
        ctx.playback = self.playback.for_current_generation();
        ctx.tools = ctx
            .tools
            .with_volume_chimes(self.dialog.state_chimes && !ctx.night.active())
            .with_chime(Arc::new(self.chime.for_current_generation()));
        ctx.speech_started = Some((generation, self.speech_tx.clone()));
        let tx = self.task_tx.clone();
        let timeout = Duration::from_millis(self.dialog.response_timeout_ms);
        self.task = Some(tokio::spawn(async move {
            let request = async {
                match input {
                    RequestInput::Voice(pcm) => run_turn(&ctx, snapshot, pcm).await,
                    RequestInput::Text(text, speak) => {
                        run_text_turn(&ctx, snapshot, text, speak).await
                    }
                }
            };
            let result = match tokio::time::timeout(timeout, request).await {
                Ok(Ok(o)) => Ok(o),
                Ok(Err(e)) => Err(format!("{e:#}")),
                Err(_) => Err("превышено время ответа".into()),
            };
            let _ = tx.send(TurnEvent { generation, result }).await;
        }));
    }

    fn on_speech_started(&mut self, generation: u64) {
        if self.mode == Mode::Thinking && generation == self.generation {
            let _ = self.ui.send(UiEvent::State(VoiceState::Speaking));
        }
    }

    fn on_turn(&mut self, ev: TurnEvent) {
        if ev.generation != self.generation {
            return;
        }
        self.task = None;
        let remote = self.reply.is_some();
        if let Some(reply) = self.reply.take() {
            let resp = match &ev.result {
                Ok(outcome) => ControlResponse::ok_data(
                    serde_json::json!({"answer":outcome.spoken,"timings":outcome.timings}),
                ),
                Err(e) => ControlResponse::err(e.clone()),
            };
            let _ = reply.send(resp);
        }
        match ev.result {
            Ok(outcome) => {
                self.last_timings = Some(outcome.timings.clone());
                if self.timings.len() == 32 {
                    self.timings.pop_front();
                }
                self.timings.push_back(outcome.timings.clone());
                if outcome.no_request == Some(NoRequest::WakeOnly) {
                    // STT услышал имя: человек действительно позвал.
                    self.wake_confirmed();
                    self.enter_listening(self.follow_up, false);
                    return;
                }
                if outcome.no_request == Some(NoRequest::NotAddressed) {
                    // Реплика из телевизора или чужого разговора: молча
                    // возвращаемся в ожидание.
                    self.wake_false(FalseWake::NotAddressed);
                    self.enter_idle();
                    return;
                }
                if outcome.no_request == Some(NoRequest::Unclear) {
                    // В пассивном окне follow-up шум или тишина означают, что
                    // человек закончил разговор: тихо выходим в Idle, а НЕ
                    // переспрашиваем «Не расслышал» из ниоткуда. После
                    // активации голосом неразборчивая речь — чаще всего ложное
                    // срабатывание, и голосовой переспрос будит дом; он только
                    // по `dialog.reprompt_unclear`. После кнопки человек точно
                    // рядом, переспросить можно.
                    let false_wake = self.wake_false(FalseWake::Unclear);
                    if !self.follow_up
                        && (!false_wake || self.dialog.reprompt_unclear)
                        && std::mem::take(&mut self.retry_available)
                    {
                        self.announce(
                            "Не расслышал. Повтори, пожалуйста.",
                            None,
                            AfterAnnouncement::Retry,
                        );
                    } else {
                        self.enter_idle();
                    }
                    return;
                }
                if outcome.control.is_some() || !outcome.spoken.is_empty() {
                    self.wake_confirmed();
                }
                tracing::debug!("ответ: {}", outcome.spoken);
                if outcome.control.is_none() && !outcome.spoken.is_empty() {
                    let user = outcome.messages.first().cloned();
                    if !self.history.push_turn(outcome.messages) {
                        if let Some(user) = user {
                            self.history
                                .push_turn(vec![user, ChatMessage::assistant(&outcome.spoken)]);
                        }
                    }
                    self.last_answer = outcome.spoken.clone();
                }
                if outcome.spoken.is_empty() && outcome.control.is_none() {
                    // Модель промолчала. После неподтверждённой активации
                    // голосом это не повод говорить «не получилось».
                    if self.follow_up || self.wake_guard.is_pending() {
                        self.enter_idle();
                    } else {
                        self.announce(
                            "Не получилось ответить. Скажи «Петрович» и попробуй ещё раз.",
                            None,
                            AfterAnnouncement::Idle,
                        );
                    }
                    return;
                }
                match outcome.control {
                    Some(ControlAction::ResetDialog) => {
                        self.feedback(ChimeSound::Cleared, UiNotice::Cleared);
                        self.history.reset();
                        self.turn.recent.clear();
                        self.last_answer.clear();
                        self.enter_idle();
                    }
                    Some(ControlAction::RepeatLast) => {
                        let text = if self.last_answer.is_empty() {
                            "Пока нечего повторять.".to_owned()
                        } else {
                            self.last_answer.clone()
                        };
                        self.announce(text, None, AfterAnnouncement::FollowUp);
                    }
                    Some(ControlAction::StopSpeaking) => {
                        self.playback.stop();
                        self.dismiss_ringing_alarm();
                        self.feedback(ChimeSound::Stopped, UiNotice::Stopped);
                        self.enter_idle();
                    }
                    Some(ControlAction::EndDialog) => {
                        self.playback.stop();
                        let _ = self.ui.send(UiEvent::Notice(UiNotice::Done));
                        self.enter_idle();
                    }
                    None => {
                        let _ = self.ui.send(UiEvent::Notice(UiNotice::Done));
                        if outcome.keep_listening && !remote {
                            self.listen_after_answer();
                        } else {
                            self.enter_idle();
                        }
                    }
                }
            }
            Err(e) => {
                if remote {
                    self.playback.stop();
                    self.enter_idle();
                    return;
                }
                tracing::warn!("ход диалога: {e}");
                self.playback.stop();
                self.feedback(ChimeSound::Error, UiNotice::Error);
                // Распознавание упало до того, как стало ясно, звал ли кто-то
                // Петровича: после активации голосом хватит сигнала ошибки.
                let unconfirmed =
                    self.wake_guard.is_pending() && e.to_lowercase().contains("распознаван");
                match error_reason(&e) {
                    Some(reason) if !unconfirmed => {
                        self.announce(reason, None, AfterAnnouncement::Idle);
                    }
                    _ => self.enter_idle(),
                }
            }
        }
    }

    fn listen_after_answer(&mut self) {
        self.retry_available = true;
        // После запуска или продолжения медиа возвращаем ему громкость
        // сразу после реплики. Для нового запроса остаётся активация.
        if self.muted || self.media_playing() {
            self.enter_idle();
        } else {
            self.duck_for_listening();
            self.enter_listening(true, false);
            if self.dialog.state_chimes {
                self.play_feedback(ChimeSound::Done);
            }
        }
    }

    /// Объявление владеет голосовым трактом до завершения или отмены.
    /// При замене сначала убираем старый звук, затем ставим новый сигнал.
    fn announce(
        &mut self,
        text: impl Into<String>,
        sound: Option<ChimeSound>,
        after: AfterAnnouncement,
    ) {
        self.start_announcement(Some(text.into()), sound, after, None);
    }

    fn start_announcement(
        &mut self,
        text: Option<String>,
        sound: Option<ChimeSound>,
        after: AfterAnnouncement,
        alert: Option<UiAlert>,
    ) {
        self.stop_announcement();
        if self.task.is_some() {
            self.abort_turn();
            self.playback.stop();
        }
        self.enter_processing();
        self.duck_for_listening();
        if alert.is_some() {
            let _ = self.ui.send(UiEvent::Alert(alert));
        }
        if let Some(sound) = sound {
            let percent = if sound == ChimeSound::Alarm {
                self.turn.night.alarm_percent
            } else {
                100
            };
            if let Err(e) = self.chime.play_scaled(sound, percent) {
                tracing::warn!("сигнал объявления: {e}");
            }
        }
        self.generation = self.generation.wrapping_add(1);
        let mut ctx = self.turn.clone();
        ctx.playback = self.playback.for_current_generation();
        ctx.speech_started = Some((self.generation, self.speech_tx.clone()));
        let timeout = if alert.is_some() {
            Duration::from_secs(10)
        } else {
            Duration::from_millis(self.dialog.response_timeout_ms)
        };
        let task = tokio::spawn(async move {
            tokio::time::timeout(timeout, async {
                let play = async {
                    if let Some(text) = text {
                        if sound.is_some() {
                            ctx.playback.wait_idle().await?;
                        }
                        speak_text(&ctx, &text).await
                    } else {
                        ctx.playback.wait_idle().await
                    }
                };
                if alert.is_some() {
                    let (result, ()) =
                        tokio::join!(play, tokio::time::sleep(Duration::from_secs(1)));
                    result
                } else {
                    play.await
                }
            })
            .await
            .context("превышено время объявления")?
        });
        self.announcement = Some(Announcement { task, after, alert });
    }

    fn enqueue_alarm(&mut self, alarm: AlarmFired) {
        if !alarm.is_active()
            || (self
                .ringing_alarm
                .as_ref()
                .is_some_and(|ringing| ringing.id == alarm.id)
                && self
                    .announcement
                    .as_ref()
                    .is_some_and(|a| matches!(a.alert, Some(UiAlert::Alarm { .. }))))
            || self
                .pending_alerts
                .iter()
                .any(|a| matches!(a, Alert::Alarm(a) if a.id == alarm.id))
        {
            return;
        }
        self.pending_alerts.push_back(Alert::Alarm(alarm));
    }

    fn start_next_alert(&mut self) {
        if self
            .announcement
            .as_ref()
            .is_some_and(|a| a.alert.is_some())
        {
            return;
        }
        while let Some(alert) = self.pending_alerts.pop_front() {
            let (text, sound, alert) = match alert {
                Alert::Timer(timer) => {
                    tracing::info!("сработал таймер {}", timer.id);
                    let text = (!timer.label.is_empty() && timer.label != "таймер")
                        .then(|| format!("Таймер «{}» сработал.", timer.label));
                    (text, ChimeSound::Timer, UiAlert::Timer)
                }
                Alert::Alarm(alarm) => {
                    if !alarm.is_active() {
                        continue;
                    }
                    tracing::info!("звонит будильник {}", alarm.id);
                    let display = UiAlert::Alarm {
                        hour: alarm.hour,
                        minute: alarm.minute,
                    };
                    self.ringing_alarm = Some(alarm);
                    (None, ChimeSound::Alarm, display)
                }
            };
            self.start_announcement(text, Some(sound), AfterAnnouncement::Idle, Some(alert));
            break;
        }
    }

    fn on_announcement_finished(
        &mut self,
        result: std::result::Result<Result<()>, tokio::task::JoinError>,
    ) {
        let Some(announcement) = self.announcement.take() else {
            return;
        };
        if announcement.alert.is_some() {
            let _ = self.ui.send(UiEvent::Alert(None));
        }
        if let Err(e) = result
            .context("задача объявления")
            .and_then(|result| result)
        {
            tracing::warn!("объявление: {e:#}");
            self.playback.stop();
            if !matches!(announcement.after, AfterAnnouncement::Idle) {
                self.feedback(ChimeSound::Error, UiNotice::Error);
            }
            self.enter_idle();
            return;
        }
        match announcement.after {
            AfterAnnouncement::Idle => self.enter_idle(),
            AfterAnnouncement::FollowUp => self.listen_after_answer(),
            AfterAnnouncement::Retry => {
                self.duck_for_listening();
                self.enter_listening(true, false);
            }
        }
    }

    fn stop_announcement(&mut self) -> bool {
        let Some(announcement) = self.announcement.take() else {
            return false;
        };
        if announcement.alert.is_some() {
            let _ = self.ui.send(UiEvent::Alert(None));
        }
        announcement.task.abort();
        self.generation = self.generation.wrapping_add(1);
        self.playback.stop();
        true
    }

    fn stop_foreground_announcement(&mut self) -> bool {
        let is_alarm = self
            .announcement
            .as_ref()
            .is_some_and(|a| matches!(a.alert, Some(UiAlert::Alarm { .. })));
        if is_alarm {
            self.dismiss_ringing_alarm();
        }
        self.stop_announcement()
    }

    /// Отключает звонящий будильник, не дожидаясь, пока он доиграет.
    fn dismiss_ringing_alarm(&mut self) {
        if let Some(alarm) = self.ringing_alarm.take().filter(AlarmFired::is_active) {
            alarm.silence();
            let id = alarm.id;
            self.pending_alerts
                .retain(|a| !matches!(a, Alert::Alarm(a) if a.id == id));
            let alarms = self.alarms.clone();
            tokio::spawn(async move {
                alarms.dismiss(id).await;
            });
        }
    }

    fn abort_turn(&mut self) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(ControlResponse::err("запрос отменён"));
        }
        self.turn
            .cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        self.generation = self.generation.wrapping_add(1);
        if let Some(t) = self.task.take() {
            t.abort();
        }
        // Ход прерван: был ли запрос настоящим, уже не узнать.
        self.wake_guard.abandon();
    }

    fn change_volume(&mut self, delta: i32) {
        if let Err(e) = self.volume_requests.try_send(delta) {
            tracing::warn!("очередь регулировки громкости: {e}");
        }
    }

    /// Короткое подтверждение изменения громкости. Звук не ставится поверх
    /// ответа или объявления: иначе тик доиграл бы уже после речи и сбивал
    /// с толку. Тик звучит на каждом реальном шаге, включая кнопки и
    /// быстрые голосовые команды.
    fn volume_tick(&mut self, up: bool) {
        if !self.dialog.state_chimes {
            return;
        }
        if self.announcement.is_some() {
            return;
        }
        if self.playback.is_playing() {
            return;
        }
        let sound = if up {
            ChimeSound::VolumeUp
        } else {
            ChimeSound::VolumeDown
        };
        self.play_feedback(sound);
    }

    fn on_command(&mut self, command: Command) {
        tracing::info!("быстрая команда: {command:?}");
        match command {
            Command::Next | Command::Previous => {
                if !self.youtube_playing() {
                    if command == Command::Next {
                        self.music_call(|m| m.next());
                    } else {
                        self.music_call(|m| m.previous());
                    }
                }
            }
            Command::Play => {
                #[cfg(feature = "youtube")]
                if let Some(yt) = &self.youtube {
                    if yt.is_playing() {
                        return;
                    }
                    if self.last_playback_video && yt.is_paused() {
                        if let Err(e) = yt.resume_playback() {
                            tracing::warn!("быстрая команда: YouTube: {e:#}");
                        }
                        self.update_media_display();
                        return;
                    }
                }
                let Some(music) = self.music.clone() else {
                    tracing::debug!("быстрая команда: музыка не настроена");
                    return;
                };
                tokio::spawn(async move {
                    if let Err(e) = music.resume_checked().await {
                        tracing::warn!("быстрая команда: музыка: {e:#}");
                    }
                });
            }
            Command::Stop => self.global_stop(),
            Command::VolumeUp => self.change_volume(self.volume_step),
            Command::VolumeDown => self.change_volume(-self.volume_step),
        }
    }

    fn music_call<F>(&self, f: F)
    where
        F: FnOnce(&dyn MusicControl) -> petrovich_core::Result<()>,
    {
        let Some(music) = self.music.as_ref() else {
            tracing::debug!("быстрая команда: музыка не настроена");
            return;
        };
        if let Err(e) = f(music.as_ref()) {
            tracing::warn!("быстрая команда: музыка: {e}");
        }
    }

    /// Глобальная «пауза»/«стоп»/«хватит»: останавливает только то, что
    /// сейчас на переднем плане, а не всё сразу.
    fn global_stop(&mut self) {
        // Объявление (таймер, будильник) не является ходом диалога, но
        // звучит громче всего. Раньше «стоп» в этот момент не делал ничего.
        if self.stop_foreground_announcement() {
            tracing::info!("глобальная пауза: объявление");
            if self.mode == Mode::Thinking {
                self.abort_turn();
            }
            self.feedback(ChimeSound::Stopped, UiNotice::Stopped);
            self.enter_idle();
            return;
        }
        let youtube_playing = self.youtube_playing();
        let music_playing = self
            .music
            .as_ref()
            .map(|m| m.is_playing().unwrap_or(false))
            .unwrap_or(false);
        // Остаточная озвучка после завершённого хода: гасим её, даже если
        // автомат уже вернулся в Idle.
        if self.mode == Mode::Idle && self.playback.is_playing() {
            tracing::info!("глобальная пауза: остаточная озвучка");
            self.playback.stop();
            self.feedback(ChimeSound::Stopped, UiNotice::Stopped);
            return;
        }
        match stop_target(self.mode, youtube_playing || music_playing) {
            StopTarget::Assistant => {
                tracing::info!("глобальная пауза: ассистент");
                self.abort_turn();
                self.playback.stop();
                self.feedback(ChimeSound::Stopped, UiNotice::Stopped);
                self.enter_idle();
            }
            StopTarget::Media => {
                tracing::info!("глобальная пауза: музыка/видео");
                let mut failed = false;
                if music_playing {
                    if let Some(music) = self.music.as_ref() {
                        if let Err(e) = music.pause() {
                            tracing::warn!("глобальная пауза: музыка: {e}");
                            failed = true;
                        }
                    }
                }
                #[cfg(feature = "youtube")]
                if youtube_playing {
                    if let Some(yt) = &self.youtube {
                        if let Err(e) = yt.pause_playback() {
                            tracing::warn!("глобальная пауза: видео: {e:#}");
                            failed = true;
                        }
                    }
                }
                if !failed {
                    self.last_playback_video = youtube_playing;
                    self.playback_displayed = false;
                    let _ = self.ui.send(UiEvent::PlaybackStopped);
                    self.feedback(ChimeSound::Stopped, UiNotice::Stopped);
                } else {
                    self.feedback(ChimeSound::Error, UiNotice::Error);
                }
            }
            StopTarget::None => self.dismiss_ringing_alarm(),
        }
    }

    fn toggle_media_pause(&mut self) {
        if self.media_playing() {
            self.global_stop();
            return;
        }
        #[cfg(feature = "youtube")]
        if let Some(yt) = &self.youtube {
            if self.last_playback_video && yt.is_paused() {
                if let Err(e) = yt.resume_playback() {
                    tracing::warn!("кнопка паузы: YouTube: {e:#}");
                }
                self.update_media_display();
                return;
            }
        }
        if let Some(music) = self.music.clone() {
            tokio::spawn(async move {
                if let Err(e) = music.resume_checked().await {
                    tracing::warn!("кнопка паузы: музыка: {e:#}");
                }
            });
        }
    }

    fn on_button(&mut self, ev: ButtonEvent) {
        match ev {
            // Короткое нажатие центральной кнопки: выключить звонящее оповещение /
            // прервать ассистента / поставить или снять медиа с паузы.
            ButtonEvent::ActionShort => {
                let ringing = self.mode == Mode::Idle
                    && self
                        .ringing_alarm
                        .as_ref()
                        .is_some_and(AlarmFired::is_active);
                if ringing {
                    self.dismiss_ringing_alarm();
                }
                if self.stop_foreground_announcement() || ringing {
                    self.feedback(ChimeSound::Stopped, UiNotice::Stopped);
                    self.enter_idle();
                    return;
                }
                match self.mode {
                    Mode::Idle => self.toggle_media_pause(),
                    Mode::Listening => {
                        self.playback.stop();
                        self.feedback(ChimeSound::Stopped, UiNotice::Stopped);
                        self.enter_idle();
                    }
                    Mode::Thinking => {
                        self.abort_turn();
                        self.playback.stop();
                        self.feedback(ChimeSound::Stopped, UiNotice::Stopped);
                        self.enter_idle();
                    }
                }
            }
            // Удержание центральной кнопки: вызов ассистента.
            ButtonEvent::ActionLong => {
                self.stop_foreground_announcement();
                if self.mode == Mode::Thinking {
                    self.abort_turn();
                    self.playback.stop();
                }
                self.activate(false);
            }
            // Свайп влево по трём кнопкам: предыдущий трек.
            ButtonEvent::SwipeLeft => {
                tracing::info!("жест: свайп влево (предыдущий трек)");
                if !self.youtube_playing() {
                    self.music_call(|m| m.previous());
                }
            }
            // Свайп вправо по трём кнопкам: следующий трек.
            ButtonEvent::SwipeRight => {
                tracing::info!("жест: свайп вправо (следующий трек)");
                if !self.youtube_playing() {
                    self.music_call(|m| m.next());
                }
            }
            ButtonEvent::VolumeUp | ButtonEvent::VolumeDown => {
                let delta = if matches!(ev, ButtonEvent::VolumeUp) {
                    self.volume_step
                } else {
                    -self.volume_step
                };
                self.change_volume(delta);
            }
            ButtonEvent::Mute(m) => {
                if self.muted == m {
                    return;
                }
                self.muted = m;
                self.detect_ctrl.set_muted(m);
                let _ = self.ui.send(UiEvent::Muted(m));
                if self
                    .announcement
                    .as_ref()
                    .is_some_and(|a| a.alert.is_some())
                {
                    return;
                }
                self.stop_announcement();
                self.abort_turn();
                self.playback.stop();
                if m {
                    tracing::info!("микрофоны выключены аппаратно");
                } else {
                    tracing::info!("микрофоны включены");
                }
                self.enter_idle();
            }
        }
    }
}

fn heartbeat_path(pid_file: &Path) -> PathBuf {
    pid_file.with_extension("heartbeat")
}

/// Обновляет heartbeat. Пишет в /run (tmpfs), поэтому флеш не изнашивается.
/// Ошибку не считаем фатальной: супервизор просто не увидит свежий файл.
fn write_heartbeat(path: &Path) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Err(e) = std::fs::write(path, now.to_string()) {
        tracing::debug!("heartbeat {}: {e}", path.display());
    }
}

fn write_pid(path: &PathBuf) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok();
    }
    if let Ok(old) = std::fs::read_to_string(path) {
        if let Ok(pid) = old.trim().parse::<u32>() {
            if PathBuf::from(format!("/proc/{pid}")).exists() {
                bail!("уже запущен процесс {pid} ({})", path.display());
            }
        }
    }
    std::fs::write(path, std::process::id().to_string())
        .with_context(|| format!("запись {}", path.display()))?;
    Ok(())
}

/// Проверка конфигурации без запуска аудио и сети.
pub fn check(loaded: &LoadedConfig) -> Result<()> {
    let mut effective = loaded.config.clone();
    load_settings(&mut effective)?;
    crate::routines::Routines::open(effective.daemon.state_dir.join("routines.json"))?;
    let cfg = &effective;
    cfg.validate().map_err(|e| anyhow::anyhow!("{e}"))?;
    let profile: &'static HardwareProfile = petrovich_core::profile::resolve(&cfg.hardware.model)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("модель: {} ({})", profile.model_name, profile.codename);
    if cfg.wakeword.enabled {
        check_file(&cfg.wakeword.model, "модель активации")?;
        if cfg.wakeword.model.extension().and_then(|e| e.to_str()) == Some("tflite") {
            check_file(&cfg.wakeword.assets, "feature-backbone")?;
            petrovich_wakeword::TfliteHead::load(&cfg.wakeword.model)
                .map_err(|e| anyhow::anyhow!("модель активации: {e:#}"))?;
            let assets = std::fs::read(&cfg.wakeword.assets)
                .map_err(|e| anyhow::anyhow!("{}: {e}", cfg.wakeword.assets.display()))?;
            let tensors = petrovich_wakeword::tensors::read(&assets)
                .map_err(|e| anyhow::anyhow!("backbone: {e:#}"))?;
            if !tensors.contains_key("mel.filters") {
                bail!("в backbone нет mel.filters");
            }
            println!(
                "активация: openWakeWord «{}» ({})",
                cfg.wakeword
                    .model
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("wakeword"),
                cfg.wakeword.model.display()
            );
        } else if petrovich_wakeword::micro::is_micro_manifest(&cfg.wakeword.model) {
            let manifest = std::fs::read_to_string(&cfg.wakeword.model)
                .map_err(|e| anyhow::anyhow!("{}: {e}", cfg.wakeword.model.display()))?;
            let v: serde_json::Value = serde_json::from_str(&manifest)
                .map_err(|e| anyhow::anyhow!("манифест microWakeWord: {e}"))?;
            let tflite = v
                .get("model")
                .and_then(|m| m.as_str())
                .ok_or_else(|| anyhow::anyhow!("в манифесте нет model"))?;
            let path = cfg
                .wakeword
                .model
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .join(tflite);
            check_file(&path, "TFLite-модель")?;
            println!(
                "активация: microWakeWord «{}» ({})",
                v.get("wake_word").and_then(|w| w.as_str()).unwrap_or("?"),
                cfg.wakeword.model.display()
            );
        } else {
            check_file(&cfg.wakeword.assets, "feature-backbone")?;
            petrovich_wakeword::WakeModel::load(&cfg.wakeword.model)
                .map_err(|e| anyhow::anyhow!("модель активации: {e:#}"))?;
            let assets = std::fs::read(&cfg.wakeword.assets)
                .map_err(|e| anyhow::anyhow!("{}: {e}", cfg.wakeword.assets.display()))?;
            let tensors = petrovich_wakeword::tensors::read(&assets)
                .map_err(|e| anyhow::anyhow!("backbone: {e:#}"))?;
            if !tensors.contains_key("mel.filters") {
                bail!("в backbone нет mel.filters");
            }
            println!("активация: {}", cfg.wakeword.model.display());
        }
    }
    if cfg.memory.enabled {
        let path = cfg.memory_path();
        let memory = Memory::load(
            &path,
            cfg.memory.max_entries,
            cfg.memory.max_chars,
            cfg.memory.prompt_chars,
        );
        println!("память: {} фактов ({})", memory.len(), path.display());
    } else {
        println!("память: выключена");
    }
    println!(
        "провайдеры: STT {:?}, LLM {}, TTS {:?}",
        cfg.stt.provider, cfg.llm.model, cfg.tts.provider
    );
    for env in [
        &cfg.stt.api_key_env,
        &cfg.llm.api_key_env,
        &cfg.tts.api_key_env,
    ] {
        if loaded.secrets.get(env).is_none() {
            println!("секрет {env}: не задан (может быть не нужен локальному сервису)");
        } else {
            println!("секрет {env}: задан");
        }
    }
    if cfg.audio.vqe != petrovich_core::config::VqeMode::Off {
        match petrovich_audio::vqe::available() {
            Ok(()) => println!("VQE прошивки: доступен"),
            Err(e) => println!("VQE прошивки: недоступен ({e}); будет собственный DSP"),
        }
    }
    if cfg.commands.enabled {
        check_file(&cfg.commands.model, "модель быстрых команд")?;
        CommandSpotter::open(&cfg.commands.model)
            .map_err(|e| anyhow::anyhow!("быстрые команды: {e:#}"))?;
        println!("быстрые команды: {}", cfg.commands.model.display());
    }
    println!("инструменты: {:?}", cfg.tools.enabled);
    if cfg.tools.weather_latitude.is_some() && cfg.tools.weather_longitude.is_some() {
        println!("погода: включена");
    }
    println!("конфигурация корректна: {}", loaded.path.display());
    Ok(())
}

fn check_file(path: &std::path::Path, what: &str) -> Result<()> {
    if !path.exists() {
        bail!("{what} не найден: {}", path.display());
    }
    Ok(())
}

/// Новый тайм-аут ожидания речи после кадра VAD.
///
/// Во время речи срок продлевается на максимальную длительность фразы, но
/// никогда не снимается полностью: короткий шум не должен оставлять режим
/// `Listening` навсегда. `hard` — общий предел сессии.
fn listen_deadline(
    now: tokio::time::Instant,
    in_speech: bool,
    was_in_speech: bool,
    hard: Option<tokio::time::Instant>,
    max_utterance_ms: u64,
    follow_up_ms: u64,
) -> Option<tokio::time::Instant> {
    let ms = if in_speech {
        max_utterance_ms
    } else if was_in_speech {
        follow_up_ms.max(1_000)
    } else {
        return None;
    };
    let deadline = now + Duration::from_millis(ms);
    Some(match hard {
        Some(cap) => deadline.min(cap),
        None => deadline,
    })
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    fn test_app() -> App {
        let turn = crate::turn::integration_tests::ctx("http://127.0.0.1:1".into());
        let playback = turn.playback.clone();
        let volume = Arc::new(crate::turn::integration_tests::FakeVolume);
        let chime = Arc::new(LocalChime::new(playback.clone(), volume.clone()));
        let (ui, _) = mpsc::unbounded_channel();
        let (alarms_tx, _) = mpsc::channel(1);
        let alarms = AlarmManager::new(ui.clone(), alarms_tx);
        let (task_tx, _) = mpsc::channel(1);
        let (speech_tx, _) = mpsc::unbounded_channel();
        let started = Instant::now();
        App {
            settings: Settings::default(),
            initial_threshold: 0.4,
            reply: None,
            timings: VecDeque::new(),
            last_night: None,
            cpu: CpuMeter::default(),
            config_path: PathBuf::new(),
            dialog: DialogConfig::default(),
            vad_follow_up_bonus_db: 2.5,
            mode: Mode::Idle,
            muted: false,
            follow_deadline: None,
            hard_deadline: None,
            follow_up: false,
            retry_available: false,
            music_ducked: false,
            playback_displayed: false,
            last_playback_video: false,
            command_ignore_until: tokio::time::Instant::now(),
            max_utterance_ms: 12_000,
            generation: 1,
            task: None,
            ui,
            playback,
            #[cfg(feature = "youtube")]
            youtube: None,
            alarms,
            pre_roll: VecDeque::new(),
            pre_roll_samples: 0,
            volume_requests: mpsc::channel(1).0,
            music: None,
            chime,
            detect_ctrl: DetectorControl::new(started, true),
            vad: petrovich_audio::vad::Vad::new(
                16_000, 250, 800, 450, 1_500, 700, 12_000, 6.0, 200, -55.0,
            ),
            echo_cancelled: false,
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
        }
    }

    #[tokio::test]
    async fn ask_returns_to_event_loop_and_is_interruptible() {
        let mut app = test_app();
        let (reply, mut rx) = tokio::sync::oneshot::channel();
        app.on_control(ControlRequest {
            command: ControlCommand::Ask {
                text: "Вопрос".into(),
                speak: false,
            },
            reply,
        })
        .await;
        assert!(app.task.is_some());
        assert!(rx.try_recv().is_err());
        let (reply, status) = tokio::sync::oneshot::channel();
        app.on_control(ControlRequest {
            command: ControlCommand::Status,
            reply,
        })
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
        });
        assert_eq!(app.mode, Mode::Listening);
        assert!(app.announcement.is_none());
        assert!(app.retry_available);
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
    async fn follow_up_chime_respects_state_setting() {
        let mut app = test_app();
        let before = tokio::time::Instant::now();
        app.listen_after_answer();
        assert_eq!(app.mode, Mode::Listening);
        assert!(app.command_ignore_until > before);

        let mut silent = test_app();
        silent.dialog.state_chimes = false;
        let before = silent.command_ignore_until;
        silent.listen_after_answer();
        assert_eq!(silent.mode, Mode::Listening);
        assert_eq!(silent.command_ignore_until, before);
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
        let d = listen_deadline(now, false, true, None, 12_000, 5_000)
            .expect("после короткого шума дедлайн должен остаться");
        assert_eq!(d.duration_since(now), Duration::from_millis(5_000));
    }

    #[test]
    fn speech_extension_is_clamped_to_hard_cap() {
        let now = tokio::time::Instant::now();
        let hard = now + Duration::from_millis(6_000);
        let d = listen_deadline(now, true, true, Some(hard), 12_000, 5_000)
            .expect("во время речи дедлайн должен быть");
        assert_eq!(d, hard);
    }

    #[test]
    fn no_speech_keeps_existing_deadline() {
        let now = tokio::time::Instant::now();
        assert!(listen_deadline(now, false, false, None, 12_000, 5_000).is_none());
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
}

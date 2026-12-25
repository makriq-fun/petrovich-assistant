//! Настройки, горячая перезагрузка конфигурации, метрики процесса,
//! фоновый воркер громкости и PID/heartbeat файлы.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use petrovich_core::config::{Config, VadMode};
use petrovich_core::events::UiEvent;
use petrovich_core::ports::VolumeControl;
use petrovich_providers::llm::OpenAiLlm;
use petrovich_providers::{stt_from_config, tts_from_config};
use petrovich_tools::plugins::PluginRuntime;
use tokio::sync::mpsc;

use super::App;

pub(super) struct VolumeUpdate {
    pub(super) percent: i32,
    pub(super) changed: bool,
    pub(super) up: bool,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
pub(super) struct Settings {
    pub(super) llm: String,
    pub(super) stt: String,
    pub(super) tts: String,
    pub(super) voice: String,
    pub(super) threshold: f32,
    #[serde(default)]
    pub(super) hostname: Option<String>,
    #[serde(default)]
    pub(super) bluetooth_name: Option<String>,
    #[serde(default)]
    pub(super) spotify_name: Option<String>,
}

impl Settings {
    pub(super) fn apply(&self, cfg: &mut Config) -> Result<()> {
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
        if let Some(ref hostname) = self.hostname {
            let trimmed = hostname.trim();
            petrovich_core::config::validate_hostname(trimmed)
                .map_err(|e| anyhow::anyhow!("hostname: {e}"))?;
            cfg.device.hostname = trimmed.to_owned();
        }
        if let Some(ref bt_name) = self.bluetooth_name {
            let trimmed = bt_name.trim();
            petrovich_core::config::validate_bluetooth_name(trimmed)
                .map_err(|e| anyhow::anyhow!("bluetooth_name: {e}"))?;
            cfg.device.bluetooth_name = trimmed.to_owned();
        }
        if let Some(ref spotify_name) = self.spotify_name {
            let trimmed = spotify_name.trim();
            petrovich_core::config::validate_spotify_device_name(trimmed)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            cfg.tools.spotify.device_name = trimmed.to_owned();
        }
        cfg.validate()?;
        Ok(())
    }

    pub(super) fn from_config(cfg: &Config, threshold: f32) -> Self {
        Self {
            llm: cfg.llm.model.clone(),
            stt: cfg.stt.model.clone(),
            tts: cfg.tts.model.clone(),
            voice: cfg.tts.voice.clone(),
            threshold,
            hostname: Some(cfg.device.hostname.clone()),
            bluetooth_name: Some(cfg.device.bluetooth_name.clone()),
            spotify_name: Some(cfg.tools.spotify.device_name.clone()),
        }
    }
}

pub(super) fn load_settings(cfg: &mut Config) -> Result<()> {
    match std::fs::read(cfg.daemon.state_dir.join("settings.json")) {
        Ok(data) => serde_json::from_slice::<Settings>(&data)?.apply(cfg),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Процент одного ядра за последний интервал между тиками.
#[derive(Default)]
pub(super) struct CpuMeter {
    previous: Option<(Instant, f64)>,
    pub(super) percent: Option<f64>,
}

impl CpuMeter {
    pub(super) fn sample(&mut self) {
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

pub(super) fn volume_worker(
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

pub(super) fn heartbeat_path(pid_file: &Path) -> PathBuf {
    pid_file.with_extension("heartbeat")
}

/// Обновляет heartbeat. Пишет в /run (tmpfs), поэтому флеш не изнашивается.
/// Ошибку не считаем фатальной: супервизор просто не увидит свежий файл.
pub(super) fn write_heartbeat(path: &Path) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Err(e) = std::fs::write(path, now.to_string()) {
        tracing::debug!("heartbeat {}: {e}", path.display());
    }
}

pub(super) fn write_pid(path: &PathBuf) -> Result<()> {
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

impl App {
    pub(super) fn tick(&mut self) {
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

    pub(super) fn reload_config(&mut self) -> Result<String> {
        self.configure(None, false)
    }

    pub(super) fn configure(&mut self, settings: Option<Settings>, reset: bool) -> Result<String> {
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
            .map(|v| v.clamp(0.05, 0.999))
            .unwrap_or(self.initial_threshold);
        self.wake_base_threshold = threshold;
        self.wake_guard.update_config(&cfg.wakeword);
        self.settings = Settings::from_config(&cfg, threshold);
        crate::device_name::spawn_apply_device_names(
            cfg.device.hostname.clone(),
            cfg.device.bluetooth_name.clone(),
        );
        #[cfg(feature = "spotify")]
        if let Some(tx) = &self.spotify_name_tx {
            if *tx.borrow() != cfg.tools.spotify.device_name {
                let _ = tx.send(cfg.tools.spotify.device_name.clone());
            }
        }
        self.turn.night = cfg.night.clone();
        self.apply_wake_threshold();
        self.turn.addressee_check = cfg.dialog.addressee_check;
        self.turn.guard_after_web = cfg.tools.guard_after_web;
        let plugin_runtime = PluginRuntime::from_config(
            cfg.plugins_state_dir(),
            loaded.secrets.clone(),
            cfg.network.proxy.clone(),
            &cfg.plugins,
        );
        if let Err(e) = self
            .turn
            .tools
            .reload_plugins_with_runtime(&cfg.plugins, plugin_runtime)
        {
            tracing::warn!("перезагрузка плагинов: {e:#}");
        }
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
        self.pre_roll_samples =
            (cfg.audio.sample_rate as u64 * cfg.vad.activation_pre_roll_ms / 1000) as usize;
        self.vad_pre_roll_samples =
            (cfg.audio.sample_rate as u64 * cfg.vad.pre_roll_ms / 1000) as usize;
        self.volume_step = cfg.hardware.volume_step;
        self.vad.set_neural_threshold(cfg.vad.rnnoise_threshold);
        self.enhancer = (cfg.audio.speech_denoise || cfg.vad.mode == VadMode::Rnnoise)
            .then(|| petrovich_audio::rnnoise::SpeechEnhancer::new(cfg.audio.speech_denoise_mix));
        self.use_rnnoise_vad = cfg.vad.mode == VadMode::Rnnoise && self.enhancer.is_some();
        self.vad.update_params(
            cfg.vad.min_speech_ms,
            cfg.vad.silence_ms,
            cfg.vad.short_silence_ms,
            cfg.vad.short_utterance_ms,
            cfg.vad.resume_pause_ms,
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
}

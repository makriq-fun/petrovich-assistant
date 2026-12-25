//! Команды управления из локального сокета (`petrovichctl`) и веб-панели.

use crate::ipc::{ControlCommand, ControlRequest, ControlResponse};

use super::dialog::RequestInput;
use super::*;

impl App {
    pub(super) async fn on_control(&mut self, req: ControlRequest) {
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
                hostname,
                bluetooth_name,
                spotify_name,
            } => match self.configure(
                Some(Settings {
                    llm,
                    stt,
                    tts,
                    voice,
                    threshold,
                    hostname,
                    bluetooth_name,
                    spotify_name,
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
            ControlCommand::PluginsReload => {
                match Config::load(&self.config_path)
                    .map_err(anyhow::Error::from)
                    .and_then(|loaded| {
                        let cfg = loaded.config;
                        let runtime = petrovich_tools::plugins::PluginRuntime::from_config(
                            cfg.plugins_state_dir(),
                            loaded.secrets,
                            cfg.network.proxy,
                            &cfg.plugins,
                        );
                        self.turn
                            .tools
                            .reload_plugins_with_runtime(&cfg.plugins, runtime)
                    }) {
                    Ok(msg) => ControlResponse::ok_msg(msg),
                    Err(e) => ControlResponse::err(format!("{e:#}")),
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
}

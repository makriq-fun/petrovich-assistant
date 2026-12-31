//! Команды управления из локального сокета (`petrovichctl`) и веб-панели.

use std::io::{Read, Seek, SeekFrom};

use petrovich_agents::BackgroundTaskStatus;
use petrovich_control::CallerIdentity;
use petrovich_core::config::AgentType;
use petrovich_core::events::UiEvent;
use petrovich_tools::ControlAction;

use crate::ipc::{ControlCommand, ControlRequest, ControlResponse};

use super::dialog::RequestInput;
use super::state::IdleReason;
use super::*;

pub(super) fn read_tail_lines(
    path: &Path,
    take: usize,
    max_bytes: u64,
) -> std::io::Result<Vec<String>> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    // Если начали читать не с начала файла, первая строка может быть обрезана.
    if start > 0 {
        let _ = lines.next();
    }
    let all: Vec<String> = lines.map(str::to_owned).collect();
    let keep = all.len().saturating_sub(take);
    Ok(all.into_iter().skip(keep).collect())
}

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
                let active_agent = self.agents.active_agent();
                let agents_count = self.agents.len();
                let bg_running = self
                    .agents
                    .list_tasks()
                    .iter()
                    .filter(|t| t.status == BackgroundTaskStatus::Running)
                    .count();
                ControlResponse::ok_data(serde_json::json!({
                    "version": petrovich_core::VERSION,
                    "git_sha": petrovich_core::GIT_SHA,
                    "build": petrovich_core::BUILD_VERSION,
                    "mode": format!("{:?}", self.mode),
                    "active_agent": self.agents.active_id(),
                    "active_agent_name": active_agent.as_ref().map(|a| a.display_name()).unwrap_or("Петрович"),
                    "active_agent_color": active_agent.as_ref().and_then(|a| a.config().color.clone()),
                    "agents_count": agents_count,
                    "background_tasks_running": bg_running,
                    "mcp_server": self.mcp_server_addr,
                    "mcp_clients": self.mcp_clients.statuses().len(),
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
                if self.live.is_some()
                    || self
                        .announcement
                        .as_ref()
                        .is_some_and(|a| a.alert.is_some())
                {
                    ControlResponse::err("Станция занята")
                } else if text.is_empty() {
                    ControlResponse::err("пустой текст для озвучки")
                } else {
                    self.announce(text, None, AfterAnnouncement::Idle);
                    ControlResponse::ok_msg("поставлено в озвучку")
                }
            }
            ControlCommand::Ask { text, speak, agent } => {
                if text.trim().is_empty() {
                    ControlResponse::err("пустой вопрос")
                } else if self.mode != Mode::Idle || self.announcement.is_some() {
                    ControlResponse::err("Станция занята")
                } else {
                    self.reply = Some(req.reply);
                    self.start_request(RequestInput::Text {
                        text: text.trim().to_owned(),
                        speak,
                        agent,
                    });
                    return;
                }
            }
            ControlCommand::AgentsList => {
                let list = self.agents.list_statuses().await;
                ControlResponse::ok_data(serde_json::json!({
                    "active": self.agents.active_id(),
                    "agents": list,
                }))
            }
            ControlCommand::AgentSwitch { agent } => match self.agents.switch_active(&agent) {
                Ok(switched) => {
                    if self.live.is_some() {
                        self.enter_idle(IdleReason::Silent);
                    }
                    let _ = self
                        .ui
                        .send(UiEvent::AgentColor(self.agents.active_color_rgb()));
                    ControlResponse::ok_data(serde_json::json!({
                        "active": switched.id(),
                        "name": switched.display_name(),
                        "color": switched.config().color,
                        "message": format!("Активный агент: {}", switched.display_name()),
                    }))
                }
                Err(e) => ControlResponse::err(format!("{e:#}")),
            },
            ControlCommand::AgentStatus { agent } => match self.agents.resolve(&agent) {
                Some(found) => {
                    let mut st = found.status().await;
                    st.active = st.id == self.agents.active_id();
                    ControlResponse::ok_data(serde_json::json!(st))
                }
                None => ControlResponse::err(format!("агент '{agent}' не найден")),
            },
            ControlCommand::AgentTaskStart { agent, task } => {
                if task.trim().is_empty() {
                    ControlResponse::err("пустой текст поручения")
                } else {
                    match self.agents.start_background_task(
                        &agent,
                        task.trim().to_owned(),
                        self.executor.clone(),
                    ) {
                        Ok(info) => ControlResponse::ok_data(serde_json::json!(info)),
                        Err(e) => ControlResponse::err(format!("{e:#}")),
                    }
                }
            }
            ControlCommand::AgentTasks => {
                ControlResponse::ok_data(serde_json::json!(self.agents.list_tasks()))
            }
            ControlCommand::AgentHistory { agent } => {
                let target = match agent.as_deref() {
                    Some(q) => self
                        .agents
                        .resolve(q)
                        .ok_or_else(|| format!("агент '{q}' не найден")),
                    None => self
                        .agents
                        .active_agent()
                        .ok_or_else(|| "активный агент не настроен".to_owned()),
                };
                match target {
                    Err(msg) => ControlResponse::err(msg),
                    Ok(found) if found.kind() == AgentType::Builtin => {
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
                            .map(|m| serde_json::json!({"role": m.role, "text": m.content}))
                            .collect();
                        ControlResponse::ok_data(serde_json::json!(messages))
                    }
                    Ok(found) => match self.agents.agent_history(Some(found.id())).await {
                        Ok(msgs) => ControlResponse::ok_data(serde_json::json!(msgs)),
                        Err(e) => ControlResponse::err(format!("{e:#}")),
                    },
                }
            }
            ControlCommand::AgentClearHistory { agent } => {
                let target = match agent.as_deref() {
                    Some(q) => self
                        .agents
                        .resolve(q)
                        .ok_or_else(|| format!("агент '{q}' не найден")),
                    None => self
                        .agents
                        .active_agent()
                        .ok_or_else(|| "активный агент не настроен".to_owned()),
                };
                match target {
                    Err(msg) => ControlResponse::err(msg),
                    Ok(found) if found.kind() == AgentType::Builtin => {
                        if self.task.is_some() {
                            ControlResponse::err("дождитесь конца ответа")
                        } else {
                            self.history.reset();
                            self.last_answer.clear();
                            self.turn.recent.clear();
                            let _ = self.agents.clear_agent_history(Some(found.id())).await;
                            ControlResponse::ok_msg("История очищена")
                        }
                    }
                    Ok(found) => match self.agents.clear_agent_history(Some(found.id())).await {
                        Ok(msg) => ControlResponse::ok_msg(msg),
                        Err(e) => ControlResponse::err(format!("{e:#}")),
                    },
                }
            }
            ControlCommand::AgentPair { agent } => match self.agents.resolve(&agent) {
                Some(found) => match found.pair_info().await {
                    Ok(info) => ControlResponse::ok_data(info),
                    Err(e) => ControlResponse::err(format!("{e:#}")),
                },
                None => ControlResponse::err(format!("агент '{agent}' не найден")),
            },
            ControlCommand::AgentNotify { agent, text } => {
                if text.trim().is_empty() {
                    ControlResponse::err("пустой текст уведомления")
                } else {
                    let (agent_id, agent_name, color) = agent
                        .as_deref()
                        .and_then(|q| self.agents.resolve(q))
                        .map(|a| {
                            (
                                a.id().to_owned(),
                                a.display_name().to_owned(),
                                a.config().color.clone(),
                            )
                        })
                        .unwrap_or_else(|| {
                            let name = agent.unwrap_or_else(|| "Агент".into());
                            (name.to_lowercase(), name, None)
                        });
                    let _ = self.agents.notifications_sender().send(
                        petrovich_agents::AgentNotification {
                            agent_id,
                            agent_name,
                            text: text.trim().to_owned(),
                            task_id: None,
                            color,
                        },
                    );
                    ControlResponse::ok_msg("уведомление поставлено в очередь")
                }
            }
            ControlCommand::McpStatus => ControlResponse::ok_data(serde_json::json!({
                "server": {
                    "enabled": self.mcp_server_addr.is_some(),
                    "endpoint": self.mcp_server_addr,
                },
                "clients": self.mcp_clients.statuses(),
            })),
            ControlCommand::McpReload => {
                let loaded = Config::load(&self.config_path).map_err(anyhow::Error::from);
                match loaded {
                    Ok(loaded) => {
                        let statuses = self
                            .mcp_clients
                            .sync_from_config(
                                &loaded.config.mcp.clients,
                                &loaded.config.network.proxy,
                                &loaded.secrets,
                            )
                            .await;
                        ControlResponse::ok_data(serde_json::json!({
                            "clients": statuses,
                        }))
                    }
                    Err(e) => ControlResponse::err(format!("{e:#}")),
                }
            }
            ControlCommand::ToolsList { caller } => {
                let who = match caller.as_deref() {
                    Some("builtin") => CallerIdentity::Builtin,
                    Some("ipc") => CallerIdentity::LocalIpc,
                    Some("web_ui") => CallerIdentity::WebUi,
                    Some(rest) if rest.starts_with("agent:") => {
                        CallerIdentity::Agent(rest["agent:".len()..].to_owned())
                    }
                    Some(rest) if rest.starts_with("mcp:") => {
                        CallerIdentity::McpClient(rest["mcp:".len()..].to_owned())
                    }
                    Some(other) => CallerIdentity::Agent(other.to_owned()),
                    None => req.source.clone(),
                };
                let defs = self.executor.definitions_for(&who);
                let tools: Vec<_> = defs
                    .into_iter()
                    .map(|d| {
                        serde_json::json!({
                            "name": d.function.name,
                            "description": d.function.description,
                            "external_mcp": self.executor.is_external_tool(&d.function.name),
                        })
                    })
                    .collect();
                ControlResponse::ok_data(serde_json::json!({
                    "policy": self.executor.describe_permissions(&who),
                    "tools": tools,
                }))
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
                    let _ = self.agents.clear_agent_history(Some("petrovich")).await;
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
            ControlCommand::Execute {
                tool,
                args,
                confirmed,
            } => {
                let executor = self.executor.scoped_tools(self.turn.tools.clone());
                let caller = req.source.clone();
                if matches!(tool.as_str(), "reset_dialog" | "stop") {
                    match executor
                        .execute(&caller, &tool, &args.to_string(), confirmed)
                        .await
                    {
                        Ok(r) => {
                            if let Some(ctrl) = r.control {
                                match ctrl {
                                    ControlAction::ResetDialog => {
                                        self.history.reset();
                                        self.last_answer.clear();
                                        self.turn.recent.clear();
                                        let active_id = self.agents.active_id();
                                        let _ =
                                            self.agents.clear_agent_history(Some(&active_id)).await;
                                        if !self.agents.active_is_builtin() {
                                            let _ = self
                                                .agents
                                                .clear_agent_history(Some("petrovich"))
                                                .await;
                                        }
                                    }
                                    ControlAction::StopSpeaking => {
                                        self.abort_turn();
                                        self.playback.stop();
                                        self.dismiss_ringing_alarm();
                                        self.enter_idle(IdleReason::Stopped);
                                    }
                                    ControlAction::EndDialog => {
                                        self.playback.stop();
                                        self.enter_idle(IdleReason::Silent);
                                    }
                                    ControlAction::RepeatLast => {}
                                }
                            }
                            ControlResponse::ok_msg(r.content)
                        }
                        Err(e) => ControlResponse::err(format!("{e:#}")),
                    }
                } else {
                    tokio::spawn(async move {
                        let resp = match executor
                            .execute(&caller, &tool, &args.to_string(), confirmed)
                            .await
                        {
                            Ok(r) => ControlResponse::ok_msg(r.content),
                            Err(e) => ControlResponse::err(format!("{e:#}")),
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
                Ok(msg) => {
                    if let Ok(loaded) = Config::load(&self.config_path) {
                        let _ = self
                            .mcp_clients
                            .sync_from_config(
                                &loaded.config.mcp.clients,
                                &loaded.config.network.proxy,
                                &loaded.secrets,
                            )
                            .await;
                    }
                    ControlResponse::ok_msg(msg)
                }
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
                let take = lines.clamp(1, 500);
                match read_tail_lines(&log_path, take, 64 * 1024) {
                    Ok(tail) => ControlResponse::ok_data(serde_json::json!({
                        "path": log_path.display().to_string(),
                        "lines": tail,
                    })),
                    Err(e) => ControlResponse::err(format!("{}: {e}", log_path.display())),
                }
            }
        };
        let _ = req.reply.send(resp);
    }
}

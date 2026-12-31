//! Адаптер Nous Research Hermes Agent (`type = "hermes"`).
//!
//! Подключается к локальному (в LAN) или облачному Hermes Agent через
//! OpenAI-совместимый API (`/v1/chat/completions`) с поддержкой:
//! - многораундового вызова инструментов Станции через [`AuthorizedToolExecutor`];
//! - собственной истории сессии агента (`X-Hermes-Session-Id`);
//! - опциональной Bearer-авторизации и ротации ключей;
//! - фоновых поручений и инициативных уведомлений.

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use petrovich_control::UntrustedGuard;
use petrovich_core::config::{AgentConfig, AgentType};
use petrovich_core::keys::is_key_rotation_status;
use petrovich_core::{ApiKeys, Secrets};
use petrovich_tools::ControlAction;
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::types::{
    build_http_client, execute_guarded_tool, parse_tool_args, Agent, AgentCapabilities,
    AgentConnectionState, AgentMessage, AgentResponse, AgentRuntimeStatus, AgentTurnContext,
};

pub const DEFAULT_HERMES_BASE: &str = "http://127.0.0.1:8000/v1";
const MAX_TOOL_ROUNDS: usize = 8;

pub struct HermesAgent {
    id: String,
    cfg: AgentConfig,
    base_url: String,
    keys: ApiKeys,
    http: reqwest::Client,
    session_id: RwLock<String>,
    history: RwLock<Vec<AgentMessage>>,
}

impl HermesAgent {
    pub fn new(
        id: impl Into<String>,
        cfg: AgentConfig,
        default_proxy: &str,
        secrets: &Secrets,
    ) -> Result<Self> {
        let base_url = if cfg.base_url.trim().is_empty() {
            DEFAULT_HERMES_BASE.to_owned()
        } else {
            cfg.base_url.trim().trim_end_matches('/').to_owned()
        };
        let primary = if !cfg.api_key_env.trim().is_empty() {
            cfg.api_key_env.trim()
        } else {
            cfg.session_token_env.trim()
        };
        let keys = ApiKeys::from_secrets(secrets, primary, &cfg.api_key_envs);
        let http = build_http_client(&cfg.proxy, default_proxy, cfg.timeout_ms)?;
        Ok(Self {
            id: id.into(),
            cfg,
            base_url,
            keys,
            http,
            session_id: RwLock::new(uuid::Uuid::new_v4().to_string()),
            history: RwLock::new(Vec::new()),
        })
    }

    fn endpoint(&self) -> String {
        if self.base_url.ends_with("/chat/completions") {
            self.base_url.clone()
        } else if self.base_url.ends_with("/v1") {
            format!("{}/chat/completions", self.base_url)
        } else {
            format!("{}/v1/chat/completions", self.base_url)
        }
    }

    fn model_name(&self) -> &str {
        if !self.cfg.model.trim().is_empty() {
            self.cfg.model.trim()
        } else if !self.cfg.remote_agent_id.trim().is_empty() {
            self.cfg.remote_agent_id.trim()
        } else {
            "hermes"
        }
    }
}

#[async_trait]
impl Agent for HermesAgent {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        if self.cfg.name.is_empty() {
            "Hermes"
        } else {
            &self.cfg.name
        }
    }

    fn kind(&self) -> AgentType {
        AgentType::Hermes
    }

    fn config(&self) -> &AgentConfig {
        &self.cfg
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            text_dialog: true,
            native_voice: false,
            full_duplex: false,
            own_memory: true,
            background_tasks: true,
            proactive_notifications: true,
            native_tools: true,
        }
    }

    async fn status(&self) -> AgentRuntimeStatus {
        AgentRuntimeStatus {
            id: self.id.clone(),
            name: self.display_name().to_owned(),
            kind: AgentType::Hermes,
            active: false,
            enabled: self.cfg.enabled,
            color: self.cfg.color.clone(),
            voice: self.cfg.voice.clone(),
            state: AgentConnectionState::Ready,
            capabilities: self.capabilities(),
            detail: Some(format!("{} (model={})", self.base_url, self.model_name())),
        }
    }

    async fn send_text(&self, ctx: &AgentTurnContext, text: &str) -> Result<AgentResponse> {
        let mut messages: Vec<Value> = Vec::new();
        if let Some(sys) = &self.cfg.system_prompt {
            if !sys.trim().is_empty() {
                messages.push(json!({"role": "system", "content": sys}));
            }
        }
        {
            let h = self.history.read().await;
            for msg in h.iter() {
                messages.push(json!({"role": msg.role, "content": msg.text}));
            }
        }
        messages.push(json!({"role": "user", "content": text}));

        let tools: Vec<Value> = ctx
            .executor
            .definitions_for(&ctx.caller)
            .into_iter()
            .filter_map(|d| serde_json::to_value(d).ok())
            .collect();

        let endpoint = self.endpoint();
        let session_id = self.session_id.read().await.clone();
        let mut final_text = String::new();
        let mut control: Option<ControlAction> = None;
        let mut guard = UntrustedGuard::new();

        for _ in 0..MAX_TOOL_ROUNDS {
            if ctx.is_cancelled() {
                bail!("запрос к Hermes отменён");
            }
            let mut body = json!({
                "model": self.model_name(),
                "messages": messages,
                "stream": false,
            });
            if !tools.is_empty() {
                body["tools"] = Value::Array(tools.clone());
            }

            let mut keys = self.keys.attempt_iter();
            let (status, raw) = loop {
                let mut req = self
                    .http
                    .post(&endpoint)
                    .header("X-Hermes-Session-Id", &session_id)
                    .json(&body);
                if let Some(key) = keys.next_key() {
                    req = req.bearer_auth(key);
                }
                let resp = req
                    .send()
                    .await
                    .with_context(|| format!("запрос к Hermes ({endpoint})"))?;
                let status = resp.status();
                let raw = resp.text().await.unwrap_or_default();
                if !status.is_success()
                    && is_key_rotation_status(status.as_u16())
                    && keys.has_untried()
                {
                    tracing::warn!(
                        "Hermes '{}': HTTP {}, пробую следующий ключ",
                        self.display_name(),
                        status.as_u16()
                    );
                    continue;
                }
                break (status, raw);
            };
            if !status.is_success() {
                bail!("Hermes HTTP {}: {}", status.as_u16(), raw.trim());
            }
            let parsed: Value = serde_json::from_str(&raw).context("разбор ответа Hermes")?;
            let message = parsed
                .pointer("/choices/0/message")
                .cloned()
                .unwrap_or(Value::Null);
            let tool_calls = message
                .get("tool_calls")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            if !tool_calls.is_empty() {
                messages.push(message);
                for call in tool_calls {
                    let call_id = call.get("id").and_then(Value::as_str).unwrap_or("call_0");
                    let name = call
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let args = parse_tool_args(call.pointer("/function/arguments"));
                    let (output, ctrl, _) =
                        execute_guarded_tool(ctx, &mut guard, name, &args).await;
                    if control.is_none() {
                        control = ctrl;
                    }
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "name": name,
                        "content": output,
                    }));
                }
                continue;
            }

            final_text = message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            break;
        }

        if !final_text.is_empty() {
            let mut h = self.history.write().await;
            h.push(AgentMessage::now("user", text));
            h.push(AgentMessage::now("assistant", &final_text));
            let limit = self.cfg.history_turns.max(1) * 2;
            if h.len() > limit {
                let drain = h.len() - limit;
                h.drain(..drain);
            }
        }

        Ok(AgentResponse {
            text: final_text,
            control,
            keep_listening: true,
            ..AgentResponse::default()
        })
    }

    async fn history(&self) -> Vec<AgentMessage> {
        self.history.read().await.clone()
    }

    async fn clear_history(&self) -> Result<()> {
        self.history.write().await.clear();
        *self.session_id.write().await = uuid::Uuid::new_v4().to_string();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use petrovich_control::{AuthorizedToolExecutor, CallerIdentity, PermissionEngine};
    use petrovich_core::config::{ControlConfig, PermissionTier, ToolsConfig};
    use petrovich_core::ports::{VolumeControl, VolumeStatus};
    use petrovich_tools::{AlarmManager, TimerManager, ToolContext, Web};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    use super::*;

    struct DummyVol;
    impl VolumeControl for DummyVol {
        fn get(&self) -> petrovich_core::Result<VolumeStatus> {
            Ok(VolumeStatus {
                percent: 50,
                muted: false,
            })
        }
        fn set_percent(&self, percent: i32) -> petrovich_core::Result<VolumeStatus> {
            Ok(VolumeStatus {
                percent,
                muted: false,
            })
        }
        fn step(&self, delta: i32) -> petrovich_core::Result<VolumeStatus> {
            self.set_percent(50 + delta)
        }
    }

    #[tokio::test]
    async fn hermes_handles_chat_and_station_tool_call() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for turn in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf).await;
                let body = if turn == 0 {
                    r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"volume","arguments":"{\"action\":\"set\",\"value\":25}"}}]}}]}"#
                } else {
                    r#"{"choices":[{"message":{"role":"assistant","content":"Установил громкость на 25%."}}]}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let (a_tx, _a_rx) = mpsc::channel(4);
        let (al_tx, _al_rx) = mpsc::channel(4);
        let tools = ToolContext::new(
            Arc::new(DummyVol),
            None,
            TimerManager::new(ui_tx.clone(), a_tx),
            AlarmManager::new(ui_tx.clone(), al_tx),
            Web::new(5_000, 65_536, false).unwrap(),
            ui_tx,
            ToolsConfig::default(),
            5,
        );
        let perms = PermissionEngine::new(
            ControlConfig::default(),
            BTreeMap::from([(
                "hermes".into(),
                petrovich_core::config::PermissionRuleConfig {
                    tier: PermissionTier::StationControl,
                    ..Default::default()
                },
            )]),
            PermissionTier::User,
        );
        let executor = AuthorizedToolExecutor::new(tools, perms);

        let cfg = AgentConfig {
            kind: AgentType::Hermes,
            name: "Hermes".into(),
            base_url: format!("http://{addr}/v1"),
            ..AgentConfig::default()
        };
        let agent = HermesAgent::new("hermes", cfg, "", &Secrets::default()).unwrap();
        let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
        let ctx = AgentTurnContext {
            executor,
            caller: CallerIdentity::Agent("hermes".into()),
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            notifications: notify_tx,
            speak: true,
            audio_tx: None,
        };
        let resp = agent.send_text(&ctx, "Сделай громкость 25").await.unwrap();
        assert_eq!(resp.text, "Установил громкость на 25%.");
    }
}

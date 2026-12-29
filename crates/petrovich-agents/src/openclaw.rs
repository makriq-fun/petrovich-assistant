//! Адаптер OpenClaw Gateway (`type = "openclaw"`).
//!
//! Поддерживает оба протокола OpenClaw Gateway:
//! 1. **HTTP OpenAI-совместимый API** (`POST /v1/chat/completions`, `GET /v1/models`,
//!    `POST /tools/invoke`) с моделью `openclaw/<remote_agent_id>` и Bearer-токеном шлюза;
//! 2. **Нативный WebSocket Gateway** (`ws://` / `wss://` — `transport = "websocket"` или
//!    при заданном `ws_url`), обменивающийся JSON-кадрами сессии/сообщений.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use petrovich_core::config::{AgentConfig, AgentTransport, AgentType};
use petrovich_core::Secrets;
use serde_json::{json, Value};
use tokio::sync::RwLock;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::types::{
    build_http_client, Agent, AgentCapabilities, AgentConnectionState, AgentMessage, AgentResponse,
    AgentRuntimeStatus, AgentTurnContext,
};

pub const DEFAULT_OPENCLAW_BASE: &str = "http://127.0.0.1:18789";
const MAX_TOOL_ROUNDS: usize = 8;

pub struct OpenClawAgent {
    id: String,
    cfg: AgentConfig,
    base_url: String,
    token: Option<String>,
    http: reqwest::Client,
    session_key: String,
    history: RwLock<Vec<AgentMessage>>,
}

impl OpenClawAgent {
    pub fn new(
        id: impl Into<String>,
        cfg: AgentConfig,
        default_proxy: &str,
        secrets: &Secrets,
    ) -> Result<Self> {
        let base_url = if cfg.base_url.trim().is_empty() {
            DEFAULT_OPENCLAW_BASE.to_owned()
        } else {
            cfg.base_url.trim().trim_end_matches('/').to_owned()
        };
        let token = [cfg.session_token_env.trim(), cfg.api_key_env.trim()]
            .into_iter()
            .filter(|e| !e.is_empty())
            .find_map(|env_name| {
                secrets
                    .get(env_name)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
        let http = build_http_client(&cfg.proxy, default_proxy, cfg.timeout_ms)?;
        let id = id.into();
        let session_key = format!("petrovich:{id}");
        Ok(Self {
            id,
            cfg,
            base_url,
            token,
            http,
            session_key,
            history: RwLock::new(Vec::new()),
        })
    }

    fn target_model(&self) -> String {
        if !self.cfg.model.trim().is_empty() {
            self.cfg.model.trim().to_owned()
        } else if !self.cfg.remote_agent_id.trim().is_empty() {
            format!("openclaw/{}", self.cfg.remote_agent_id.trim())
        } else {
            "openclaw/default".into()
        }
    }

    fn chat_url(&self) -> String {
        if self.base_url.ends_with("/chat/completions") {
            self.base_url.clone()
        } else if self.base_url.ends_with("/v1") {
            format!("{}/chat/completions", self.base_url)
        } else {
            format!("{}/v1/chat/completions", self.base_url)
        }
    }

    async fn send_over_ws(&self, ctx: &AgentTurnContext, text: &str) -> Result<String> {
        let ws_url = self.cfg.ws_url.trim();
        let mut req = ws_url
            .into_client_request()
            .with_context(|| format!("OpenClaw WS URL: {ws_url}"))?;
        if let Some(tok) = &self.token {
            req.headers_mut()
                .insert("Authorization", format!("Bearer {tok}").parse()?);
        }
        let connect_timeout = Duration::from_millis(self.cfg.timeout_ms.min(15_000));
        let (mut ws, _) =
            tokio::time::timeout(connect_timeout, tokio_tungstenite::connect_async(req))
                .await
                .context("тайм-аут подключения к OpenClaw Gateway WS")?
                .context("подключение к OpenClaw Gateway WS")?;

        let req_id = uuid::Uuid::new_v4().to_string();
        let payload = json!({
            "type": "req",
            "id": req_id,
            "method": "chat.send",
            "params": {
                "sessionKey": self.session_key,
                "agentId": if self.cfg.remote_agent_id.is_empty() { "default" } else { self.cfg.remote_agent_id.as_str() },
                "message": text,
            }
        });
        ws.send(Message::Text(payload.to_string().into())).await?;

        let mut answer = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(self.cfg.timeout_ms);
        while tokio::time::Instant::now() < deadline {
            if ctx.is_cancelled() {
                let _ = ws.close(None).await;
                bail!("запрос к OpenClaw отменён");
            }
            let next_msg = tokio::time::timeout(
                deadline.saturating_duration_since(tokio::time::Instant::now()),
                ws.next(),
            )
            .await;
            let Some(msg_res) = next_msg.ok().flatten() else {
                break;
            };
            let msg = msg_res.context("чтение OpenClaw WS")?;
            let Message::Text(raw) = msg else {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            // Поддерживаем как потоковые дельты (`event: chat.delta`), так и финальный ответ (`res` / `chat.final`).
            if let Some(delta) = v
                .pointer("/payload/delta")
                .or_else(|| v.get("delta"))
                .and_then(Value::as_str)
            {
                answer.push_str(delta);
            }
            if let Some(final_text) = v
                .pointer("/payload/text")
                .or_else(|| v.pointer("/payload/reply"))
                .or_else(|| v.pointer("/result/text"))
                .and_then(Value::as_str)
            {
                if answer.is_empty() {
                    answer = final_text.to_owned();
                }
                break;
            }
            if v.get("type").and_then(Value::as_str) == Some("res")
                && v.get("ok").and_then(Value::as_bool) == Some(false)
            {
                let err = v
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("ошибка OpenClaw Gateway");
                let _ = ws.close(None).await;
                bail!("OpenClaw WS: {err}");
            }
            if v.get("event").and_then(Value::as_str) == Some("chat.done") {
                break;
            }
        }
        let _ = ws.close(None).await;
        Ok(answer.trim().to_owned())
    }

    async fn send_over_http(&self, ctx: &AgentTurnContext, text: &str) -> Result<String> {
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

        let url = self.chat_url();
        let mut final_text = String::new();

        for _ in 0..MAX_TOOL_ROUNDS {
            if ctx.is_cancelled() {
                bail!("запрос к OpenClaw отменён");
            }
            let mut body = json!({
                "model": self.target_model(),
                "messages": messages,
                "user": self.session_key,
                "stream": false,
            });
            if !tools.is_empty() {
                body["tools"] = Value::Array(tools.clone());
            }

            let mut req = self
                .http
                .post(&url)
                .header("X-OpenClaw-Session", &self.session_key)
                .json(&body);
            if let Some(tok) = &self.token {
                req = req.bearer_auth(tok);
            }

            let resp = req
                .send()
                .await
                .with_context(|| format!("запрос к OpenClaw ({url})"))?;
            let status = resp.status();
            let raw = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                bail!("OpenClaw HTTP {}: {}", status.as_u16(), raw.trim());
            }
            let parsed: Value = serde_json::from_str(&raw).context("разбор ответа OpenClaw")?;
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
                    let args = call
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("{}");
                    let output = match ctx.executor.execute(&ctx.caller, name, args, false).await {
                        Ok(res) => res.content,
                        Err(e) => format!("Ошибка инструмента {name}: {e:#}"),
                    };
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
        Ok(final_text)
    }
}

#[async_trait]
impl Agent for OpenClawAgent {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        if self.cfg.name.is_empty() {
            "OpenClaw"
        } else {
            &self.cfg.name
        }
    }

    fn kind(&self) -> AgentType {
        AgentType::Openclaw
    }

    fn config(&self) -> &AgentConfig {
        &self.cfg
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            text_dialog: true,
            native_voice: false,
            own_memory: true,
            background_tasks: true,
            proactive_notifications: true,
            native_tools: true,
        }
    }

    async fn status(&self) -> AgentRuntimeStatus {
        let transport = if self.cfg.transport == AgentTransport::Websocket
            || (!self.cfg.ws_url.trim().is_empty() && self.cfg.base_url.trim().is_empty())
        {
            format!("ws ({})", self.cfg.ws_url)
        } else {
            format!("http ({})", self.base_url)
        };
        AgentRuntimeStatus {
            id: self.id.clone(),
            name: self.display_name().to_owned(),
            kind: AgentType::Openclaw,
            active: false,
            enabled: self.cfg.enabled,
            color: self.cfg.color.clone(),
            voice: self.cfg.voice.clone(),
            state: AgentConnectionState::Ready,
            capabilities: self.capabilities(),
            detail: Some(format!("{transport}, target={}", self.target_model())),
        }
    }

    async fn send_text(&self, ctx: &AgentTurnContext, text: &str) -> Result<AgentResponse> {
        let use_ws = !self.cfg.ws_url.trim().is_empty()
            && (self.cfg.transport == AgentTransport::Websocket
                || self.cfg.base_url.trim().is_empty());
        let reply = if use_ws {
            self.send_over_ws(ctx, text).await?
        } else {
            self.send_over_http(ctx, text).await?
        };
        let mut h = self.history.write().await;
        h.push(AgentMessage::now("user", text));
        h.push(AgentMessage::now("assistant", &reply));
        let limit = self.cfg.history_turns.max(1) * 2;
        if h.len() > limit {
            let drain = h.len() - limit;
            h.drain(..drain);
        }
        Ok(AgentResponse {
            text: reply,
            keep_listening: true,
            ..AgentResponse::default()
        })
    }

    async fn history(&self) -> Vec<AgentMessage> {
        self.history.read().await.clone()
    }

    async fn clear_history(&self) -> Result<()> {
        self.history.write().await.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use petrovich_control::{AuthorizedToolExecutor, CallerIdentity, PermissionEngine};
    use petrovich_core::config::{ControlConfig, PermissionTier, ToolsConfig};
    use petrovich_core::ports::{Chime, ChimeSound, VolumeControl, VolumeStatus};
    use petrovich_tools::{AlarmManager, TimerManager, ToolContext, Web};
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
    struct DummyChime;
    impl Chime for DummyChime {
        fn play(&self, _name: ChimeSound) -> petrovich_core::Result<()> {
            Ok(())
        }
    }

    fn make_executor() -> AuthorizedToolExecutor {
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let (a_tx, _a_rx) = mpsc::channel(4);
        let (al_tx, _al_rx) = mpsc::channel(4);
        let tools = ToolContext::new(
            Arc::new(DummyVol),
            None,
            TimerManager::new(ui_tx.clone(), a_tx),
            AlarmManager::new(ui_tx.clone(), al_tx),
            Web::new(5_000, 65_536, false).unwrap(),
            Arc::new(DummyChime),
            ui_tx,
            ToolsConfig::default(),
            5,
        );
        let perms = PermissionEngine::new(
            ControlConfig::default(),
            BTreeMap::new(),
            PermissionTier::StationControl,
        );
        AuthorizedToolExecutor::new(tools, perms)
    }

    #[tokio::test]
    async fn openclaw_websocket_gateway_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(&txt).unwrap();
                assert_eq!(v["method"], "chat.send");
                ws.send(Message::Text(
                    json!({"type": "event", "event": "chat.delta", "payload": {"delta": "Привет от "}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(
                    json!({"type": "event", "event": "chat.delta", "payload": {"delta": "OpenClaw!"}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(
                    json!({"type": "event", "event": "chat.done"})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            }
        });

        let cfg = AgentConfig {
            kind: AgentType::Openclaw,
            transport: AgentTransport::Websocket,
            ws_url: format!("ws://{addr}/ws"),
            remote_agent_id: "home".into(),
            ..AgentConfig::default()
        };
        let agent = OpenClawAgent::new("openclaw", cfg, "", &Secrets::default()).unwrap();
        let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
        let ctx = AgentTurnContext {
            executor: make_executor(),
            caller: CallerIdentity::Agent("openclaw".into()),
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            notifications: notify_tx,
            speak: false,
        };
        let resp = agent.send_text(&ctx, "Привет").await.unwrap();
        assert_eq!(resp.text, "Привет от OpenClaw!");
    }
}

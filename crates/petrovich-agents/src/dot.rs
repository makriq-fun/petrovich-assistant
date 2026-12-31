//! Прямой нативный клиент персонального OpenAI Dot (`type = "chatgpt_dot"`).
//!
//! Реализует взаимодействие напрямую через внутренний протокол ChatGPT
//! (без MCP Events для голоса и без постоянно работающего ПК):
//! - сигнализация голосовых звонков Dot:
//!   `POST https://chatgpt.com/backend-api/tbo/{owner}~{dot}/voice/calls`,
//!   подтверждение `Location` → `POST {call}/attach` и завершение `POST {call}/stop`
//!   (протокол, проверенный в `YaJarvis` / `RakhimovY/agent-bridge`);
//! - нативный обмен сообщениями с комнатой Dot и отслеживание фоновых заданий;
//! - локальный fallback бытовых команд Станции (громкость, музыка, таймеры, свет).

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use petrovich_core::config::{AgentConfig, AgentType};
use petrovich_core::Secrets;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::types::{
    build_http_client, try_local_command_fallback, Agent, AgentCapabilities, AgentConnectionState,
    AgentMessage, AgentResponse, AgentRuntimeStatus, AgentTurnContext,
};

pub const DEFAULT_CHATGPT_BASE: &str = "https://chatgpt.com";

/// Проверка сегмента идентификатора Dot / владельца / звонка.
pub fn is_valid_segment(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Строит корневой URL голосовых звонков Dot и возвращает `(owner, root_url)`.
///
/// Поддерживает как формат `dot_id = "<owner>~<dot>"`, так и отдельную пару
/// `account_id` + `dot_id`.
pub fn dot_voice_root(base_url: &str, account_id: &str, dot_id: &str) -> Result<(String, String)> {
    let base = base_url.trim().trim_end_matches('/');
    let (owner, dot) = dot_id
        .trim()
        .split_once('~')
        .unwrap_or((account_id.trim(), dot_id.trim()));
    if !is_valid_segment(owner) || !is_valid_segment(dot) {
        bail!("некорректный идентификатор Dot или account_id (ожидается <owner>~<dot>)");
    }
    Ok((
        owner.to_owned(),
        format!("{base}/backend-api/tbo/{owner}~{dot}/voice/calls"),
    ))
}

/// Строит корневой URL сообщений персонального Dot.
pub fn dot_messages_root(base_url: &str, account_id: &str, dot_id: &str) -> Result<String> {
    let base = base_url.trim().trim_end_matches('/');
    let (owner, dot) = dot_id
        .trim()
        .split_once('~')
        .unwrap_or((account_id.trim(), dot_id.trim()));
    if !is_valid_segment(owner) || !is_valid_segment(dot) {
        bail!("некорректный идентификатор Dot или account_id");
    }
    Ok(format!("{base}/backend-api/tbo/{owner}~{dot}"))
}

/// Разбирает заголовок `Location` ответа на создание звонка Dot и строит
/// безопасный URL конкретного звонка (для последующих `/attach` и `/stop`).
pub fn resolve_call_location(base_url: &str, root: &str, location_header: &str) -> Option<String> {
    let base = base_url.trim().trim_end_matches('/');
    let path = location_header
        .strip_prefix(base)
        .unwrap_or(location_header);
    let root_path = root.strip_prefix(base)?;
    let id = path
        .strip_prefix("/v1/realtime/calls/")
        .or_else(|| path.strip_prefix(root_path)?.strip_prefix('/'))?;
    is_valid_segment(id).then(|| format!("{root}/{id}"))
}

/// Дескриптор активного нативного голосового звонка Dot (`/attach` + `/stop`).
#[derive(Clone, Debug)]
pub struct DotVoiceCall {
    pub call_url: String,
    pub answer_sdp: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct DotSessionState {
    conversation_id: Option<String>,
    last_message_id: Option<String>,
    active_call_url: Option<String>,
    last_error: Option<String>,
}

pub struct DotAgent {
    id: String,
    cfg: AgentConfig,
    base_url: String,
    token: Option<String>,
    http: reqwest::Client,
    session: RwLock<DotSessionState>,
    history: RwLock<Vec<AgentMessage>>,
}

impl DotAgent {
    pub fn new(
        id: impl Into<String>,
        cfg: AgentConfig,
        default_proxy: &str,
        secrets: &Secrets,
    ) -> Result<Self> {
        let base_url = if cfg.base_url.trim().is_empty() {
            DEFAULT_CHATGPT_BASE.to_owned()
        } else {
            cfg.base_url.trim().trim_end_matches('/').to_owned()
        };
        let token = resolve_secret(&cfg, secrets);
        let http = build_http_client(&cfg.proxy, default_proxy, cfg.timeout_ms)?;
        Ok(Self {
            id: id.into(),
            cfg,
            base_url,
            token,
            http,
            session: RwLock::new(DotSessionState::default()),
            history: RwLock::new(Vec::new()),
        })
    }

    fn bearer_token(&self) -> Result<&str> {
        self.token
            .as_deref()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "для агента '{}' не задан токен ChatGPT (проверьте session_token_env / api_key_env в secrets.env)",
                    self.display_name()
                )
            })
    }

    fn auth_headers(&self, token: &str, owner: Option<&str>) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Ok(v) = format!("Bearer {token}").parse() {
            headers.insert(reqwest::header::AUTHORIZATION, v);
        }
        if let Some(acct) = owner.filter(|s| !s.is_empty()) {
            if let Ok(v) = acct.parse() {
                headers.insert("ChatGPT-Account-Id", v);
            }
        }
        headers
    }

    /// Инициирует нативный голосовой звонок Dot (SDP offer → answer SDP + Location → `/attach`).
    pub async fn start_voice_call(&self, offer_sdp: &str) -> Result<DotVoiceCall> {
        let token = self.bearer_token()?;
        let (owner, root) = dot_voice_root(&self.base_url, &self.cfg.account_id, &self.cfg.dot_id)?;
        let headers = self.auth_headers(token, Some(&owner));

        let resp = self
            .http
            .post(&root)
            .headers(headers.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/sdp")
            .body(offer_sdp.to_owned())
            .send()
            .await
            .context("создание голосового звонка Dot")?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "Dot отклонил голосовой звонок (HTTP {status}): {}",
                body.trim()
            );
        }

        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| resolve_call_location(&self.base_url, &root, v))
            .ok_or_else(|| anyhow!("Dot не вернул корректный Location звонка"))?;
        let answer_sdp = resp.text().await.context("чтение SDP answer от Dot")?;

        // Подтверждаем подключение Dot к медиа-каналу (`/attach`).
        let attach_resp = self
            .http
            .post(format!("{location}/attach"))
            .headers(headers)
            .timeout(Duration::from_secs(12))
            .body("")
            .send()
            .await
            .context("подключение Dot (/attach)")?;
        if !attach_resp.status().is_success() {
            bail!(
                "Dot не подтвердил /attach (HTTP {})",
                attach_resp.status().as_u16()
            );
        }

        self.session.write().await.active_call_url = Some(location.clone());
        Ok(DotVoiceCall {
            call_url: location,
            answer_sdp,
        })
    }

    /// Корректно завершает активный голосовой звонок Dot (`POST {call}/stop`).
    pub async fn stop_voice_call(&self) -> Result<()> {
        let Some(call_url) = self.session.write().await.active_call_url.take() else {
            return Ok(());
        };
        let token = self.bearer_token()?;
        let (owner, _) = dot_voice_root(&self.base_url, &self.cfg.account_id, &self.cfg.dot_id)?;
        let headers = self.auth_headers(token, Some(&owner));
        let _ = self
            .http
            .post(format!("{call_url}/stop"))
            .headers(headers)
            .timeout(Duration::from_secs(4))
            .body("")
            .send()
            .await;
        Ok(())
    }

    /// Отправляет нативное сообщение личному Dot и дожидается ответа.
    async fn send_native_message(
        &self,
        text: &str,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<String> {
        let token = self.bearer_token()?;
        let root = dot_messages_root(&self.base_url, &self.cfg.account_id, &self.cfg.dot_id)?;
        let owner = self
            .cfg
            .dot_id
            .split_once('~')
            .map(|(o, _)| o)
            .unwrap_or(self.cfg.account_id.as_str());
        let headers = self.auth_headers(token, Some(owner));
        let conv_id = self.session.read().await.conversation_id.clone();

        let request_id = uuid::Uuid::new_v4().to_string();
        let mut payload = json!({
            "client_message_id": request_id,
            "content": {
                "content_type": "text",
                "parts": [text],
            },
            "text": text,
        });
        if let Some(cid) = &conv_id {
            payload["conversation_id"] = json!(cid);
        }

        let url = format!("{root}/messages");
        let resp = self
            .http
            .post(&url)
            .headers(headers.clone())
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("запрос к Dot ({url})"))?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            self.session.write().await.last_error = Some(format!("HTTP {}", status.as_u16()));
            bail!("Dot вернул HTTP {}: {}", status.as_u16(), body.trim());
        }

        let parsed: Value = serde_json::from_str(&body)
            .with_context(|| format!("некорректный JSON от Dot: {}", body.trim()))?;
        if let Some(cid) = parsed.get("conversation_id").and_then(Value::as_str) {
            self.session.write().await.conversation_id = Some(cid.to_owned());
        }
        if let Some(mid) = parsed.get("message_id").and_then(Value::as_str) {
            self.session.write().await.last_message_id = Some(mid.to_owned());
        }
        self.session.write().await.last_error = None;

        if let Some(reply) = extract_dot_text(&parsed) {
            return Ok(reply);
        }

        // Если Dot запустил асинхронный ответ и вернул message_id/run_id, делаем короткий опрос.
        if let Some(poll_id) = parsed
            .get("reply_id")
            .or_else(|| parsed.get("task_id"))
            .and_then(Value::as_str)
        {
            return self
                .poll_dot_reply(&root, poll_id, headers, cancelled)
                .await;
        }

        Ok("Поручение передано Dot.".into())
    }

    async fn poll_dot_reply(
        &self,
        root: &str,
        poll_id: &str,
        headers: reqwest::header::HeaderMap,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<String> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(self.cfg.timeout_ms);
        let url = format!("{root}/messages/{poll_id}");
        while tokio::time::Instant::now() < deadline {
            if cancelled.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
                bail!("ожидание ответа от Dot отменено");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            if cancelled.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
                bail!("ожидание ответа от Dot отменено");
            }
            let resp = self.http.get(&url).headers(headers.clone()).send().await?;
            if !resp.status().is_success() {
                continue;
            }
            let val: Value = resp.json().await.unwrap_or(Value::Null);
            let done = val
                .get("status")
                .and_then(Value::as_str)
                .is_none_or(|s| matches!(s, "completed" | "done" | "finished"));
            if done {
                if let Some(reply) = extract_dot_text(&val) {
                    return Ok(reply);
                }
            }
        }
        bail!("тайм-аут ожидания ответа от Dot")
    }

    async fn record_turn(&self, user: &str, assistant: &str) {
        let mut h = self.history.write().await;
        h.push(AgentMessage::now("user", user));
        h.push(AgentMessage::now("assistant", assistant));
        let limit = self.cfg.history_turns.max(1) * 2;
        if h.len() > limit {
            let drain = h.len() - limit;
            h.drain(..drain);
        }
    }
}

fn resolve_secret(cfg: &AgentConfig, secrets: &Secrets) -> Option<String> {
    for env_name in [cfg.session_token_env.trim(), cfg.api_key_env.trim()] {
        if env_name.is_empty() {
            continue;
        }
        if let Some(v) = secrets
            .get(env_name)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(v.to_owned());
        }
    }
    None
}

fn extract_dot_text(v: &Value) -> Option<String> {
    for key in ["reply", "text", "output_text", "message"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return Some(s.trim().to_owned());
            }
        }
    }
    if let Some(parts) = v
        .pointer("/content/parts")
        .or_else(|| v.pointer("/message/content/parts"))
        .and_then(Value::as_array)
    {
        let joined: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
        if !joined.is_empty() {
            return Some(joined.join("\n"));
        }
    }
    None
}

#[async_trait]
impl Agent for DotAgent {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        if self.cfg.name.is_empty() {
            "Дот"
        } else {
            &self.cfg.name
        }
    }

    fn kind(&self) -> AgentType {
        AgentType::ChatgptDot
    }

    fn config(&self) -> &AgentConfig {
        &self.cfg
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            text_dialog: true,
            // Голосовые звонки через /voice/calls доступны при SDP/WebRTC-сессии,
            // а обычный разговор гарантированно работает через STT/TTS без потерь.
            native_voice: false,
            full_duplex: false,
            own_memory: true,
            background_tasks: true,
            proactive_notifications: true,
            native_tools: false,
        }
    }

    async fn status(&self) -> AgentRuntimeStatus {
        let configured = self.token.is_some()
            && dot_voice_root(&self.base_url, &self.cfg.account_id, &self.cfg.dot_id).is_ok();
        let session = self.session.read().await;
        let state = if !configured {
            AgentConnectionState::Unconfigured
        } else if session.last_error.is_some() {
            AgentConnectionState::Error
        } else if session.active_call_url.is_some() {
            AgentConnectionState::Connected
        } else {
            AgentConnectionState::Ready
        };
        let detail = if !configured {
            Some("укажите dot_id (owner~dot) и токен в session_token_env".into())
        } else if let Some(err) = &session.last_error {
            Some(format!("ошибка Dot: {err}"))
        } else {
            Some(format!("нативный протокол Dot ({})", self.cfg.dot_id))
        };
        AgentRuntimeStatus {
            id: self.id.clone(),
            name: self.display_name().to_owned(),
            kind: AgentType::ChatgptDot,
            active: false,
            enabled: self.cfg.enabled,
            color: self.cfg.color.clone(),
            voice: self.cfg.voice.clone(),
            state,
            capabilities: self.capabilities(),
            detail,
        }
    }

    async fn send_text(&self, ctx: &AgentTurnContext, text: &str) -> Result<AgentResponse> {
        if self.cfg.local_command_fallback {
            if let Some(local) = try_local_command_fallback(ctx, text).await {
                return Ok(local);
            }
        }
        let reply = self.send_native_message(text, Some(&ctx.cancelled)).await?;
        self.record_turn(text, &reply).await;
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
        let _ = self.stop_voice_call().await;
        self.history.write().await.clear();
        let mut s = self.session.write().await;
        s.conversation_id = None;
        s.last_message_id = None;
        s.last_error = None;
        Ok(())
    }

    async fn pair_info(&self) -> Result<Value> {
        let root_ok = dot_voice_root(&self.base_url, &self.cfg.account_id, &self.cfg.dot_id);
        Ok(json!({
            "agent": self.id,
            "kind": "chatgpt_dot",
            "token_configured": self.token.is_some(),
            "dot_endpoint": root_ok.as_ref().ok().map(|(_, u)| u.clone()),
            "error": root_ok.err().map(|e| e.to_string()),
            "instructions": "Укажите dot_id (формат owner~dot или account_id + dot_id) в config.toml и токен ChatGPT в secrets.env.",
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn builds_and_validates_dot_voice_root_and_location() {
        let (owner, root) =
            dot_voice_root("https://chatgpt.com", "acct_1", "user_42~dot_99").unwrap();
        assert_eq!(owner, "user_42");
        assert_eq!(
            root,
            "https://chatgpt.com/backend-api/tbo/user_42~dot_99/voice/calls"
        );
        assert_eq!(
            resolve_call_location(
                "https://chatgpt.com",
                &root,
                "/v1/realtime/calls/call-abc_123"
            ),
            Some(
                "https://chatgpt.com/backend-api/tbo/user_42~dot_99/voice/calls/call-abc_123"
                    .into()
            )
        );
        assert!(
            resolve_call_location("https://chatgpt.com", &root, "/v1/realtime/calls/../evil")
                .is_none()
        );
        assert!(dot_voice_root("https://chatgpt.com", "", "bad/id").is_err());
    }

    #[tokio::test]
    async fn dot_native_voice_call_and_message_lifecycle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let resp = if first_line
                    .starts_with("POST /backend-api/tbo/acct~my_dot/voice/calls ")
                {
                    "HTTP/1.1 201 Created\r\nLocation: /v1/realtime/calls/call_77\r\nContent-Type: application/sdp\r\nContent-Length: 10\r\n\r\nv=0\r\ns=ok\r\n"
                } else if first_line
                    .starts_with("POST /backend-api/tbo/acct~my_dot/voice/calls/call_77/attach ")
                    || first_line
                        .starts_with("POST /backend-api/tbo/acct~my_dot/voice/calls/call_77/stop ")
                {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"
                } else if first_line.starts_with("POST /backend-api/tbo/acct~my_dot/messages ") {
                    let body = r#"{"conversation_id":"conv_1","reply":"Сегодня две встречи: в 11 и в 15."}"#;
                    let raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(raw.as_bytes()).await;
                    let _ = stream.shutdown().await;
                    continue;
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"
                };
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let cfg = AgentConfig {
            kind: AgentType::ChatgptDot,
            name: "Дот".into(),
            base_url: format!("http://{addr}"),
            account_id: "acct".into(),
            dot_id: "my_dot".into(),
            session_token_env: "DOT_TOKEN".into(),
            ..AgentConfig::default()
        };
        let secrets = Secrets::from_map(BTreeMap::from([(
            "DOT_TOKEN".into(),
            "test-session-token".into(),
        )]));
        let dot = DotAgent::new("dot", cfg, "", &secrets).unwrap();

        let call = dot.start_voice_call("v=0\r\ns=offer\r\n").await.unwrap();
        assert!(call.call_url.ends_with("/voice/calls/call_77"));
        assert!(call.answer_sdp.contains("s=ok"));
        dot.stop_voice_call().await.unwrap();

        let reply = dot
            .send_native_message("Какие сегодня встречи?", None)
            .await
            .unwrap();
        assert!(reply.contains("две встречи"), "{reply}");
    }
}

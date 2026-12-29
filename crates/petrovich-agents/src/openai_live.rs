//! Адаптер OpenAI GPT-Live / Realtime API (`type = "openai_live"`).
//!
//! Поддерживает три способа авторизации (`auth`):
//! 1. `api_key` — официальный OpenAI Realtime WebSocket API (`wss://api.openai.com/v1/realtime`),
//!    прямой двусторонний PCM16-аудиопоток (24 кГц) + нативный вызов инструментов Станции;
//! 2. `codex` — подписка ChatGPT через учётные данные Codex (`auth.json` или OAuth-токен
//!    из `secrets.env` + заголовок `ChatGPT-Account-Id`, аналогично `dmmeteo/codex-voice`);
//! 3. `chatgpt_web` — подписка ChatGPT через веб-сессию (`wingman` session payload +
//!    разбор wire-событий `data_message` / `usage_update` / `rate_limit_message`,
//!    аналогично `hu553in/yandex-station-chatgpt-voice`) + локальный обработчик
//!    бытовых команд Станции как надёжный fallback.

use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use petrovich_core::config::{AgentConfig, AgentType, OpenAiLiveAuth};
use petrovich_core::{ApiKeys, Secrets};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::RwLock;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::types::{
    build_http_client, pcm16le_to_samples, resample_mono_i16, samples_to_pcm16le,
    try_local_command_fallback, Agent, AgentAudio, AgentCapabilities, AgentConnectionState,
    AgentMessage, AgentResponse, AgentRuntimeStatus, AgentTurnContext,
};

pub const DEFAULT_REALTIME_WS: &str = "wss://api.openai.com/v1/realtime";
pub const DEFAULT_REALTIME_MODEL: &str = "gpt-realtime";
pub const DEFAULT_CHATGPT_WEB_SIGNALING: &str = "https://chatgpt.com/realtime/wm?dcid=0";
const REALTIME_SAMPLE_RATE: u32 = 24_000;
const MAX_WIRE_MESSAGE_BYTES: usize = 256 * 1024;

/// Учётные данные Codex из `auth.json` или `secrets.env`.
#[derive(Clone, Debug)]
pub struct CodexCredentials {
    pub bearer_token: String,
    pub account_id: Option<String>,
}

#[derive(Deserialize)]
struct CodexAuthFile {
    #[serde(rename = "OPENAI_API_KEY")]
    openai_api_key: Option<String>,
    tokens: Option<CodexTokens>,
}

#[derive(Deserialize)]
struct CodexTokens {
    access_token: Option<String>,
    account_id: Option<String>,
}

/// Читает учётные данные Codex из файла `auth.json`.
pub fn load_codex_auth_file(path: &Path) -> Result<CodexCredentials> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("чтение Codex auth.json: {}", path.display()))?;
    let parsed: CodexAuthFile = serde_json::from_str(&raw).context("разбор Codex auth.json")?;
    if let Some(tokens) = parsed.tokens {
        if let Some(tok) = tokens.access_token.filter(|s| !s.trim().is_empty()) {
            return Ok(CodexCredentials {
                bearer_token: tok.trim().to_owned(),
                account_id: tokens.account_id.filter(|s| !s.trim().is_empty()),
            });
        }
    }
    if let Some(key) = parsed.openai_api_key.filter(|s| !s.trim().is_empty()) {
        return Ok(CodexCredentials {
            bearer_token: key.trim().to_owned(),
            account_id: None,
        });
    }
    bail!(
        "в {} не найден access_token или OPENAI_API_KEY",
        path.display()
    )
}

/// Формирует JSON-сессию ChatGPT Web Wingman (формат `yandex-station-chatgpt-voice`).
pub fn encode_chatgpt_web_session(
    voice: &str,
    backend_model: &str,
    thinking_effort: &str,
) -> Value {
    let id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let tz = std::env::var("TZ").unwrap_or_else(|_| "UTC".into());
    let offset_min = -chrono::Local::now().offset().local_minus_utc() / 60;
    let mut payload = json!({
        "backend_reasoning_effort": "instant",
        "language_code": "auto",
        "requested_default_model": "",
        "voice": if voice.is_empty() { "orbit" } else { voice },
        "voice_session_id": id,
        "voice_status_request_id": id,
        "timezone_offset_min": offset_min,
        "timezone": tz,
        "voice_mode": "wingman",
        "model_slug": "",
        "model_slug_advanced": "",
        "client_tools": [],
        "history_and_training_disabled": false,
        "conversation_mode": { "kind": "primary_assistant" },
        "enable_message_streaming": true,
        "backend_model": if backend_model.is_empty() { "gpt-5-mini" } else { backend_model },
        "deprecate_celsius": false,
    });
    if !thinking_effort.is_empty() && thinking_effort != "disabled" {
        payload["backend_thinking_effort"] = json!(thinking_effort);
    }
    payload
}

/// Разобранное событие канала данных ChatGPT Web Voice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatGptWebWireEvent {
    Transcript { role: String, text: String },
    HangUp { reason: String },
    RateLimited { message: String },
    Other { kind: String },
}

/// Разбирает вложенные JSON-события протокола ChatGPT Web (`data_message` / `payload` / `usage_update`).
pub fn decode_chatgpt_web_event(data: &[u8]) -> Result<ChatGptWebWireEvent> {
    if data.len() > MAX_WIRE_MESSAGE_BYTES {
        bail!("событие ChatGPT Web превышает 256 КиБ");
    }
    let mut val: Value = serde_json::from_slice(data).context("некорректный JSON события")?;
    if val.get("type").and_then(Value::as_str) == Some("data_message") {
        if let Some(inner) = val.get("data").and_then(Value::as_str) {
            val =
                serde_json::from_str(inner).context("некорректный вложенный JSON data_message")?;
        }
    }
    if let Some(nested) = val.get("payload").filter(|p| p.get("type").is_some()) {
        val = nested.clone();
    }
    let kind = val
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    match kind.as_str() {
        "usage_update" => {
            if val
                .pointer("/instructions/hang_up")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return Ok(ChatGptWebWireEvent::HangUp {
                    reason: "hang_up".into(),
                });
            }
            let limited = val
                .pointer("/rate_limit_message/exceeded")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || val
                    .pointer("/rate_limit_message/limit_reached")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            if limited {
                return Ok(ChatGptWebWireEvent::RateLimited {
                    message: "достигнут лимит голосового режима ChatGPT".into(),
                });
            }
            Ok(ChatGptWebWireEvent::Other { kind })
        }
        "response.audio_transcript.done" | "assistant_message" => {
            let text = val
                .get("transcript")
                .or_else(|| val.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            Ok(ChatGptWebWireEvent::Transcript {
                role: "assistant".into(),
                text,
            })
        }
        "conversation.item.input_audio_transcription.completed" | "user_message" => {
            let text = val
                .get("transcript")
                .or_else(|| val.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            Ok(ChatGptWebWireEvent::Transcript {
                role: "user".into(),
                text,
            })
        }
        _ => Ok(ChatGptWebWireEvent::Other { kind }),
    }
}

pub struct OpenAiLiveAgent {
    id: String,
    cfg: AgentConfig,
    keys: ApiKeys,
    session_token: Option<String>,
    http: reqwest::Client,
    history: RwLock<Vec<AgentMessage>>,
}

impl OpenAiLiveAgent {
    pub fn new(
        id: impl Into<String>,
        cfg: AgentConfig,
        default_proxy: &str,
        secrets: &Secrets,
    ) -> Result<Self> {
        let mut key_envs = Vec::new();
        if !cfg.api_key_env.trim().is_empty() {
            key_envs.push(cfg.api_key_env.trim().to_owned());
        }
        for e in &cfg.api_key_envs {
            if !e.trim().is_empty() {
                key_envs.push(e.trim().to_owned());
            }
        }
        let primary = key_envs.first().cloned().unwrap_or_default();
        let rest = if key_envs.len() > 1 {
            key_envs[1..].to_vec()
        } else {
            Vec::new()
        };
        let keys = ApiKeys::from_secrets(secrets, &primary, &rest);
        let session_token = if cfg.session_token_env.trim().is_empty() {
            None
        } else {
            secrets
                .get(cfg.session_token_env.trim())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let http = build_http_client(&cfg.proxy, default_proxy, cfg.timeout_ms)?;
        Ok(Self {
            id: id.into(),
            cfg,
            keys,
            session_token,
            http,
            history: RwLock::new(Vec::new()),
        })
    }

    fn resolve_auth(&self) -> Result<(String, Option<String>)> {
        match self.cfg.auth {
            OpenAiLiveAuth::ApiKey => {
                let key = self
                    .keys
                    .attempt_iter()
                    .next_key()
                    .ok_or_else(|| {
                        anyhow!(
                            "GPT-Live '{}': не задан API-ключ в {}",
                            self.display_name(),
                            self.cfg.api_key_env
                        )
                    })?
                    .to_owned();
                Ok((key, None))
            }
            OpenAiLiveAuth::Codex => {
                if let Some(path) = &self.cfg.codex_auth_path {
                    if path.exists() {
                        let creds = load_codex_auth_file(path)?;
                        let acct = creds.account_id.or_else(|| {
                            (!self.cfg.account_id.is_empty()).then(|| self.cfg.account_id.clone())
                        });
                        return Ok((creds.bearer_token, acct));
                    }
                }
                if let Some(tok) = &self.session_token {
                    let acct =
                        (!self.cfg.account_id.is_empty()).then(|| self.cfg.account_id.clone());
                    return Ok((tok.clone(), acct));
                }
                if let Some(key) = self.keys.attempt_iter().next_key() {
                    let acct =
                        (!self.cfg.account_id.is_empty()).then(|| self.cfg.account_id.clone());
                    return Ok((key.to_owned(), acct));
                }
                bail!(
                    "GPT-Live (codex): задайте codex_auth_path или session_token_env в secrets.env"
                )
            }
            OpenAiLiveAuth::ChatgptWeb => {
                let tok = self
                    .session_token
                    .clone()
                    .or_else(|| self.keys.attempt_iter().next_key().map(str::to_owned))
                    .ok_or_else(|| {
                        anyhow!("GPT-Live (chatgpt_web): не задан токен сессии в session_token_env")
                    })?;
                let acct = (!self.cfg.account_id.is_empty()).then(|| self.cfg.account_id.clone());
                Ok((tok, acct))
            }
        }
    }

    fn realtime_ws_url(&self) -> String {
        if !self.cfg.ws_url.trim().is_empty() {
            return self.cfg.ws_url.trim().to_owned();
        }
        let model = if self.cfg.model.trim().is_empty() {
            DEFAULT_REALTIME_MODEL
        } else {
            self.cfg.model.trim()
        };
        format!("{DEFAULT_REALTIME_WS}?model={model}")
    }

    fn realtime_tools_schema(&self, ctx: &AgentTurnContext) -> Vec<Value> {
        ctx.executor
            .definitions_for(&ctx.caller)
            .into_iter()
            .map(|d| {
                json!({
                    "type": "function",
                    "name": d.function.name,
                    "description": d.function.description,
                    "parameters": d.function.parameters,
                })
            })
            .collect()
    }

    /// Выполняет один голосовой или текстовый ход через OpenAI Realtime WebSocket.
    async fn run_realtime_ws_turn(
        &self,
        ctx: &AgentTurnContext,
        text: Option<&str>,
        audio_16k: Option<&[i16]>,
    ) -> Result<AgentResponse> {
        let (token, account_id) = self.resolve_auth()?;
        let url = self.realtime_ws_url();
        let mut req = url
            .as_str()
            .into_client_request()
            .with_context(|| format!("OpenAI Realtime URL: {url}"))?;
        req.headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse()?);
        req.headers_mut()
            .insert("OpenAI-Beta", "realtime=v1".parse()?);
        if let Some(acct) = account_id {
            req.headers_mut()
                .insert("ChatGPT-Account-Id", acct.parse()?);
        }

        let connect_timeout = Duration::from_millis(self.cfg.timeout_ms.min(20_000));
        let (mut ws, _) =
            tokio::time::timeout(connect_timeout, tokio_tungstenite::connect_async(req))
                .await
                .context("тайм-аут подключения к OpenAI Realtime")?
                .context("подключение к OpenAI Realtime WebSocket")?;

        let want_audio = ctx.speak || audio_16k.is_some();
        let voice = self
            .cfg
            .voice
            .as_deref()
            .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("native"))
            .unwrap_or("alloy");
        let instructions = self.cfg.system_prompt.clone().unwrap_or_else(|| {
            "Ты голосовой помощник на Яндекс Станции. Отвечай кратко, живо и по делу на русском языке."
                .into()
        });
        let tools = self.realtime_tools_schema(ctx);

        // 1. Настройка сессии с инструментами Станции.
        let session_update = json!({
            "type": "session.update",
            "session": {
                "modalities": if want_audio { json!(["audio", "text"]) } else { json!(["text"]) },
                "instructions": instructions,
                "voice": voice,
                "input_audio_format": "pcm16",
                "output_audio_format": "pcm16",
                "tools": tools,
                "tool_choice": "auto",
            }
        });
        ws.send(Message::Text(session_update.to_string().into()))
            .await?;

        // 2. Передача ввода (аудио PCM16 24 кГц либо текст).
        if let Some(pcm_16k) = audio_16k {
            let pcm_24k = resample_mono_i16(pcm_16k, 16_000, REALTIME_SAMPLE_RATE);
            let bytes = samples_to_pcm16le(&pcm_24k);
            // Передаём чанками по ~16 КиБ, чтобы не упираться в лимиты фреймов.
            for chunk in bytes.chunks(16 * 1024) {
                let b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
                let append = json!({
                    "type": "input_audio_buffer.append",
                    "audio": b64,
                });
                ws.send(Message::Text(append.to_string().into())).await?;
            }
            ws.send(Message::Text(
                json!({"type": "input_audio_buffer.commit"})
                    .to_string()
                    .into(),
            ))
            .await?;
        } else if let Some(user_text) = text {
            let item = json!({
                "type": "conversation.item.create",
                "item": {
                    "type": "message",
                    "role": "user",
                    "content": [{
                        "type": "input_text",
                        "text": user_text,
                    }]
                }
            });
            ws.send(Message::Text(item.to_string().into())).await?;
        }

        ws.send(Message::Text(
            json!({"type": "response.create"}).to_string().into(),
        ))
        .await?;

        // 3. Читаем ответы, обрабатываем аудио-дельты и вызовы инструментов.
        let mut out_text = String::new();
        let mut out_audio_bytes: Vec<u8> = Vec::new();
        let mut user_transcript: Option<String> = None;
        let mut tool_rounds = 0u8;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(self.cfg.timeout_ms);

        while tokio::time::Instant::now() < deadline {
            if ctx.is_cancelled() {
                let _ = ws.close(None).await;
                bail!("ход GPT-Live отменён");
            }
            let next_msg = tokio::time::timeout(
                deadline.saturating_duration_since(tokio::time::Instant::now()),
                ws.next(),
            )
            .await;
            let Some(msg_res) = next_msg.ok().flatten() else {
                break;
            };
            let msg = msg_res.context("чтение OpenAI Realtime WS")?;
            let Message::Text(raw) = msg else {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
                continue;
            };
            let ev: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "response.audio.delta" => {
                    if let Some(b64) = ev.get("delta").and_then(Value::as_str) {
                        if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64) {
                            out_audio_bytes.extend_from_slice(&decoded);
                        }
                    }
                }
                "response.audio_transcript.delta" | "response.text.delta" => {
                    if let Some(delta) = ev.get("delta").and_then(Value::as_str) {
                        out_text.push_str(delta);
                    }
                }
                "conversation.item.input_audio_transcription.completed" => {
                    if let Some(tr) = ev.get("transcript").and_then(Value::as_str) {
                        user_transcript = Some(tr.trim().to_owned());
                    }
                }
                "response.function_call_arguments.done" => {
                    if tool_rounds >= 8 {
                        continue;
                    }
                    tool_rounds += 1;
                    let call_id = ev
                        .get("call_id")
                        .and_then(Value::as_str)
                        .unwrap_or("call_0");
                    let name = ev.get("name").and_then(Value::as_str).unwrap_or("");
                    let args = ev.get("arguments").and_then(Value::as_str).unwrap_or("{}");
                    let output = match ctx.executor.execute(&ctx.caller, name, args, false).await {
                        Ok(res) => res.content,
                        Err(e) => format!("Ошибка инструмента {name}: {e:#}"),
                    };
                    let tool_item = json!({
                        "type": "conversation.item.create",
                        "item": {
                            "type": "function_call_output",
                            "call_id": call_id,
                            "output": output,
                        }
                    });
                    ws.send(Message::Text(tool_item.to_string().into())).await?;
                    ws.send(Message::Text(
                        json!({"type": "response.create"}).to_string().into(),
                    ))
                    .await?;
                }
                "response.done" => {
                    // Если в ответе не было незавершённых вызовов функций — завершаем ход.
                    let has_fn_call = ev
                        .pointer("/response/output")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| {
                            arr.iter().any(|item| {
                                item.get("type").and_then(Value::as_str) == Some("function_call")
                            })
                        });
                    if !has_fn_call {
                        break;
                    }
                }
                "error" => {
                    let msg = ev
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("ошибка OpenAI Realtime");
                    let _ = ws.close(None).await;
                    bail!("OpenAI Realtime: {msg}");
                }
                _ => {}
            }
        }

        let _ = ws.close(None).await;

        let audio = if !out_audio_bytes.is_empty() {
            Some(AgentAudio {
                pcm: pcm16le_to_samples(&out_audio_bytes),
                sample_rate: REALTIME_SAMPLE_RATE,
            })
        } else {
            None
        };

        Ok(AgentResponse {
            text: out_text.trim().to_owned(),
            audio,
            user_transcript,
            keep_listening: true,
            ..AgentResponse::default()
        })
    }

    /// Ход через веб-сессию ChatGPT (`auth = "chatgpt_web"`).
    async fn run_chatgpt_web_text(
        &self,
        ctx: &AgentTurnContext,
        text: &str,
    ) -> Result<AgentResponse> {
        if self.cfg.local_command_fallback {
            if let Some(local) = try_local_command_fallback(ctx, text).await {
                return Ok(local);
            }
        }
        if !self.cfg.ws_url.trim().is_empty() {
            return self.run_realtime_ws_turn(ctx, Some(text), None).await;
        }
        let (token, account_id) = self.resolve_auth()?;
        let base = if self.cfg.base_url.trim().is_empty() {
            "https://chatgpt.com"
        } else {
            self.cfg.base_url.trim().trim_end_matches('/')
        };
        let session_meta = encode_chatgpt_web_session(
            self.cfg.voice.as_deref().unwrap_or("orbit"),
            &self.cfg.model,
            &self.cfg.thinking_effort,
        );
        let mut req = self
            .http
            .post(format!("{base}/backend-api/conversation"))
            .bearer_auth(&token)
            .json(&json!({
                "action": "next",
                "messages": [{
                    "id": uuid::Uuid::new_v4().to_string(),
                    "author": {"role": "user"},
                    "content": {"content_type": "text", "parts": [text]},
                }],
                "model": if self.cfg.model.is_empty() { "auto" } else { self.cfg.model.as_str() },
                "voice_session": session_meta,
            }));
        if let Some(acct) = account_id {
            req = req.header("ChatGPT-Account-Id", acct);
        }
        let resp = req.send().await.context("запрос к ChatGPT Web")?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            bail!("ChatGPT Web HTTP {status}: {}", body.trim());
        }
        let body = resp.text().await?;
        let reply = extract_chatgpt_web_reply(&body)?;
        Ok(AgentResponse {
            text: reply,
            keep_listening: true,
            ..AgentResponse::default()
        })
    }

    async fn record_turn(&self, user: &str, assistant: &str) {
        let mut h = self.history.write().await;
        if !user.trim().is_empty() {
            h.push(AgentMessage::now("user", user));
        }
        if !assistant.trim().is_empty() {
            h.push(AgentMessage::now("assistant", assistant));
        }
        let limit = self.cfg.history_turns.max(1) * 2;
        if h.len() > limit {
            let drain = h.len() - limit;
            h.drain(..drain);
        }
    }
}

fn extract_chatgpt_web_reply(raw: &str) -> Result<String> {
    let mut last_text = String::new();
    for line in raw.lines() {
        let trimmed = line
            .strip_prefix("data:")
            .map(str::trim)
            .unwrap_or(line.trim());
        if trimmed.is_empty() || trimmed == "[DONE]" {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if let Some(parts) = v
                .pointer("/message/content/parts")
                .and_then(Value::as_array)
            {
                let joined: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
                if !joined.is_empty() {
                    last_text = joined.join("\n");
                }
            } else if let Some(t) = v
                .get("reply")
                .or_else(|| v.get("text"))
                .and_then(Value::as_str)
            {
                last_text = t.to_owned();
            }
        }
    }
    if last_text.trim().is_empty() {
        bail!("ChatGPT Web вернул пустой ответ");
    }
    Ok(last_text.trim().to_owned())
}

#[async_trait]
impl Agent for OpenAiLiveAgent {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        if self.cfg.name.is_empty() {
            "GPT Live"
        } else {
            &self.cfg.name
        }
    }

    fn kind(&self) -> AgentType {
        AgentType::OpenaiLive
    }

    fn config(&self) -> &AgentConfig {
        &self.cfg
    }

    fn capabilities(&self) -> AgentCapabilities {
        let native_ws = matches!(
            self.cfg.auth,
            OpenAiLiveAuth::ApiKey | OpenAiLiveAuth::Codex
        ) || !self.cfg.ws_url.trim().is_empty();
        AgentCapabilities {
            text_dialog: true,
            native_voice: native_ws,
            own_memory: self.cfg.auth != OpenAiLiveAuth::ApiKey,
            background_tasks: true,
            proactive_notifications: true,
            native_tools: native_ws,
        }
    }

    async fn status(&self) -> AgentRuntimeStatus {
        let auth_ok = self.resolve_auth().is_ok();
        AgentRuntimeStatus {
            id: self.id.clone(),
            name: self.display_name().to_owned(),
            kind: AgentType::OpenaiLive,
            active: false,
            enabled: self.cfg.enabled,
            color: self.cfg.color.clone(),
            voice: self.cfg.voice.clone(),
            state: if auth_ok {
                AgentConnectionState::Ready
            } else {
                AgentConnectionState::Unconfigured
            },
            capabilities: self.capabilities(),
            detail: Some(format!(
                "auth={}, model={}",
                self.cfg.auth.as_str(),
                if self.cfg.model.is_empty() {
                    DEFAULT_REALTIME_MODEL
                } else {
                    self.cfg.model.as_str()
                }
            )),
        }
    }

    async fn send_text(&self, ctx: &AgentTurnContext, text: &str) -> Result<AgentResponse> {
        let resp = match self.cfg.auth {
            OpenAiLiveAuth::ChatgptWeb => self.run_chatgpt_web_text(ctx, text).await?,
            OpenAiLiveAuth::ApiKey | OpenAiLiveAuth::Codex => {
                if self.cfg.local_command_fallback {
                    if let Some(local) = try_local_command_fallback(ctx, text).await {
                        return Ok(local);
                    }
                }
                self.run_realtime_ws_turn(ctx, Some(text), None).await?
            }
        };
        self.record_turn(text, &resp.text).await;
        Ok(resp)
    }

    async fn send_audio(&self, ctx: &AgentTurnContext, pcm_16k: &[i16]) -> Result<AgentResponse> {
        let resp = self.run_realtime_ws_turn(ctx, None, Some(pcm_16k)).await?;
        let user = resp.user_transcript.as_deref().unwrap_or("[голос]");
        self.record_turn(user, &resp.text).await;
        Ok(resp)
    }

    async fn history(&self) -> Vec<AgentMessage> {
        self.history.read().await.clone()
    }

    async fn clear_history(&self) -> Result<()> {
        self.history.write().await.clear();
        Ok(())
    }

    async fn pair_info(&self) -> Result<Value> {
        Ok(json!({
            "agent": self.id,
            "kind": "openai_live",
            "auth": self.cfg.auth.as_str(),
            "configured": self.resolve_auth().is_ok(),
            "codex_auth_path": self.cfg.codex_auth_path,
            "signaling_url": DEFAULT_CHATGPT_WEB_SIGNALING,
        }))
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
                percent: 40,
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
            self.set_percent(40 + delta)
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
            BTreeMap::from([(
                "gpt".into(),
                petrovich_core::config::PermissionRuleConfig {
                    tier: PermissionTier::StationControl,
                    ..Default::default()
                },
            )]),
            PermissionTier::User,
        );
        AuthorizedToolExecutor::new(tools, perms)
    }

    #[test]
    fn decodes_nested_chatgpt_web_wire_events_and_session() {
        let session = encode_chatgpt_web_session("orbit", "gpt-5-mini", "extended");
        assert_eq!(session["voice_mode"], "wingman");
        assert_eq!(session["voice"], "orbit");

        let hangup = r#"{"type":"data_message","data":"{\"type\":\"usage_update\",\"instructions\":{\"hang_up\":true}}"}"#;
        assert_eq!(
            decode_chatgpt_web_event(hangup.as_bytes()).unwrap(),
            ChatGptWebWireEvent::HangUp {
                reason: "hang_up".into()
            }
        );

        let limit = r#"{"type":"usage_update","rate_limit_message":{"exceeded":true}}"#;
        assert!(matches!(
            decode_chatgpt_web_event(limit.as_bytes()).unwrap(),
            ChatGptWebWireEvent::RateLimited { .. }
        ));
    }

    #[test]
    fn loads_codex_auth_json_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        std::fs::write(
            &path,
            r#"{"tokens":{"access_token":"codex-jwt-123","account_id":"acct_abc"}}"#,
        )
        .unwrap();
        let creds = load_codex_auth_file(&path).unwrap();
        assert_eq!(creds.bearer_token, "codex-jwt-123");
        assert_eq!(creds.account_id.as_deref(), Some("acct_abc"));
    }

    #[tokio::test]
    async fn realtime_ws_streams_audio_and_executes_station_tool() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut saw_tool_output = false;
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(&txt).unwrap();
                match v["type"].as_str().unwrap_or("") {
                    "response.create" if !saw_tool_output => {
                        ws.send(Message::Text(
                            json!({
                                "type": "response.function_call_arguments.done",
                                "call_id": "call_1",
                                "name": "volume",
                                "arguments": "{\"action\":\"set\",\"value\":80}"
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                        ws.send(Message::Text(
                            json!({
                                "type": "response.done",
                                "response": {"output": [{"type": "function_call"}]}
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    }
                    "conversation.item.create"
                        if v.pointer("/item/type").and_then(Value::as_str)
                            == Some("function_call_output") =>
                    {
                        saw_tool_output = true;
                        let out = v["item"]["output"].as_str().unwrap_or("");
                        assert!(out.contains("80"), "{out}");
                    }
                    "response.create" if saw_tool_output => {
                        let audio_b64 = base64::engine::general_purpose::STANDARD
                            .encode(samples_to_pcm16le(&[100, -100, 200, -200]));
                        ws.send(Message::Text(
                            json!({"type": "response.audio.delta", "delta": audio_b64})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                        ws.send(Message::Text(
                            json!({"type": "response.audio_transcript.delta", "delta": "Громкость 80%."})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                        ws.send(Message::Text(
                            json!({"type": "response.done", "response": {"output": []}})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                        break;
                    }
                    _ => {}
                }
            }
        });

        let cfg = AgentConfig {
            kind: AgentType::OpenaiLive,
            auth: OpenAiLiveAuth::ApiKey,
            name: "Джарвис".into(),
            ws_url: format!("ws://{addr}/v1/realtime"),
            api_key_env: "OPENAI_KEY".into(),
            ..AgentConfig::default()
        };
        let secrets = Secrets::from_map(BTreeMap::from([("OPENAI_KEY".into(), "sk-test".into())]));
        let agent = OpenAiLiveAgent::new("gpt", cfg, "", &secrets).unwrap();
        let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
        let ctx = AgentTurnContext {
            executor: make_executor(),
            caller: CallerIdentity::Agent("gpt".into()),
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            notifications: notify_tx,
            speak: true,
        };

        let resp = agent.send_audio(&ctx, &[0i16; 320]).await.unwrap();
        assert_eq!(resp.text, "Громкость 80%.");
        let audio = resp.audio.expect("audio response");
        assert_eq!(audio.sample_rate, 24_000);
        assert_eq!(audio.pcm, vec![100, -100, 200, -200]);
    }
}

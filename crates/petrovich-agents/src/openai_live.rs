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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use petrovich_control::UntrustedGuard;
use petrovich_core::config::{AgentConfig, AgentType, OpenAiLiveAuth};
use petrovich_core::{ApiKeys, Secrets};
use petrovich_tools::ControlAction;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, RwLock};
use tokio_tungstenite::tungstenite::Message;

use crate::types::{
    build_http_client, connect_ws_with_headers, effective_proxy, execute_guarded_tool,
    parse_tool_args, pcm16le_to_samples, resample_mono_i16, samples_to_pcm16le,
    try_local_command_fallback, Agent, AgentAudio, AgentCapabilities, AgentConnectionState,
    AgentMessage, AgentResponse, AgentRuntimeStatus, AgentTurnContext, AgentWsStream, LiveEvent,
    StreamingAgc,
};

pub const DEFAULT_REALTIME_WS: &str = "wss://api.openai.com/v1/realtime";
pub const DEFAULT_REALTIME_MODEL: &str = "gpt-realtime";
pub const DEFAULT_CHATGPT_WEB_SIGNALING: &str = "https://chatgpt.com/realtime/wm?dcid=0";
const REALTIME_SAMPLE_RATE: u32 = 24_000;
const MAX_WIRE_MESSAGE_BYTES: usize = 256 * 1024;
const HISTORY_SEED_MAX_MESSAGES: usize = 6;
const STOP_AFTER_TURN_WATCHDOG: Duration = Duration::from_secs(6);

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
    proxy: String,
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
        let proxy = effective_proxy(&cfg.proxy, default_proxy);
        let http = build_http_client(&cfg.proxy, default_proxy, cfg.timeout_ms)?;
        Ok(Self {
            id: id.into(),
            cfg,
            proxy,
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

    fn model_name(&self) -> &str {
        if self.cfg.model.trim().is_empty() {
            DEFAULT_REALTIME_MODEL
        } else {
            self.cfg.model.trim()
        }
    }

    fn is_legacy_beta_model(&self) -> bool {
        let m = self.model_name().to_ascii_lowercase();
        m.contains("gpt-4o-realtime") || m.contains("gpt-4o-mini-realtime")
    }

    fn realtime_ws_url(&self) -> String {
        if !self.cfg.ws_url.trim().is_empty() {
            return self.cfg.ws_url.trim().to_owned();
        }
        format!("{DEFAULT_REALTIME_WS}?model={}", self.model_name())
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

    fn build_session_update(
        &self,
        ctx: &AgentTurnContext,
        want_audio: bool,
        duplex: bool,
    ) -> Value {
        let voice = self
            .cfg
            .voice
            .as_deref()
            .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("native"))
            .unwrap_or("alloy");
        let instructions = self.cfg.system_prompt.clone().unwrap_or_else(|| {
            if duplex {
                "Ты живой голосовой помощник на Яндекс Станции. Это непрерывный голосовой разговор в реальном времени. Отвечай кратко, живо, естественно и ТОЛЬКО на русском языке. Если пользователь просит завершить разговор (например, «стоп», «хватит», «пока», «отбой»), кратко попрощайся и вызови инструмент stop."
                    .into()
            } else {
                "Ты голосовой помощник на Яндекс Станции. Отвечай кратко, живо и по делу на русском языке."
                    .into()
            }
        });
        let mut tools = self.realtime_tools_schema(ctx);
        if duplex {
            tools.retain(|d| d["name"] != "emotion");
        }
        if self.is_legacy_beta_model() {
            let mut session = json!({
                "modalities": if want_audio { json!(["audio", "text"]) } else { json!(["text"]) },
                "instructions": instructions,
                "voice": voice,
                "input_audio_format": "pcm16",
                "output_audio_format": "pcm16",
                "input_audio_transcription": { "model": "gpt-4o-mini-transcribe" },
                "tools": tools,
                "tool_choice": "auto",
            });
            if duplex {
                session["turn_detection"] = json!({ "type": "server_vad" });
            } else {
                session["turn_detection"] = Value::Null;
            }
            return json!({ "type": "session.update", "session": session });
        }
        // GA Realtime API schema (gpt-realtime / default).
        let mut input_cfg = json!({
            "format": { "type": "audio/pcm", "rate": REALTIME_SAMPLE_RATE },
            "transcription": { "model": "gpt-4o-mini-transcribe" },
            "turn_detection": if duplex {
                json!({ "type": "semantic_vad" })
            } else {
                Value::Null
            },
        });
        if !duplex {
            input_cfg.as_object_mut().unwrap().remove("turn_detection");
        }
        let mut audio_cfg = json!({ "input": input_cfg });
        if want_audio {
            audio_cfg["output"] = json!({
                "format": { "type": "audio/pcm", "rate": REALTIME_SAMPLE_RATE },
                "voice": voice,
            });
        }
        json!({
            "type": "session.update",
            "session": {
                "type": "realtime",
                "model": self.model_name(),
                "output_modalities": if want_audio { json!(["audio"]) } else { json!(["text"]) },
                "instructions": instructions,
                "audio": audio_cfg,
                "tools": tools,
                "tool_choice": "auto",
            }
        })
    }

    async fn open_realtime_session(
        &self,
        ctx: &AgentTurnContext,
        want_audio: bool,
        duplex: bool,
    ) -> Result<AgentWsStream> {
        let url = self.realtime_ws_url();
        let connect_timeout = Duration::from_millis(self.cfg.timeout_ms.min(20_000));
        let legacy = self.is_legacy_beta_model();

        let candidates: Vec<(String, Option<String>)> = match self.cfg.auth {
            OpenAiLiveAuth::ApiKey => {
                let mut attempt = self.keys.attempt_iter();
                let mut list = Vec::new();
                while attempt.has_untried() {
                    if let Some(k) = attempt.next_key() {
                        list.push((k.to_owned(), None));
                    }
                }
                if list.is_empty() {
                    bail!(
                        "GPT-Live '{}': не задан API-ключ в {}",
                        self.display_name(),
                        self.cfg.api_key_env
                    );
                }
                list
            }
            OpenAiLiveAuth::Codex | OpenAiLiveAuth::ChatgptWeb => vec![self.resolve_auth()?],
        };

        let mut last_err = None;
        let mut ws_opt = None;
        for (idx, (token, account_id)) in candidates.iter().enumerate() {
            let mut headers = vec![("Authorization".to_owned(), format!("Bearer {token}"))];
            if legacy {
                headers.push(("OpenAI-Beta".to_owned(), "realtime=v1".to_owned()));
            }
            if let Some(acct) = account_id {
                headers.push(("ChatGPT-Account-Id".to_owned(), acct.clone()));
            }
            match connect_ws_with_headers(&url, &self.proxy, connect_timeout, &headers).await {
                Ok(ws) => {
                    ws_opt = Some(ws);
                    break;
                }
                Err(e) => {
                    if idx + 1 < candidates.len() {
                        tracing::warn!(
                            "OpenAI Realtime: подключение не удалось, пробую следующий ключ: {e:#}"
                        );
                    }
                    last_err = Some(e);
                }
            }
        }
        let mut ws = ws_opt.ok_or_else(|| {
            last_err
                .unwrap_or_else(|| anyhow!("подключение к OpenAI Realtime WebSocket не удалось"))
                .context("подключение к OpenAI Realtime WebSocket")
        })?;

        let session_update = self.build_session_update(ctx, want_audio, duplex);
        ws.send(Message::Text(session_update.to_string().into()))
            .await?;

        // Подгружаем недавние реплики для сохранения контекста при переподключении.
        let seed: Vec<AgentMessage> = {
            let h = self.history.read().await;
            let skip = h.len().saturating_sub(HISTORY_SEED_MAX_MESSAGES);
            h.iter()
                .skip(skip)
                .filter(|m| !m.text.trim().is_empty() && m.text != "[голос]")
                .cloned()
                .collect()
        };
        for m in seed {
            let (role, content_type) = if m.role == "assistant" {
                ("assistant", "output_text")
            } else {
                ("user", "input_text")
            };
            let item = json!({
                "type": "conversation.item.create",
                "item": {
                    "type": "message",
                    "role": role,
                    "content": [{ "type": content_type, "text": m.text }],
                }
            });
            let _ = ws.send(Message::Text(item.to_string().into())).await;
        }
        Ok(ws)
    }

    /// Выполняет один голосовой или текстовый ход через OpenAI Realtime WebSocket.
    async fn run_realtime_ws_turn(
        &self,
        ctx: &AgentTurnContext,
        text: Option<&str>,
        audio_16k: Option<&[i16]>,
    ) -> Result<AgentResponse> {
        let want_audio = ctx.speak || audio_16k.is_some();
        let mut ws = self.open_realtime_session(ctx, want_audio, false).await?;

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
        let mut control: Option<ControlAction> = None;
        let mut guard = UntrustedGuard::new();
        let mut tool_rounds = 0u8;
        let stream_tx = want_audio.then_some(ctx.audio_tx.as_ref()).flatten();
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
                "response.output_audio.delta" | "response.audio.delta" => {
                    if let Some(b64) = ev.get("delta").and_then(Value::as_str) {
                        if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64) {
                            if let Some(tx) = stream_tx {
                                let _ = tx.send(AgentAudio {
                                    pcm: pcm16le_to_samples(&decoded),
                                    sample_rate: REALTIME_SAMPLE_RATE,
                                });
                            } else {
                                out_audio_bytes.extend_from_slice(&decoded);
                            }
                        }
                    }
                }
                "response.output_audio_transcript.delta"
                | "response.audio_transcript.delta"
                | "response.output_text.delta"
                | "response.text.delta" => {
                    if let Some(delta) = ev.get("delta").and_then(Value::as_str) {
                        out_text.push_str(delta);
                    }
                }
                "conversation.item.input_audio_transcription.completed" => {
                    if let Some(tr) = ev.get("transcript").and_then(Value::as_str) {
                        let trimmed = tr.trim();
                        if !trimmed.is_empty() {
                            user_transcript = Some(trimmed.to_owned());
                        }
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
                    let args = parse_tool_args(ev.get("arguments"));
                    let (output, ctrl, _) =
                        execute_guarded_tool(ctx, &mut guard, name, &args).await;
                    if control.is_none() {
                        control = ctrl;
                    }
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

        let audio = if stream_tx.is_none() && !out_audio_bytes.is_empty() {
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
            control,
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
            full_duplex: native_ws,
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

    async fn run_live_duplex(
        &self,
        ctx: AgentTurnContext,
        mut mic_rx: mpsc::Receiver<Vec<i16>>,
        speaker_playing: Arc<AtomicBool>,
        events_tx: mpsc::UnboundedSender<LiveEvent>,
    ) {
        let native_ws = matches!(
            self.cfg.auth,
            OpenAiLiveAuth::ApiKey | OpenAiLiveAuth::Codex
        ) || !self.cfg.ws_url.trim().is_empty();
        if !native_ws {
            let _ = events_tx.send(LiveEvent::Closed {
                reason: Some(format!(
                    "агент '{}' (auth={}) не поддерживает полнодуплексный WebSocket",
                    self.display_name(),
                    self.cfg.auth.as_str()
                )),
                is_error: true,
            });
            return;
        }

        // Контекст живёт одну сессию: озвучка шагов schedule идёт голосом OpenAI Live.
        let (notice_tx, mut notices) = mpsc::channel::<String>(16);
        let mut ctx = ctx;
        let tools = ctx.executor.tool_context();
        let scheduler = tools.scheduler().with_announcer(notice_tx);
        ctx.executor = ctx.executor.scoped_tools(tools.with_scheduler(scheduler));

        let mut ws = match self.open_realtime_session(&ctx, true, true).await {
            Ok(s) => s,
            Err(e) => {
                let _ = events_tx.send(LiveEvent::Closed {
                    reason: Some(format!("{e:#}")),
                    is_error: true,
                });
                return;
            }
        };
        let _ = events_tx.send(LiveEvent::Connected);

        const SEND_BATCH_SAMPLES: usize = 640; // 40 мс @ 16 кГц -> 960 @ 24 кГц
        let mut mic_buf: Vec<i16> = Vec::with_capacity(SEND_BATCH_SAMPLES * 2);
        let mut agc = StreamingAgc::default();
        let mut last_user_text = String::new();
        let mut out_text = String::new();
        let mut active_item_id: Option<String> = None;
        let mut audio_sent_ms: u64 = 0;
        let mut responding = false;
        let mut stop_after_turn = false;
        let mut stop_deadline: Option<tokio::time::Instant> = None;
        let mut close_reason: Option<String> = None;
        let mut is_error = false;
        let mut cancel_tick = tokio::time::interval(Duration::from_millis(50));
        cancel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut calls = futures_util::stream::FuturesUnordered::new();
        let mut pending_calls: usize = 0;
        let mut guard = UntrustedGuard::new();

        loop {
            tokio::select! {
                _ = cancel_tick.tick() => {
                    if ctx.is_cancelled() {
                        break;
                    }
                    if let Some(deadline) = stop_deadline {
                        if tokio::time::Instant::now() >= deadline {
                            close_reason = Some("остановлено голосом".into());
                            break;
                        }
                    }
                }
                maybe_pcm = mic_rx.recv() => {
                    let Some(frame) = maybe_pcm else {
                        break;
                    };
                    if frame.is_empty() {
                        continue;
                    }
                    mic_buf.extend_from_slice(&frame);
                    while let Ok(more) = mic_rx.try_recv() {
                        mic_buf.extend_from_slice(&more);
                        if mic_buf.len() >= SEND_BATCH_SAMPLES * 4 {
                            break;
                        }
                    }
                    if mic_buf.len() < SEND_BATCH_SAMPLES {
                        continue;
                    }
                    let playing = speaker_playing.load(Ordering::Acquire);
                    agc.process_in_place(&mut mic_buf, playing);
                    let pcm_24k = resample_mono_i16(&mic_buf, 16_000, REALTIME_SAMPLE_RATE);
                    mic_buf.clear();
                    let raw = samples_to_pcm16le(&pcm_24k);
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
                    let msg = json!({
                        "type": "input_audio_buffer.append",
                        "audio": b64,
                    });
                    if let Err(e) = ws.send(Message::Text(msg.to_string().into())).await {
                        close_reason = Some(format!("ошибка отправки аудио в OpenAI Live: {e}"));
                        is_error = true;
                        break;
                    }
                }
                Some((call_id, output, ctrl)) = calls.next(), if !calls.is_empty() => {
                    pending_calls = pending_calls.saturating_sub(1);
                    match ctrl {
                        Some(ControlAction::StopSpeaking) => {
                            stop_after_turn = true;
                            stop_deadline = Some(tokio::time::Instant::now() + STOP_AFTER_TURN_WATCHDOG);
                        }
                        Some(ControlAction::ResetDialog) => {
                            guard.reset();
                            let _ = self.clear_history().await;
                            let _ = events_tx.send(LiveEvent::Control(ControlAction::ResetDialog));
                        }
                        Some(other) => {
                            let _ = events_tx.send(LiveEvent::Control(other));
                        }
                        None => {}
                    }
                    let item = json!({
                        "type": "conversation.item.create",
                        "item": {
                            "type": "function_call_output",
                            "call_id": call_id,
                            "output": output,
                        }
                    });
                    if let Err(e) = ws.send(Message::Text(item.to_string().into())).await {
                        close_reason = Some(format!("ошибка отправки function_call_output: {e}"));
                        is_error = true;
                        break;
                    }
                    if pending_calls == 0 {
                        if let Err(e) = ws
                            .send(Message::Text(json!({"type": "response.create"}).to_string().into()))
                            .await
                        {
                            close_reason = Some(format!("ошибка отправки response.create: {e}"));
                            is_error = true;
                            break;
                        }
                        responding = true;
                    }
                }
                Some(line) = notices.recv(), if !responding && !stop_after_turn && pending_calls == 0 && !speaker_playing.load(Ordering::Acquire) => {
                    let prompt = format!("Озвучь только текст текущего шага, без вызова инструментов: {line:?}");
                    let item = json!({
                        "type": "conversation.item.create",
                        "item": {
                            "type": "message",
                            "role": "user",
                            "content": [{ "type": "input_text", "text": prompt }],
                        }
                    });
                    if let Err(e) = ws.send(Message::Text(item.to_string().into())).await {
                        close_reason = Some(format!("ошибка отправки шага в OpenAI Live: {e}"));
                        is_error = true;
                        break;
                    }
                    if let Err(e) = ws
                        .send(Message::Text(json!({"type": "response.create"}).to_string().into()))
                        .await
                    {
                        close_reason = Some(format!("ошибка запроса озвучки шага: {e}"));
                        is_error = true;
                        break;
                    }
                    responding = true;
                }
                maybe_msg = ws.next() => {
                    let Some(msg_res) = maybe_msg else {
                        break;
                    };
                    let msg = match msg_res {
                        Ok(m) => m,
                        Err(e) => {
                            close_reason = Some(format!("ошибка чтения OpenAI Live: {e}"));
                            is_error = true;
                            break;
                        }
                    };
                    if let Message::Close(frame) = &msg {
                        if let Some(f) = frame {
                            if f.code != tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal {
                                close_reason = Some(format!("закрыто ({}): {}", f.code, f.reason));
                                is_error = true;
                            }
                        }
                        break;
                    }
                    let Message::Text(raw) = msg else {
                        continue;
                    };
                    let Ok(ev) = serde_json::from_str::<Value>(&raw) else {
                        continue;
                    };
                    let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
                    match ev_type {
                        "input_audio_buffer.speech_started" => {
                            let _ = events_tx.send(LiveEvent::InputActivity);
                            if responding || speaker_playing.load(Ordering::Acquire) {
                                tracing::debug!("OpenAI Live: пользователь начал говорить, прерываю ответ");
                                let _ = events_tx.send(LiveEvent::Interrupted);
                                let _ = ws.send(Message::Text(
                                    json!({"type": "response.cancel"}).to_string().into()
                                )).await;
                                if let Some(item_id) = active_item_id.take() {
                                    if audio_sent_ms > 0 {
                                        let _ = ws.send(Message::Text(
                                            json!({
                                                "type": "conversation.item.truncate",
                                                "item_id": item_id,
                                                "content_index": 0,
                                                "audio_end_ms": audio_sent_ms,
                                            }).to_string().into()
                                        )).await;
                                    }
                                }
                                responding = false;
                                out_text.clear();
                                audio_sent_ms = 0;
                            }
                        }
                        "input_audio_buffer.speech_stopped"
                        | "conversation.item.input_audio_transcription.delta" => {
                            let _ = events_tx.send(LiveEvent::InputActivity);
                        }
                        "conversation.item.input_audio_transcription.completed" => {
                            if let Some(tr) = ev.get("transcript").and_then(Value::as_str) {
                                let trimmed = tr.trim();
                                if !trimmed.is_empty() {
                                    last_user_text = trimmed.to_owned();
                                    let _ = events_tx.send(LiveEvent::UserTranscript(trimmed.to_owned()));
                                }
                            }
                        }
                        "response.created" => {
                            responding = true;
                            audio_sent_ms = 0;
                            active_item_id = None;
                        }
                        "response.output_item.added" => {
                            if ev.pointer("/item/type").and_then(Value::as_str) == Some("message") {
                                if let Some(id) = ev.pointer("/item/id").and_then(Value::as_str) {
                                    active_item_id = Some(id.to_owned());
                                }
                            }
                        }
                        "response.output_audio.delta" | "response.audio.delta" => {
                            responding = true;
                            if active_item_id.is_none() {
                                if let Some(id) = ev.get("item_id").and_then(Value::as_str) {
                                    active_item_id = Some(id.to_owned());
                                }
                            }
                            if let Some(b64) = ev.get("delta").and_then(Value::as_str) {
                                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                                    if !bytes.is_empty() {
                                        let pcm = pcm16le_to_samples(&bytes);
                                        audio_sent_ms = audio_sent_ms.saturating_add(
                                            (pcm.len() as u64 * 1000) / u64::from(REALTIME_SAMPLE_RATE),
                                        );
                                        let _ = events_tx.send(LiveEvent::Audio(AgentAudio {
                                            pcm,
                                            sample_rate: REALTIME_SAMPLE_RATE,
                                        }));
                                    }
                                }
                            }
                        }
                        "response.output_audio_transcript.delta"
                        | "response.audio_transcript.delta"
                        | "response.output_text.delta"
                        | "response.text.delta" => {
                            if let Some(delta) = ev.get("delta").and_then(Value::as_str) {
                                out_text.push_str(delta);
                            }
                        }
                        "response.function_call_arguments.done" => {
                            let call_id = ev
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or("call_0")
                                .to_owned();
                            let name = ev
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let args = parse_tool_args(ev.get("arguments"));
                            let ctx_clone = ctx.clone();
                            let mut call_guard = guard.clone();
                            if petrovich_control::reads_untrusted(&name, &args)
                                || ctx.executor.is_untrusted_tool(&name)
                            {
                                // Маркируем ход консервативно, если инструмент может вернуть внешние данные.
                                let _ = guard.observe(&name, &args, true, String::new());
                            }
                            tracing::info!("OpenAI Live toolCall: {name}");
                            pending_calls += 1;
                            calls.push(async move {
                                let (out, ctrl, _) =
                                    execute_guarded_tool(&ctx_clone, &mut call_guard, &name, &args)
                                        .await;
                                (call_id, out, ctrl)
                            });
                        }
                        "response.done" => {
                            responding = false;
                            let has_fn_call = ev
                                .pointer("/response/output")
                                .and_then(Value::as_array)
                                .is_some_and(|arr| {
                                    arr.iter().any(|item| {
                                        item.get("type").and_then(Value::as_str) == Some("function_call")
                                    })
                                });
                            if !has_fn_call && pending_calls == 0 {
                                let user_tr = std::mem::take(&mut last_user_text);
                                let asst_tr = std::mem::take(&mut out_text).trim().to_owned();
                                guard.reset();
                                if !user_tr.is_empty() || !asst_tr.is_empty() {
                                    self.record_turn(&user_tr, &asst_tr).await;
                                }
                                let _ = events_tx.send(LiveEvent::TurnComplete { text: asst_tr });
                                if stop_after_turn {
                                    close_reason = Some("остановлено голосом".into());
                                    break;
                                }
                            }
                        }
                        "error" => {
                            let code = ev
                                .pointer("/error/code")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let msg = ev
                                .pointer("/error/message")
                                .and_then(Value::as_str)
                                .unwrap_or("ошибка OpenAI Realtime");
                            if matches!(
                                code,
                                "response_cancel_not_active"
                                    | "conversation_already_has_active_response"
                            ) {
                                tracing::debug!("OpenAI Live (некритично, {code}): {msg}");
                            } else {
                                close_reason = Some(format!("OpenAI Realtime: {msg}"));
                                is_error = true;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        let _ = ws.close(None).await;
        let _ = events_tx.send(LiveEvent::Closed {
            reason: close_reason,
            is_error,
        });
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
    use petrovich_core::ports::{VolumeControl, VolumeStatus};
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
            audio_tx: None,
        };

        let resp = agent.send_audio(&ctx, &[0i16; 320]).await.unwrap();
        assert_eq!(resp.text, "Громкость 80%.");
        let audio = resp.audio.expect("audio response");
        assert_eq!(audio.sample_rate, 24_000);
        assert_eq!(audio.pcm, vec![100, -100, 200, -200]);
    }

    #[tokio::test]
    async fn full_duplex_ga_streams_audio_interrupts_and_routes_schedule_step() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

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
        assert!(agent.capabilities().full_duplex);

        let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
        let (local_tx, mut local_rx) = mpsc::channel(4);
        let executor = make_executor();
        let tools = executor.tool_context();
        let scheduler = tools.scheduler().with_announcer(local_tx);
        let ctx = AgentTurnContext {
            executor: executor.scoped_tools(tools.with_scheduler(scheduler)),
            caller: CallerIdentity::Agent("gpt".into()),
            cancelled: Arc::new(AtomicBool::new(false)),
            notifications: notify_tx,
            speak: true,
            audio_tx: None,
        };
        let (mic_tx, mic_rx) = mpsc::channel(8);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let playing = Arc::new(AtomicBool::new(true));
        let playing_flag = playing.clone();
        let task = tokio::spawn(async move {
            agent
                .run_live_duplex(ctx, mic_rx, playing_flag, ev_tx)
                .await
        });

        tokio::time::timeout(Duration::from_secs(4), async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let send = |v: Value| Message::Text(v.to_string().into());

            // GA session.update без legacy полей.
            let upd: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(upd["type"], "session.update");
            assert_eq!(upd["session"]["type"], "realtime");
            assert_eq!(
                upd["session"]["audio"]["input"]["turn_detection"]["type"],
                "semantic_vad"
            );
            assert!(matches!(ev_rx.recv().await, Some(LiveEvent::Connected)));

            // Микрофон уходит даже во время воспроизведения (24 кГц PCM16).
            mic_tx.send(vec![200; 640]).await.unwrap();
            let append: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(append["type"], "input_audio_buffer.append");
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(append["audio"].as_str().unwrap())
                .unwrap();
            assert_eq!(decoded.len(), 960 * 2);

            // Серверный VAD сообщает о перебивании → Interrupted + response.cancel.
            ws.send(send(json!({"type": "response.created"})))
                .await
                .unwrap();
            ws.send(send(json!({"type": "input_audio_buffer.speech_started"})))
                .await
                .unwrap();
            assert!(matches!(ev_rx.recv().await, Some(LiveEvent::InputActivity)));
            assert!(matches!(ev_rx.recv().await, Some(LiveEvent::Interrupted)));
            let cancel: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(cancel["type"], "response.cancel");

            // Транскрипт пользователя подтверждает активацию.
            ws.send(send(json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "transcript": "Пощелкай режимы"
            })))
            .await
            .unwrap();
            match ev_rx.recv().await {
                Some(LiveEvent::UserTranscript(t)) => assert_eq!(t, "Пощелкай режимы"),
                other => panic!("unexpected event: {other:?}"),
            }

            // Шаг schedule озвучивается голосом OpenAI Live, не локально.
            playing.store(false, Ordering::Release);
            ws.send(send(json!({
                "type": "response.function_call_arguments.done",
                "call_id": "sc_1",
                "name": "schedule",
                "arguments": "{\"action\":\"run\",\"steps\":[{\"say\":\"Красный режим\"}]}"
            })))
            .await
            .unwrap();
            let out_item: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(out_item["item"]["type"], "function_call_output");
            let rc: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(rc["type"], "response.create");
            ws.send(send(
                json!({"type": "response.done", "response": {"output": []}}),
            ))
            .await
            .unwrap();
            assert!(matches!(
                ev_rx.recv().await,
                Some(LiveEvent::TurnComplete { .. })
            ));

            let step_item: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert!(step_item.to_string().contains("Красный режим"));
            assert!(local_rx.try_recv().is_err());

            drop(mic_tx);
            task.await.unwrap();
        })
        .await
        .expect("тайм-аут теста OpenAI Live full duplex");
    }
}

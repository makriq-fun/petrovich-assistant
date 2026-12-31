//! Адаптер Google Gemini Multimodal Live API (`type = "gemini_live"`).
//!
//! Работает строго по API-ключу Google AI Studio (`auth = "api_key"`,
//! `api_key_env` / `api_key_envs` с ротацией ключей).
//!
//! Протокол WebSocket `BidiGenerateContent`:
//! 1. `setup` (модель, модальности AUDIO/TEXT, голос, системная инструкция,
//!    `tools.functionDeclarations` из единого реестра инструментов Станции);
//! 2. ожидание `setupComplete`;
//! 3. `realtimeInput` (PCM16 16 кГц моно) или `clientContent` (текст);
//! 4. приём `serverContent` (аудио PCM16 24 кГц + транскрипция/текст) и
//!    выполнение `toolCall.functionCalls` с отправкой `toolResponse.functionResponses`.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use petrovich_control::UntrustedGuard;
use petrovich_core::config::{AgentConfig, AgentType};
use petrovich_core::{ApiKeys, Secrets};
use petrovich_tools::ControlAction;
use serde_json::{json, Value};
use tokio::sync::{Mutex, RwLock};
use tokio_tungstenite::tungstenite::Message;

use crate::types::{
    connect_ws, effective_proxy, execute_guarded_tool, parse_tool_args, pcm16le_to_samples,
    samples_to_pcm16le, try_local_command_fallback, Agent, AgentAudio, AgentCapabilities,
    AgentConnectionState, AgentMessage, AgentResponse, AgentRuntimeStatus, AgentTurnContext,
    AgentWsStream, LiveEvent, StreamingAgc,
};

pub const DEFAULT_GEMINI_LIVE_WS: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
pub const DEFAULT_GEMINI_LIVE_MODEL: &str = "models/gemini-2.5-flash-native-audio-preview-12-2025";
const GEMINI_OUTPUT_SAMPLE_RATE: u32 = 24_000;
const SESSION_IDLE_TTL: Duration = Duration::from_secs(8 * 60);
const HISTORY_SEED_MAX_MESSAGES: usize = 6;
const STOP_AFTER_TURN_WATCHDOG: Duration = Duration::from_secs(6);
const MAX_GOAWAY_RECONNECTS: u8 = 2;

struct LiveSession {
    ws: AgentWsStream,
    last_used: tokio::time::Instant,
    closing: bool,
}

pub struct GeminiLiveAgent {
    id: String,
    cfg: AgentConfig,
    proxy: String,
    keys: ApiKeys,
    history: RwLock<Vec<AgentMessage>>,
    session: Mutex<Option<LiveSession>>,
}

impl GeminiLiveAgent {
    pub fn new(
        id: impl Into<String>,
        cfg: AgentConfig,
        default_proxy: &str,
        secrets: &Secrets,
    ) -> Self {
        let primary = if cfg.api_key_env.trim().is_empty() {
            "GEMINI_API_KEY"
        } else {
            cfg.api_key_env.trim()
        };
        let proxy = effective_proxy(&cfg.proxy, default_proxy);
        let keys = ApiKeys::from_secrets(secrets, primary, &cfg.api_key_envs);
        Self {
            id: id.into(),
            cfg,
            proxy,
            keys,
            history: RwLock::new(Vec::new()),
            session: Mutex::new(None),
        }
    }

    fn model_name(&self) -> String {
        let raw = self.cfg.model.trim();
        if raw.is_empty() {
            DEFAULT_GEMINI_LIVE_MODEL.to_owned()
        } else if raw.starts_with("models/") {
            raw.to_owned()
        } else {
            format!("models/{raw}")
        }
    }

    fn ws_url_with_key(&self, api_key: &str) -> String {
        let base = if self.cfg.ws_url.trim().is_empty() {
            DEFAULT_GEMINI_LIVE_WS
        } else {
            self.cfg.ws_url.trim()
        };
        if base.contains("key=") {
            base.to_owned()
        } else if base.contains('?') {
            format!("{base}&key={api_key}")
        } else {
            format!("{base}?key={api_key}")
        }
    }

    fn function_declarations(&self, ctx: &AgentTurnContext) -> Vec<Value> {
        ctx.executor
            .definitions_for(&ctx.caller)
            .into_iter()
            .map(|d| {
                let params = sanitize_gemini_schema(&d.function.parameters);
                json!({
                    "name": d.function.name,
                    "description": d.function.description,
                    "parameters": params,
                })
            })
            .collect()
    }

    fn is_audio_only_model(&self) -> bool {
        let m = self.model_name();
        m.contains("native-audio") || m.contains("-live")
    }

    async fn open_session(
        &self,
        ctx: &AgentTurnContext,
        request_audio: bool,
        auto_vad: bool,
    ) -> Result<LiveSession> {
        let mut keys = self.keys.attempt_iter();
        if keys.total() == 0 {
            bail!(
                "Gemini Live '{}': не задан API-ключ ({})",
                self.display_name(),
                if self.cfg.api_key_env.is_empty() {
                    "GEMINI_API_KEY"
                } else {
                    self.cfg.api_key_env.as_str()
                }
            );
        }
        let mut last_err = None;
        while keys.has_untried() {
            let api_key = keys.next_key().expect("has_untried").to_owned();
            match self
                .open_session_with_key(&api_key, ctx, request_audio, auto_vad)
                .await
            {
                Ok(session) => return Ok(session),
                Err(err) => {
                    if keys.has_untried() {
                        tracing::warn!(
                            "Gemini Live '{}': не удалось открыть сессию, пробую следующий ключ: {err:#}",
                            self.display_name()
                        );
                    }
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("не удалось открыть сессию Gemini Live")))
    }

    async fn open_session_with_key(
        &self,
        api_key: &str,
        ctx: &AgentTurnContext,
        request_audio: bool,
        auto_vad: bool,
    ) -> Result<LiveSession> {
        let url = self.ws_url_with_key(api_key);
        let connect_timeout = Duration::from_millis(self.cfg.timeout_ms.min(20_000));
        let start = tokio::time::Instant::now();
        let mut ws = connect_ws(&url, &self.proxy, connect_timeout)
            .await
            .context("подключение к Gemini Live WebSocket")?;

        let mut generation_config = json!({
            "responseModalities": if request_audio { json!(["AUDIO"]) } else { json!(["TEXT"]) },
        });
        if self.model_name().contains("gemini-2.5") {
            generation_config["thinkingConfig"] = json!({ "thinkingBudget": 0 });
        }
        if request_audio {
            if let Some(voice) = self
                .cfg
                .voice
                .as_deref()
                .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("native"))
            {
                generation_config["speechConfig"] = json!({
                    "voiceConfig": {
                        "prebuiltVoiceConfig": { "voiceName": voice }
                    }
                });
            }
        }

        let instructions = self.cfg.system_prompt.clone().unwrap_or_else(|| {
            if auto_vad {
                "Ты живой голосовой помощник на Яндекс Станции. Это непрерывный голосовой разговор в реальном времени. Отвечай кратко, живо, естественно и ТОЛЬКО на русском языке. Если пользователь просит завершить разговор (например, «стоп», «хватит», «пока», «отбой»), кратко попрощайся и вызови инструмент stop."
                    .into()
            } else {
                "Ты голосовой помощник на Яндекс Станции. Отвечай кратко, естественно и на русском языке."
                    .into()
            }
        });
        let mut declarations = self.function_declarations(ctx);
        if auto_vad {
            declarations.retain(|d| d["name"] != "emotion");
        }
        // В дуплексе чувствительность и длительность пауз выбирает Gemini.
        let vad_cfg = json!({ "disabled": !auto_vad });
        let mut setup_body = json!({
            "model": self.model_name(),
            "generationConfig": generation_config,
            "realtimeInputConfig": {
                "automaticActivityDetection": vad_cfg
            },
            "systemInstruction": {
                "parts": [{ "text": instructions }]
            },
        });
        if request_audio {
            setup_body["outputAudioTranscription"] = json!({});
        }
        setup_body["inputAudioTranscription"] = json!({});
        if !declarations.is_empty() {
            setup_body["tools"] = json!([{ "functionDeclarations": declarations }]);
        }

        ws.send(Message::Text(
            json!({ "setup": setup_body }).to_string().into(),
        ))
        .await?;

        let deadline = tokio::time::Instant::now() + connect_timeout;
        let mut setup_done = false;
        while !setup_done && tokio::time::Instant::now() < deadline {
            let next_msg = tokio::time::timeout(
                deadline.saturating_duration_since(tokio::time::Instant::now()),
                ws.next(),
            )
            .await;
            let Some(Ok(msg)) = next_msg.ok().flatten() else {
                bail!("Gemini Live закрыл соединение до setupComplete");
            };
            if let Message::Close(frame) = &msg {
                if let Some(f) = frame {
                    bail!(
                        "Gemini Live закрыл соединение до setupComplete (code={}, reason={})",
                        f.code,
                        f.reason
                    );
                }
                bail!("Gemini Live закрыл соединение до setupComplete");
            }
            if let Some(val) = decode_ws_json(&msg) {
                if let Some(err) = val.get("error") {
                    bail!("Gemini Live ошибка при setup: {err}");
                }
                if val.get("setupComplete").is_some() {
                    setup_done = true;
                }
            }
        }
        if !setup_done {
            bail!("Gemini Live: не получен setupComplete");
        }

        // Если это переподключение после паузы/сбоя, подгружаем последние реплики,
        // чтобы Gemini помнил контекст разговора.
        let seed_turns: Vec<Value> = {
            let h = self.history.read().await;
            let skip = h.len().saturating_sub(HISTORY_SEED_MAX_MESSAGES);
            h.iter()
                .skip(skip)
                .filter(|m| !m.text.trim().is_empty() && m.text != "[голос]")
                .map(|m| {
                    let role = if m.role == "assistant" {
                        "model"
                    } else {
                        "user"
                    };
                    json!({
                        "role": role,
                        "parts": [{ "text": m.text }],
                    })
                })
                .collect()
        };
        if !seed_turns.is_empty() {
            let _ = ws
                .send(Message::Text(
                    json!({
                        "clientContent": {
                            "turns": seed_turns,
                            "turnComplete": false
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await;
        }

        tracing::info!(
            "Gemini Live сессия открыта ({} мс, model={})",
            start.elapsed().as_millis(),
            self.model_name()
        );
        Ok(LiveSession {
            ws,
            last_used: tokio::time::Instant::now(),
            closing: false,
        })
    }

    async fn run_live_turn(
        &self,
        ctx: &AgentTurnContext,
        text: Option<&str>,
        audio_16k: Option<&[i16]>,
    ) -> Result<AgentResponse> {
        let want_audio = ctx.speak || audio_16k.is_some();
        let request_audio = want_audio || self.is_audio_only_model();

        let mut guard = self.session.lock().await;
        if let Some(s) = guard.as_ref() {
            if s.closing || s.last_used.elapsed() > SESSION_IDLE_TTL {
                if let Some(mut old) = guard.take() {
                    let _ = old.ws.close(None).await;
                }
            }
        }

        for attempt in 0..2 {
            let reused = guard.is_some();
            if guard.is_none() {
                *guard = Some(self.open_session(ctx, request_audio, false).await?);
            }
            let session = guard.as_mut().expect("session just opened");
            match self
                .run_turn_on_session(session, ctx, text, audio_16k, want_audio)
                .await
            {
                Ok(resp) => {
                    session.last_used = tokio::time::Instant::now();
                    if session.closing {
                        if let Some(mut old) = guard.take() {
                            let _ = old.ws.close(None).await;
                        }
                    }
                    return Ok(resp);
                }
                Err((err, got_output)) => {
                    if let Some(mut old) = guard.take() {
                        let _ = old.ws.close(None).await;
                    }
                    if reused && !got_output && !ctx.is_cancelled() && attempt == 0 {
                        tracing::info!(
                            "Gemini Live: повтор хода на новой сессии после обрыва: {err:#}"
                        );
                        continue;
                    }
                    return Err(err);
                }
            }
        }
        bail!("Gemini Live: не удалось выполнить ход")
    }

    async fn run_turn_on_session(
        &self,
        session: &mut LiveSession,
        ctx: &AgentTurnContext,
        text: Option<&str>,
        audio_16k: Option<&[i16]>,
        want_audio: bool,
    ) -> std::result::Result<AgentResponse, (anyhow::Error, bool)> {
        let ws = &mut session.ws;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(self.cfg.timeout_ms);

        // Отправляем ввод (PCM16 16 кГц через activityStart/audio/activityEnd либо текст).
        if let Some(pcm_16k) = audio_16k {
            if let Err(e) = ws
                .send(Message::Text(
                    json!({ "realtimeInput": { "activityStart": {} } })
                        .to_string()
                        .into(),
                ))
                .await
            {
                return Err((e.into(), false));
            }
            let raw_bytes = samples_to_pcm16le(pcm_16k);
            for chunk in raw_bytes.chunks(16 * 1024) {
                let b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
                let msg = json!({
                    "realtimeInput": {
                        "audio": {
                            "mimeType": "audio/pcm;rate=16000",
                            "data": b64,
                        }
                    }
                });
                if let Err(e) = ws.send(Message::Text(msg.to_string().into())).await {
                    return Err((e.into(), false));
                }
            }
            if let Err(e) = ws
                .send(Message::Text(
                    json!({ "realtimeInput": { "activityEnd": {} } })
                        .to_string()
                        .into(),
                ))
                .await
            {
                return Err((e.into(), false));
            }
        } else if let Some(user_text) = text {
            let msg = json!({
                "clientContent": {
                    "turns": [{
                        "role": "user",
                        "parts": [{ "text": user_text }]
                    }],
                    "turnComplete": true
                }
            });
            if let Err(e) = ws.send(Message::Text(msg.to_string().into())).await {
                return Err((e.into(), false));
            }
        }

        // Читаем serverContent, стримим аудио и обрабатываем toolCall.
        let mut out_text = String::new();
        let mut in_text = String::new();
        let mut out_audio_bytes: Vec<u8> = Vec::new();
        let mut out_sample_rate = GEMINI_OUTPUT_SAMPLE_RATE;
        let mut tool_rounds = 0u8;
        let mut got_output = false;
        let mut control: Option<ControlAction> = None;
        let mut guard = UntrustedGuard::new();
        let stream_tx = if want_audio {
            ctx.audio_tx.as_ref()
        } else {
            None
        };

        while tokio::time::Instant::now() < deadline {
            if ctx.is_cancelled() {
                return Err((anyhow!("ход Gemini Live отменён"), true));
            }
            let next_msg = tokio::time::timeout(
                deadline.saturating_duration_since(tokio::time::Instant::now()),
                ws.next(),
            )
            .await;
            let Some(msg_res) = next_msg.ok().flatten() else {
                session.closing = true;
                if got_output {
                    break;
                }
                return Err((anyhow!("Gemini Live закрыл соединение без ответа"), false));
            };
            let msg = match msg_res.context("чтение Gemini Live WS") {
                Ok(m) => m,
                Err(e) => return Err((e, got_output)),
            };
            if let Message::Close(frame) = &msg {
                session.closing = true;
                if let Some(f) = frame {
                    if f.code != tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal {
                        tracing::warn!(
                            "Gemini Live закрыл соединение: code={}, reason={}",
                            f.code,
                            f.reason
                        );
                    }
                }
                if !got_output {
                    return Err((anyhow!("Gemini Live закрыл соединение до ответа"), false));
                }
                break;
            }
            let Some(val) = decode_ws_json(&msg) else {
                continue;
            };
            if val.get("goAway").is_some() {
                session.closing = true;
            }
            if let Some(err) = val.get("error") {
                return Err((anyhow!("Gemini Live ошибка: {err}"), got_output));
            }

            if let Some(calls) = val
                .pointer("/toolCall/functionCalls")
                .and_then(Value::as_array)
            {
                got_output = true;
                if tool_rounds < 8 {
                    tool_rounds += 1;
                    let mut responses = Vec::with_capacity(calls.len());
                    for call in calls {
                        let call_id = call.get("id").and_then(Value::as_str).unwrap_or("call_0");
                        let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                        let args_str = parse_tool_args(call.get("args"));
                        let (text_out, ctrl, is_err) =
                            execute_guarded_tool(ctx, &mut guard, name, &args_str).await;
                        if control.is_none() {
                            control = ctrl;
                        }
                        let output = if is_err {
                            json!({ "error": text_out })
                        } else {
                            json!({ "result": text_out })
                        };
                        responses.push(json!({
                            "id": call_id,
                            "name": name,
                            "response": output,
                        }));
                    }
                    if let Err(e) = ws
                        .send(Message::Text(
                            json!({ "toolResponse": { "functionResponses": responses } })
                                .to_string()
                                .into(),
                        ))
                        .await
                    {
                        return Err((e.into(), got_output));
                    }
                }
            }

            if let Some(sc) = val.get("serverContent") {
                if let Some(tr) = sc
                    .pointer("/inputTranscription/text")
                    .and_then(Value::as_str)
                {
                    in_text.push_str(tr);
                }
                if let Some(tr) = sc
                    .pointer("/outputTranscription/text")
                    .and_then(Value::as_str)
                {
                    got_output = true;
                    out_text.push_str(tr);
                }
                if let Some(parts) = sc.pointer("/modelTurn/parts").and_then(Value::as_array) {
                    for part in parts {
                        let is_thought = part
                            .get("thought")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if !is_thought {
                            if let Some(t) = part.get("text").and_then(Value::as_str) {
                                got_output = true;
                                out_text.push_str(t);
                            }
                        }
                        if want_audio {
                            if let Some(inline) = part.get("inlineData") {
                                let mime = inline
                                    .get("mimeType")
                                    .and_then(Value::as_str)
                                    .unwrap_or("audio/pcm;rate=24000");
                                if let Some(rate) = parse_pcm_rate(mime) {
                                    out_sample_rate = rate;
                                }
                                if let Some(b64) = inline.get("data").and_then(Value::as_str) {
                                    if let Ok(bytes) =
                                        base64::engine::general_purpose::STANDARD.decode(b64)
                                    {
                                        if !bytes.is_empty() {
                                            got_output = true;
                                            if let Some(tx) = stream_tx {
                                                let _ = tx.send(AgentAudio {
                                                    pcm: pcm16le_to_samples(&bytes),
                                                    sample_rate: out_sample_rate,
                                                });
                                            } else {
                                                out_audio_bytes.extend_from_slice(&bytes);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if sc
                    .get("turnComplete")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    break;
                }
            }
        }

        let audio = if stream_tx.is_none() && !out_audio_bytes.is_empty() {
            Some(AgentAudio {
                pcm: pcm16le_to_samples(&out_audio_bytes),
                sample_rate: out_sample_rate,
            })
        } else {
            None
        };
        let user_transcript = {
            let trimmed = in_text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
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

async fn live_tool(
    ctx: AgentTurnContext,
    mut guard: UntrustedGuard,
    call: Value,
) -> (String, Value, Option<ControlAction>) {
    let id = call["id"].as_str().unwrap_or("call_0").to_owned();
    let name = call["name"].as_str().unwrap_or("");
    let args_str = parse_tool_args(call.get("args"));
    tracing::info!("Live toolCall: {name}");
    let (text_out, ctrl, is_err) = execute_guarded_tool(&ctx, &mut guard, name, &args_str).await;
    let response = if is_err {
        json!({"error": text_out})
    } else {
        json!({"result": text_out})
    };
    (
        id.clone(),
        json!({"id": id, "name": name, "response": response}),
        ctrl,
    )
}

fn decode_ws_json(msg: &Message) -> Option<Value> {
    match msg {
        Message::Text(txt) => serde_json::from_str(txt).ok(),
        Message::Binary(bin) => serde_json::from_slice(bin).ok(),
        _ => None,
    }
}

fn parse_pcm_rate(mime: &str) -> Option<u32> {
    for part in mime.split(';') {
        if let Some(rate) = part.trim().strip_prefix("rate=") {
            if let Ok(r) = rate.trim().parse::<u32>() {
                return Some(r);
            }
        }
    }
    None
}

/// Убирает из JSON Schema поля, которые Gemini Function Declarations отвергает
/// (например, `additionalProperties`).
pub fn sanitize_gemini_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if matches!(k.as_str(), "additionalProperties" | "$schema" | "default") {
                    continue;
                }
                out.insert(k.clone(), sanitize_gemini_schema(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_gemini_schema).collect()),
        other => other.clone(),
    }
}

#[async_trait]
impl Agent for GeminiLiveAgent {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        if self.cfg.name.is_empty() {
            "Gemini Live"
        } else {
            &self.cfg.name
        }
    }

    fn kind(&self) -> AgentType {
        AgentType::GeminiLive
    }

    fn config(&self) -> &AgentConfig {
        &self.cfg
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            text_dialog: true,
            native_voice: true,
            full_duplex: true,
            own_memory: false,
            background_tasks: true,
            proactive_notifications: true,
            native_tools: true,
        }
    }

    async fn status(&self) -> AgentRuntimeStatus {
        let configured = !self.keys.is_empty();
        AgentRuntimeStatus {
            id: self.id.clone(),
            name: self.display_name().to_owned(),
            kind: AgentType::GeminiLive,
            active: false,
            enabled: self.cfg.enabled,
            color: self.cfg.color.clone(),
            voice: self.cfg.voice.clone(),
            state: if configured {
                AgentConnectionState::Ready
            } else {
                AgentConnectionState::Unconfigured
            },
            capabilities: self.capabilities(),
            detail: Some(format!("API key, model={}", self.model_name())),
        }
    }

    async fn send_text(&self, ctx: &AgentTurnContext, text: &str) -> Result<AgentResponse> {
        if self.cfg.local_command_fallback {
            if let Some(local) = try_local_command_fallback(ctx, text).await {
                return Ok(local);
            }
        }
        let resp = self.run_live_turn(ctx, Some(text), None).await?;
        self.record_turn(text, &resp.text).await;
        Ok(resp)
    }

    async fn send_audio(&self, ctx: &AgentTurnContext, pcm_16k: &[i16]) -> Result<AgentResponse> {
        let resp = self.run_live_turn(ctx, None, Some(pcm_16k)).await?;
        let user_text = resp.user_transcript.as_deref().unwrap_or("[голос]");
        self.record_turn(user_text, &resp.text).await;
        Ok(resp)
    }

    async fn history(&self) -> Vec<AgentMessage> {
        self.history.read().await.clone()
    }

    async fn clear_history(&self) -> Result<()> {
        self.history.write().await.clear();
        if let Some(mut old) = self.session.lock().await.take() {
            let _ = old.ws.close(None).await;
        }
        Ok(())
    }

    async fn run_live_duplex(
        &self,
        ctx: AgentTurnContext,
        mut mic_rx: tokio::sync::mpsc::Receiver<Vec<i16>>,
        speaker_playing: std::sync::Arc<std::sync::atomic::AtomicBool>,
        events_tx: tokio::sync::mpsc::UnboundedSender<LiveEvent>,
    ) {
        // Контекст живёт ровно одну сессию. Шаги schedule не должны
        // оставлять в локальной очереди реплики от чужого голоса.
        let (notice_tx, mut notices) = tokio::sync::mpsc::channel::<String>(16);
        let mut ctx = ctx;
        let tools = ctx.executor.tool_context();
        let scheduler = tools.scheduler().with_announcer(notice_tx);
        ctx.executor = ctx.executor.scoped_tools(tools.with_scheduler(scheduler));
        let mut session = match self.open_session(&ctx, true, true).await {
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

        // 40 мс на пакет, без ожидания завершения инструмента.
        const SEND_BATCH_SAMPLES: usize = 640;
        let mut mic_buf: Vec<i16> = Vec::with_capacity(SEND_BATCH_SAMPLES * 2);
        let mut agc = StreamingAgc::default();
        let mut in_text = String::new();
        let mut out_text = String::new();
        let mut out_sample_rate = GEMINI_OUTPUT_SAMPLE_RATE;
        let mut stop_after_turn = false;
        let mut stop_deadline: Option<tokio::time::Instant> = None;
        let mut close_reason: Option<String> = None;
        let mut is_error = false;
        let mut guard = UntrustedGuard::new();
        let mut cancel_tick = tokio::time::interval(Duration::from_millis(50));
        cancel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut calls = futures_util::stream::FuturesUnordered::new();
        let mut pending =
            std::collections::HashMap::<String, futures_util::future::AbortHandle>::new();
        let mut responding = false;
        let mut reconnects: u8 = 0;

        'session: loop {
            let mut go_away = false;
            let mut user_left = false;
            loop {
                tokio::select! {
                    _ = cancel_tick.tick() => {
                        if ctx.is_cancelled() {
                            user_left = true;
                            break;
                        }
                        if let Some(deadline) = stop_deadline {
                            if tokio::time::Instant::now() >= deadline {
                                close_reason = Some("остановлено голосом".into());
                                user_left = true;
                                break;
                            }
                        }
                    }
                    maybe_pcm = mic_rx.recv() => {
                        let Some(frame) = maybe_pcm else {
                            user_left = true;
                            break;
                        };
                        if frame.is_empty() {
                            continue;
                        }
                        mic_buf.extend_from_slice(&frame);
                        // Дренируем уже готовые кадры, чтобы не отставать от реального времени.
                        while let Ok(more) = mic_rx.try_recv() {
                            mic_buf.extend_from_slice(&more);
                            if mic_buf.len() >= SEND_BATCH_SAMPLES * 4 {
                                break;
                            }
                        }
                        if mic_buf.len() < SEND_BATCH_SAMPLES {
                            continue;
                        }
                        let playing = speaker_playing.load(std::sync::atomic::Ordering::Acquire);
                        agc.process_in_place(&mut mic_buf, playing);
                        let raw = samples_to_pcm16le(&mic_buf);
                        mic_buf.clear();
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
                        let msg = json!({
                            "realtimeInput": {
                                "audio": {
                                    "mimeType": "audio/pcm;rate=16000",
                                    "data": b64,
                                }
                            }
                        });
                        if let Err(e) = session.ws.send(Message::Text(msg.to_string().into())).await {
                            close_reason = Some(format!("ошибка отправки аудио в Gemini Live: {e}"));
                            is_error = true;
                            break;
                        }
                    }
                    Some(result) = calls.next(), if !calls.is_empty() => {
                        let Ok((id, response, ctrl)) = result else { continue };
                        pending.remove(&id);
                        match ctrl {
                            Some(ControlAction::StopSpeaking) => {
                                stop_after_turn = true;
                                stop_deadline =
                                    Some(tokio::time::Instant::now() + STOP_AFTER_TURN_WATCHDOG);
                            }
                            Some(ControlAction::ResetDialog) => {
                                guard.reset();
                                self.history.write().await.clear();
                                let _ = events_tx.send(LiveEvent::Control(ControlAction::ResetDialog));
                            }
                            Some(other) => {
                                let _ = events_tx.send(LiveEvent::Control(other));
                            }
                            None => {}
                        }
                        let msg = json!({"toolResponse": {"functionResponses": [response]}});
                        if let Err(e) = session.ws.send(Message::Text(msg.to_string().into())).await {
                            close_reason = Some(format!("ошибка отправки toolResponse: {e}"));
                            is_error = true;
                            break;
                        }
                    }
                    Some(line) = notices.recv(), if !responding && !stop_after_turn && in_text.is_empty() && calls.is_empty() &&
                        !speaker_playing.load(std::sync::atomic::Ordering::Acquire) => {
                        let prompt = format!("Озвучь только текст текущего шага, без вызова инструментов: {line:?}");
                        let msg = json!({"realtimeInput": {"text": prompt}});
                        if let Err(e) = session.ws.send(Message::Text(msg.to_string().into())).await {
                            close_reason = Some(format!("ошибка отправки шага: {e}"));
                            is_error = true;
                            break;
                        }
                        responding = true;
                    }
                    maybe_msg = session.ws.next() => {
                        let Some(msg_res) = maybe_msg else {
                            break;
                        };
                        let msg = match msg_res {
                            Ok(m) => m,
                            Err(e) => {
                                close_reason = Some(format!("ошибка чтения Gemini Live: {e}"));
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
                        let Some(val) = decode_ws_json(&msg) else {
                            continue;
                        };
                        if let Some(err) = val.get("error") {
                            close_reason = Some(format!("Gemini Live ошибка: {err}"));
                            is_error = true;
                            break;
                        }
                        if val.get("goAway").is_some() {
                            if !stop_after_turn && !ctx.is_cancelled() && reconnects < MAX_GOAWAY_RECONNECTS {
                                go_away = true;
                                break;
                            }
                            close_reason = Some("сервер попросил переподключиться (goAway)".into());
                            break;
                        }
                        if let Some(ids) = val.pointer("/toolCallCancellation/ids").and_then(Value::as_array) {
                            for id in ids.iter().filter_map(Value::as_str) {
                                if let Some(handle) = pending.remove(id) {
                                    handle.abort();
                                }
                            }
                        }
                        if let Some(batch) = val.pointer("/toolCall/functionCalls").and_then(Value::as_array) {
                            for call in batch {
                                let id = call["id"].as_str().unwrap_or("call_0").to_owned();
                                let name = call["name"].as_str().unwrap_or("");
                                let args_str = parse_tool_args(call.get("args"));
                                let call_guard = guard.clone();
                                if petrovich_control::reads_untrusted(name, &args_str)
                                    || ctx.executor.is_untrusted_tool(name)
                                {
                                    let _ = guard.observe(name, &args_str, true, String::new());
                                }
                                let (future, handle) = futures_util::future::abortable(
                                    live_tool(ctx.clone(), call_guard, call.clone()),
                                );
                                pending.insert(id, handle);
                                calls.push(future);
                            }
                        }
                        if let Some(sc) = val.get("serverContent") {
                            if sc.get("interrupted").and_then(Value::as_bool).unwrap_or(false) {
                                tracing::debug!("Live: модель прервала ответ");
                                responding = false;
                                let _ = events_tx.send(LiveEvent::Interrupted);
                                out_text.clear();
                            }
                            if let Some(tr) = sc.pointer("/inputTranscription/text").and_then(Value::as_str) {
                                if !tr.trim().is_empty() {
                                    let _ = events_tx.send(LiveEvent::InputActivity);
                                }
                                in_text.push_str(tr);
                            }
                            if let Some(tr) = sc.pointer("/outputTranscription/text").and_then(Value::as_str) {
                                out_text.push_str(tr);
                            }
                            if let Some(parts) = sc.pointer("/modelTurn/parts").and_then(Value::as_array) {
                                responding = true;
                                for part in parts {
                                    let is_thought = part
                                        .get("thought")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                    if !is_thought {
                                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                                            out_text.push_str(t);
                                        }
                                    }
                                    if let Some(inline) = part.get("inlineData") {
                                        let mime = inline
                                            .get("mimeType")
                                            .and_then(Value::as_str)
                                            .unwrap_or("audio/pcm;rate=24000");
                                        if let Some(rate) = parse_pcm_rate(mime) {
                                            out_sample_rate = rate;
                                        }
                                        if let Some(b64) = inline.get("data").and_then(Value::as_str) {
                                            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                                                if !bytes.is_empty() {
                                                    let _ = events_tx.send(LiveEvent::Audio(AgentAudio {
                                                        pcm: pcm16le_to_samples(&bytes),
                                                        sample_rate: out_sample_rate,
                                                    }));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            if sc.get("turnComplete").and_then(Value::as_bool).unwrap_or(false) {
                                responding = false;
                                let user_tr = in_text.trim().to_owned();
                                let asst_tr = out_text.trim().to_owned();
                                in_text.clear();
                                out_text.clear();
                                guard.reset();
                                if !user_tr.is_empty() {
                                    let _ = events_tx.send(LiveEvent::UserTranscript(user_tr.clone()));
                                }
                                if !user_tr.is_empty() || !asst_tr.is_empty() {
                                    self.record_turn(&user_tr, &asst_tr).await;
                                }
                                let _ = events_tx.send(LiveEvent::TurnComplete { text: asst_tr });
                                if stop_after_turn {
                                    close_reason = Some("остановлено голосом".into());
                                    user_left = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            let _ = session.ws.close(None).await;
            for (_, handle) in pending.drain() {
                handle.abort();
            }
            calls.clear();
            if go_away && !user_left {
                reconnects += 1;
                let user_tr = in_text.trim().to_owned();
                let asst_tr = out_text.trim().to_owned();
                in_text.clear();
                out_text.clear();
                if !user_tr.is_empty() || !asst_tr.is_empty() {
                    self.record_turn(&user_tr, &asst_tr).await;
                }
                tracing::info!(
                    "Gemini Live: прозрачное переподключение после goAway ({reconnects}/{MAX_GOAWAY_RECONNECTS})"
                );
                match self.open_session(&ctx, true, true).await {
                    Ok(next_session) => {
                        session = next_session;
                        responding = false;
                        continue 'session;
                    }
                    Err(e) => {
                        close_reason = Some(format!("ошибка переподключения после goAway: {e:#}"));
                        is_error = true;
                        break 'session;
                    }
                }
            }
            break 'session;
        }

        let _ = events_tx.send(LiveEvent::Closed {
            reason: close_reason,
            is_error,
        });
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
                percent: 30,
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
            self.set_percent(30 + delta)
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
                "gemini".into(),
                petrovich_core::config::PermissionRuleConfig {
                    tier: PermissionTier::StationControl,
                    ..Default::default()
                },
            )]),
            PermissionTier::User,
        );
        AuthorizedToolExecutor::new(tools, perms)
    }

    #[tokio::test]
    async fn gemini_live_ws_setup_tool_call_and_audio_output() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(&txt).unwrap();
                if v.get("setup").is_some() {
                    ws.send(Message::Text(
                        json!({"setupComplete": {}}).to_string().into(),
                    ))
                    .await
                    .unwrap();
                } else if v
                    .get("realtimeInput")
                    .and_then(|r| r.get("activityEnd"))
                    .is_some()
                {
                    ws.send(Message::Text(
                        json!({
                            "toolCall": {
                                "functionCalls": [{
                                    "id": "fc_1",
                                    "name": "volume",
                                    "args": {"action": "set", "value": 55}
                                }]
                            }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                } else if v.get("toolResponse").is_some() {
                    let b64 = base64::engine::general_purpose::STANDARD
                        .encode(samples_to_pcm16le(&[42, -42, 84, -84]));
                    ws.send(Message::Text(
                        json!({
                            "serverContent": {
                                "inputTranscription": {"text": "Сделай громкость 55"},
                                "outputTranscription": {"text": "Готово, громкость 55 процентов."},
                                "modelTurn": {
                                    "parts": [{
                                        "inlineData": {
                                            "mimeType": "audio/pcm;rate=24000",
                                            "data": b64
                                        }
                                    }]
                                },
                                "turnComplete": true
                            }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                    break;
                }
            }
        });

        let cfg = AgentConfig {
            kind: AgentType::GeminiLive,
            name: "Джемини".into(),
            ws_url: format!("ws://{addr}/ws"),
            api_key_env: "GEMINI_API_KEY".into(),
            ..AgentConfig::default()
        };
        let secrets = Secrets::from_map(BTreeMap::from([(
            "GEMINI_API_KEY".into(),
            "AIza-test-key".into(),
        )]));
        let agent = GeminiLiveAgent::new("gemini", cfg, "", &secrets);
        let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
        let (audio_tx, mut audio_rx) = mpsc::unbounded_channel();
        let ctx = AgentTurnContext {
            executor: make_executor(),
            caller: CallerIdentity::Agent("gemini".into()),
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            notifications: notify_tx,
            speak: true,
            audio_tx: Some(audio_tx),
        };

        let resp = agent.send_audio(&ctx, &[10i16; 160]).await.unwrap();
        assert_eq!(resp.text, "Готово, громкость 55 процентов.");
        assert_eq!(resp.user_transcript.as_deref(), Some("Сделай громкость 55"));
        assert!(resp.audio.is_none());
        let streamed = audio_rx.try_recv().expect("streamed audio chunk");
        assert_eq!(streamed.sample_rate, 24_000);
        assert_eq!(streamed.pcm, vec![42, -42, 84, -84]);
    }

    #[tokio::test]
    async fn duplex_interrupts_during_wait_and_routes_step_to_live_voice() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = AgentConfig {
            kind: AgentType::GeminiLive,
            ws_url: format!("ws://{}/ws", listener.local_addr().unwrap()),
            api_key_env: "GEMINI_API_KEY".into(),
            ..AgentConfig::default()
        };
        let secrets = Secrets::from_map(BTreeMap::from([(
            "GEMINI_API_KEY".into(),
            "AIza-test-key".into(),
        )]));
        let agent = GeminiLiveAgent::new("gemini", cfg, "", &secrets);
        let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
        let (local_tx, mut local_rx) = mpsc::channel(4);
        let executor = make_executor();
        let tools = executor.tool_context();
        let scheduler = tools.scheduler().with_announcer(local_tx);
        let ctx = AgentTurnContext {
            executor: executor.scoped_tools(tools.with_scheduler(scheduler)),
            caller: CallerIdentity::Agent("gemini".into()),
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            notifications: notify_tx,
            speak: true,
            audio_tx: None,
        };
        let (mic, rx) = mpsc::channel(4);
        let (tx, mut events) = mpsc::unbounded_channel();
        let playing = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = playing.clone();
        let task = tokio::spawn(async move { agent.run_live_duplex(ctx, rx, flag, tx).await });
        tokio::time::timeout(Duration::from_secs(3), async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let send = |v: Value| Message::Text(v.to_string().into());
            let setup = decode_ws_json(&ws.next().await.unwrap().unwrap()).unwrap();
            assert_eq!(setup["setup"]["realtimeInputConfig"]["automaticActivityDetection"], json!({"disabled":false}));
            ws.send(send(json!({"setupComplete":{}}))).await.unwrap();
            assert!(matches!(events.recv().await, Some(LiveEvent::Connected)));
            ws.send(send(json!({"toolCall":{"functionCalls":[
                {"id":"slow","name":"wait","args":{"seconds":10}}
            ]}}))).await.unwrap();
            ws.send(send(json!({"serverContent":{"interrupted":true}}))).await.unwrap();
            assert!(matches!(events.recv().await, Some(LiveEvent::Interrupted)));
            mic.send(vec![220; 640]).await.unwrap();
            let msg = decode_ws_json(&ws.next().await.unwrap().unwrap()).unwrap();
            let b64 = msg["realtimeInput"]["audio"]["data"].as_str().unwrap();
            let pcm = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
            assert!(pcm.iter().any(|b| *b != 0));
            ws.send(send(json!({"toolCallCancellation":{"ids":["slow"]}}))).await.unwrap();
            playing.store(false, std::sync::atomic::Ordering::Release);
            ws.send(send(json!({"toolCall":{"functionCalls":[
                {"id":"demo","name":"schedule","args":{"action":"run","steps":[{"say":"Синий режим"}]}}
            ]}}))).await.unwrap();
            let msg = decode_ws_json(&ws.next().await.unwrap().unwrap()).unwrap();
            let response = &msg["toolResponse"]["functionResponses"][0];
            assert_eq!(response["id"], "demo");
            assert!(response["response"].get("result").is_some(), "{response}");
            let msg = decode_ws_json(&ws.next().await.unwrap().unwrap()).unwrap();
            assert!(msg["realtimeInput"]["text"].as_str().unwrap().contains("Синий режим"));
            assert!(local_rx.try_recv().is_err());
            drop(mic);
            task.await.unwrap();
        }).await.expect("Live заблокирован долгим инструментом");
    }
}

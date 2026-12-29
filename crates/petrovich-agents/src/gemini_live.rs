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
use petrovich_core::config::{AgentConfig, AgentType};
use petrovich_core::{ApiKeys, Secrets};
use serde_json::{json, Value};
use tokio::sync::RwLock;
use tokio_tungstenite::tungstenite::Message;

use crate::types::{
    pcm16le_to_samples, samples_to_pcm16le, try_local_command_fallback, Agent, AgentAudio,
    AgentCapabilities, AgentConnectionState, AgentMessage, AgentResponse, AgentRuntimeStatus,
    AgentTurnContext,
};

pub const DEFAULT_GEMINI_LIVE_WS: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
pub const DEFAULT_GEMINI_LIVE_MODEL: &str = "models/gemini-2.5-flash-native-audio-preview-12-2025";
const GEMINI_OUTPUT_SAMPLE_RATE: u32 = 24_000;

pub struct GeminiLiveAgent {
    id: String,
    cfg: AgentConfig,
    keys: ApiKeys,
    history: RwLock<Vec<AgentMessage>>,
}

impl GeminiLiveAgent {
    pub fn new(id: impl Into<String>, cfg: AgentConfig, secrets: &Secrets) -> Self {
        let primary = if cfg.api_key_env.trim().is_empty() {
            "GEMINI_API_KEY"
        } else {
            cfg.api_key_env.trim()
        };
        let keys = ApiKeys::from_secrets(secrets, primary, &cfg.api_key_envs);
        Self {
            id: id.into(),
            cfg,
            keys,
            history: RwLock::new(Vec::new()),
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

    async fn run_live_turn(
        &self,
        ctx: &AgentTurnContext,
        text: Option<&str>,
        audio_16k: Option<&[i16]>,
    ) -> Result<AgentResponse> {
        let api_key = self
            .keys
            .attempt_iter()
            .next_key()
            .ok_or_else(|| {
                anyhow!(
                    "Gemini Live '{}': не задан API-ключ ({})",
                    self.display_name(),
                    if self.cfg.api_key_env.is_empty() {
                        "GEMINI_API_KEY"
                    } else {
                        self.cfg.api_key_env.as_str()
                    }
                )
            })?
            .to_owned();
        let url = self.ws_url_with_key(&api_key);
        let connect_timeout = Duration::from_millis(self.cfg.timeout_ms.min(20_000));
        let (mut ws, _) =
            tokio::time::timeout(connect_timeout, tokio_tungstenite::connect_async(&url))
                .await
                .context("тайм-аут подключения к Gemini Live")?
                .context("подключение к Gemini Live WebSocket")?;

        let want_audio = ctx.speak || audio_16k.is_some();
        let mut generation_config = json!({
            "responseModalities": if want_audio { json!(["AUDIO"]) } else { json!(["TEXT"]) },
        });
        if want_audio {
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
            "Ты голосовой помощник на Яндекс Станции. Отвечай кратко, естественно и на русском языке."
                .into()
        });
        let declarations = self.function_declarations(ctx);
        let mut setup_body = json!({
            "model": self.model_name(),
            "generationConfig": generation_config,
            "systemInstruction": {
                "parts": [{ "text": instructions }]
            },
        });
        if want_audio {
            setup_body["outputAudioTranscription"] = json!({});
        }
        if !declarations.is_empty() {
            setup_body["tools"] = json!([{ "functionDeclarations": declarations }]);
        }

        // 1. Отправляем setup и ждём setupComplete.
        ws.send(Message::Text(
            json!({ "setup": setup_body }).to_string().into(),
        ))
        .await?;

        let deadline = tokio::time::Instant::now() + Duration::from_millis(self.cfg.timeout_ms);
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
            if let Some(val) = decode_ws_json(&msg) {
                if val.get("setupComplete").is_some() {
                    setup_done = true;
                }
            }
        }
        if !setup_done {
            bail!("Gemini Live: не получен setupComplete");
        }

        // 2. Отправляем ввод (PCM16 16 кГц либо текст).
        if let Some(pcm_16k) = audio_16k {
            let raw_bytes = samples_to_pcm16le(pcm_16k);
            for chunk in raw_bytes.chunks(16 * 1024) {
                let b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
                let msg = json!({
                    "realtimeInput": {
                        "mediaChunks": [{
                            "mimeType": "audio/pcm;rate=16000",
                            "data": b64,
                        }]
                    }
                });
                ws.send(Message::Text(msg.to_string().into())).await?;
            }
            ws.send(Message::Text(
                json!({ "realtimeInput": { "audioStreamEnd": true } })
                    .to_string()
                    .into(),
            ))
            .await?;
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
            ws.send(Message::Text(msg.to_string().into())).await?;
        }

        // 3. Читаем serverContent и обрабатываем toolCall.
        let mut out_text = String::new();
        let mut out_audio_bytes: Vec<u8> = Vec::new();
        let mut out_sample_rate = GEMINI_OUTPUT_SAMPLE_RATE;
        let mut tool_rounds = 0u8;

        while tokio::time::Instant::now() < deadline {
            if ctx.is_cancelled() {
                let _ = ws.close(None).await;
                bail!("ход Gemini Live отменён");
            }
            let next_msg = tokio::time::timeout(
                deadline.saturating_duration_since(tokio::time::Instant::now()),
                ws.next(),
            )
            .await;
            let Some(msg_res) = next_msg.ok().flatten() else {
                break;
            };
            let msg = msg_res.context("чтение Gemini Live WS")?;
            if matches!(msg, Message::Close(_)) {
                break;
            }
            let Some(val) = decode_ws_json(&msg) else {
                continue;
            };

            if let Some(calls) = val
                .pointer("/toolCall/functionCalls")
                .and_then(Value::as_array)
            {
                if tool_rounds < 8 {
                    tool_rounds += 1;
                    let mut responses = Vec::with_capacity(calls.len());
                    for call in calls {
                        let call_id = call.get("id").and_then(Value::as_str).unwrap_or("call_0");
                        let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                        let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                        let output = match ctx
                            .executor
                            .execute(&ctx.caller, name, &args.to_string(), false)
                            .await
                        {
                            Ok(res) => json!({ "result": res.content }),
                            Err(e) => json!({ "error": format!("{e:#}") }),
                        };
                        responses.push(json!({
                            "id": call_id,
                            "name": name,
                            "response": output,
                        }));
                    }
                    ws.send(Message::Text(
                        json!({ "toolResponse": { "functionResponses": responses } })
                            .to_string()
                            .into(),
                    ))
                    .await?;
                }
            }

            if let Some(sc) = val.get("serverContent") {
                if let Some(tr) = sc
                    .pointer("/outputTranscription/text")
                    .and_then(Value::as_str)
                {
                    out_text.push_str(tr);
                }
                if let Some(parts) = sc.pointer("/modelTurn/parts").and_then(Value::as_array) {
                    for part in parts {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            out_text.push_str(t);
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
                                if let Ok(bytes) =
                                    base64::engine::general_purpose::STANDARD.decode(b64)
                                {
                                    out_audio_bytes.extend_from_slice(&bytes);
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

        let _ = ws.close(None).await;

        let audio = if !out_audio_bytes.is_empty() {
            Some(AgentAudio {
                pcm: pcm16le_to_samples(&out_audio_bytes),
                sample_rate: out_sample_rate,
            })
        } else {
            None
        };

        Ok(AgentResponse {
            text: out_text.trim().to_owned(),
            audio,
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
        self.record_turn("[голос]", &resp.text).await;
        Ok(resp)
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
                    .and_then(|r| r.get("audioStreamEnd"))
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
        let agent = GeminiLiveAgent::new("gemini", cfg, &secrets);
        let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
        let ctx = AgentTurnContext {
            executor: make_executor(),
            caller: CallerIdentity::Agent("gemini".into()),
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            notifications: notify_tx,
            speak: true,
        };

        let resp = agent.send_audio(&ctx, &[10i16; 160]).await.unwrap();
        assert_eq!(resp.text, "Готово, громкость 55 процентов.");
        let audio = resp.audio.expect("audio");
        assert_eq!(audio.sample_rate, 24_000);
        assert_eq!(audio.pcm, vec![42, -42, 84, -84]);
    }
}

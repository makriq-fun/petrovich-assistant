//! Языковая модель: OpenAI-совместимый `/chat/completions` с потоковым
//! разбором SSE и вызовом инструментов.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{bail, Result};
use bytes::Bytes;
use futures_util::StreamExt;
use petrovich_core::chat::{ChatMessage, FunctionCall, LlmEvent, ToolCall, ToolDefinition};
use petrovich_core::config::LlmConfig;
use petrovich_core::{ApiKeys, Secrets};
use reqwest::Response;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::http::{
    backoff, endpoint, is_key_error, read_limited, read_prefix, redact, retry_after, SseDecoder,
};

#[derive(Clone)]
struct LlmEndpoint {
    http: reqwest::Client,
    url: String,
    models: Vec<String>,
    keys: ApiKeys,
}

#[derive(Clone)]
pub struct OpenAiLlm {
    endpoints: Vec<LlmEndpoint>,
    temperature: f32,
    max_tokens: u32,
    retries: u8,
    stream: bool,
    timeout: Duration,
}

impl OpenAiLlm {
    pub fn new(cfg: &LlmConfig, secrets: &Secrets) -> Result<Self> {
        let mut models = Vec::with_capacity(1 + cfg.fallback_models.len());
        for model in std::iter::once(&cfg.model).chain(&cfg.fallback_models) {
            let model = model.trim();
            if !model.is_empty() && !models.iter().any(|m| m == model) {
                models.push(model.to_owned());
            }
        }
        if models.is_empty() {
            bail!("LLM: не задана модель");
        }
        let keys = ApiKeys::from_secrets(secrets, &cfg.api_key_env, &cfg.api_key_envs);
        let mut endpoints = Vec::with_capacity(1 + cfg.fallbacks.len());
        endpoints.push(LlmEndpoint {
            http: crate::http::client_with_ca_proxy(cfg.tls_ca_file.as_deref(), &cfg.proxy)?,
            url: endpoint(&cfg.base_url, "/chat/completions"),
            models,
            keys,
        });
        for fb in &cfg.fallbacks {
            let model = fb.model.trim();
            if model.is_empty() {
                continue;
            }
            let proxy = if fb.proxy.trim().is_empty() {
                cfg.proxy.as_str()
            } else {
                fb.proxy.as_str()
            };
            let fb_keys = ApiKeys::from_secrets(secrets, &fb.api_key_env, &fb.api_key_envs);
            endpoints.push(LlmEndpoint {
                http: crate::http::client_with_ca_proxy(fb.tls_ca_file.as_deref(), proxy)?,
                url: endpoint(&fb.base_url, "/chat/completions"),
                models: vec![model.to_owned()],
                keys: fb_keys,
            });
        }
        Ok(Self {
            endpoints,
            temperature: cfg.temperature,
            max_tokens: cfg.max_tokens,
            retries: cfg.retries,
            stream: cfg.stream,
            timeout: Duration::from_millis(cfg.timeout_ms),
        })
    }

    fn body(&self, model: &str, messages: &[ChatMessage], tools: &[ToolDefinition]) -> Value {
        let mut body = json!({
            "model": model,
            "messages": messages,
            "temperature": self.temperature,
            "max_tokens": self.max_tokens,
            "stream": self.stream,
        });
        if !tools.is_empty() {
            body["tools"] = serde_json::to_value(tools).unwrap_or(Value::Null);
            body["tool_choice"] = json!("auto");
        }
        body
    }

    async fn send(&self, messages: &[ChatMessage], tools: &[ToolDefinition]) -> Result<Response> {
        let mut last: Option<anyhow::Error> = None;
        'endpoints: for (ep_idx, ep) in self.endpoints.iter().enumerate() {
            let has_next_ep = ep_idx + 1 < self.endpoints.len();
            for (model_idx, model) in ep.models.iter().enumerate() {
                let has_next_model = model_idx + 1 < ep.models.len();
                let mut attempt_keys = ep.keys.attempt_iter();
                let mut transient_attempt = 0u8;
                loop {
                    let mut retry_hint = None;
                    let body = self.body(model, messages, tools);
                    let mut req = ep.http.post(&ep.url).json(&body);
                    if let Some(key) = attempt_keys.next_key() {
                        req = req.bearer_auth(key);
                    }
                    let result = tokio::time::timeout(self.timeout, req.send()).await;
                    match result {
                        Ok(Ok(resp)) if resp.status().is_success() => {
                            if ep_idx > 0 {
                                tracing::info!(
                                    "LLM: ответ от резервного провайдера {} ({model})",
                                    ep.url
                                );
                            } else if model_idx > 0 {
                                tracing::info!("LLM: ответ от резервной модели {model}");
                            }
                            return Ok(resp);
                        }
                        Ok(Ok(resp)) => {
                            let wait = retry_after(&resp);
                            let status = resp.status();
                            let text = read_prefix(resp, 64 * 1024).await;
                            retry_hint = wait;
                            let transient = status == reqwest::StatusCode::TOO_MANY_REQUESTS
                                || status.is_server_error();
                            let switch_model = status == reqwest::StatusCode::TOO_MANY_REQUESTS
                                || status == reqwest::StatusCode::NOT_FOUND
                                || is_tool_schema_failure(status, &text);
                            let auth_err = status == reqwest::StatusCode::UNAUTHORIZED
                                || status == reqwest::StatusCode::FORBIDDEN;
                            let err = anyhow::anyhow!("LLM: {model}: HTTP {status}: {text}");
                            if is_key_error(status) && attempt_keys.has_untried() {
                                tracing::warn!(
                                    "LLM: {model}: {}; пробую следующий ключ",
                                    short_reason(status, &text)
                                );
                                continue;
                            } else if auth_err && has_next_ep {
                                tracing::warn!(
                                    "LLM: endpoint {}: {}; переключаюсь на резервный endpoint",
                                    ep.url,
                                    short_reason(status, &text),
                                );
                                last = Some(err);
                                continue 'endpoints;
                            } else if switch_model && (has_next_model || has_next_ep) {
                                tracing::warn!(
                                    "LLM: модель {model}: {}; переключаюсь на резерв",
                                    short_reason(status, &text),
                                );
                                last = Some(err);
                                break;
                            } else if !transient || transient_attempt == self.retries {
                                if transient && (has_next_model || has_next_ep) {
                                    last = Some(err);
                                    break;
                                }
                                return Err(err);
                            }
                        }
                        Ok(Err(e)) if transient_attempt == self.retries => {
                            last = Some(anyhow::Error::from(e).context("LLM: запрос"));
                            continue 'endpoints;
                        }
                        Ok(Err(_)) => {}
                        Err(_) if transient_attempt == self.retries => {
                            last = Some(anyhow::anyhow!(
                                "LLM: {model}: тайм-аут {} мс",
                                self.timeout.as_millis()
                            ));
                            break;
                        }
                        Err(_) => {}
                    }
                    transient_attempt += 1;
                    tracing::warn!("LLM: {model}: повтор {transient_attempt}/{}", self.retries);
                    tokio::time::sleep(
                        retry_hint.unwrap_or_else(|| backoff(transient_attempt.saturating_sub(1))),
                    )
                    .await;
                }
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("LLM: нет ответа")))
    }

    /// Отправляет запрос и возвращает поток событий. Сетевые ошибки до
    /// получения ответа возвращаются сразу; ошибки посреди потока приходят
    /// событием [`LlmEvent::Error`].
    pub async fn chat_stream(
        &self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinition>,
    ) -> Result<mpsc::Receiver<LlmEvent>> {
        let resp = self.send(&messages, &tools).await?;
        let stream_mode = self.stream;
        let idle = self.timeout;
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(async move {
            let receiver = tx.clone();
            tokio::select! {
                _ = receiver.closed() => {}
                _ = async move {
                    if stream_mode {
                        parse_sse(resp, tx, idle).await;
                    } else {
                        parse_full(resp, tx, idle).await;
                    }
                } => {}
            }
        });
        Ok(rx)
    }
}

/// Ошибка схемы вызова инструмента: модель сгенерировала неразбираемый
/// `tool_call`. Это свойство конкретной модели, поэтому есть смысл взять
/// следующую из списка.
fn is_tool_schema_failure(status: reqwest::StatusCode, text: &str) -> bool {
    status == reqwest::StatusCode::BAD_REQUEST
        && (text.contains("tool_use_failed") || text.contains("did not match schema"))
}

/// Короткая причина для журнала: полный JSON с `failed_generation` бывает
/// на килобайты и не должен повторяться в каждой строке.
fn short_reason(status: reqwest::StatusCode, text: &str) -> String {
    let message = serde_json::from_str::<Value>(text).ok().and_then(|v| {
        v.pointer("/error/message")
            .or_else(|| v.get("message"))
            .or_else(|| v.get("error"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    match message {
        Some(m) => m.chars().take(180).collect(),
        None => format!(
            "HTTP {status}: {}",
            text.chars().take(180).collect::<String>()
        ),
    }
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

async fn parse_sse(resp: Response, tx: mpsc::Sender<LlmEvent>, idle: Duration) {
    let mut sse = SseDecoder::new();
    let mut calls: BTreeMap<i64, PartialCall> = BTreeMap::new();
    let mut finish = None;
    let mut usage = None;
    let mut done = false;
    let mut bad_frames = 0u8;
    let mut stream = resp.bytes_stream();
    loop {
        // Тайм-аут на каждое чтение, а не на весь поток: длинный, но живой
        // ответ не обрывается, а зависший сервер не держит ход минутами.
        let next = tokio::select! {
            _ = tx.closed() => return,
            next = tokio::time::timeout(idle, stream.next()) => next,
        };
        let item = match next {
            Ok(Some(item)) => item,
            Ok(None) => break,
            Err(_) => {
                let _ = tx
                    .send(LlmEvent::Error(format!(
                        "LLM: поток молчит дольше {} мс",
                        idle.as_millis()
                    )))
                    .await;
                return;
            }
        };
        let chunk: Bytes = match item {
            Ok(b) => b,
            Err(e) => {
                let _ = tx
                    .send(LlmEvent::Error(format!("LLM: обрыв потока: {e}")))
                    .await;
                return;
            }
        };
        for data in sse.push(&chunk) {
            if data.trim() == "[DONE]" {
                done = true;
                break;
            }
            let v: Value = match serde_json::from_str(&data) {
                Ok(v) => v,
                Err(e) => {
                    // Шлюзы иногда вставляют служебные кадры, которые не
                    // являются JSON. Один такой кадр не должен убивать уже
                    // почти готовый ответ, но поток из мусора — должен.
                    bad_frames = bad_frames.saturating_add(1);
                    tracing::warn!("LLM: пропускаю кадр SSE: {e}");
                    if bad_frames >= 3 {
                        let _ = tx
                            .send(LlmEvent::Error(
                                "LLM: поток не соответствует формату SSE".into(),
                            ))
                            .await;
                        return;
                    }
                    continue;
                }
            };
            bad_frames = 0;
            if let Some(err) = v.get("error") {
                let _ = tx
                    .send(LlmEvent::Error(format!(
                        "LLM: {}",
                        redact(&err.to_string())
                    )))
                    .await;
                return;
            }
            if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
                usage = Some(u.clone());
            }
            let Some(choice) = v.get("choices").and_then(|c| c.get(0)) else {
                continue;
            };
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                finish = Some(reason.to_owned());
            }
            let Some(delta) = choice.get("delta") else {
                continue;
            };
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                if !text.is_empty() && tx.send(LlmEvent::TextDelta(text.to_owned())).await.is_err()
                {
                    return;
                }
            }
            if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let idx = tc.get("index").and_then(Value::as_i64).unwrap_or(0);
                    let slot = calls.entry(idx).or_default();
                    if let Some(id) = tc.get("id").and_then(Value::as_str) {
                        slot.id = id.to_owned();
                    }
                    if let Some(f) = tc.get("function") {
                        if let Some(n) = f.get("name").and_then(Value::as_str) {
                            slot.name.push_str(n);
                        }
                        if let Some(a) = f.get("arguments").and_then(Value::as_str) {
                            slot.arguments.push_str(a);
                        }
                    }
                }
            }
        }
        if done {
            break;
        }
    }
    if !done && finish.is_none() {
        let _ = tx
            .send(LlmEvent::Error(
                "LLM: поток завершился до конца ответа".into(),
            ))
            .await;
        return;
    }
    if !calls.is_empty() {
        let calls: Vec<ToolCall> = calls
            .into_iter()
            .filter(|(_, c)| !c.name.is_empty())
            .map(|(idx, c)| ToolCall {
                id: if c.id.is_empty() {
                    format!("call_{idx}_{}", c.name)
                } else {
                    c.id
                },
                kind: "function".into(),
                function: FunctionCall {
                    name: c.name,
                    arguments: if c.arguments.is_empty() {
                        "{}".into()
                    } else {
                        c.arguments
                    },
                },
            })
            .collect();
        if !calls.is_empty() && tx.send(LlmEvent::ToolCalls(calls)).await.is_err() {
            return;
        }
    }
    let _ = tx
        .send(LlmEvent::Done {
            finish_reason: finish,
            usage,
        })
        .await;
}

async fn parse_full(resp: Response, tx: mpsc::Sender<LlmEvent>, idle: Duration) {
    let text = match tokio::time::timeout(idle, read_limited(resp, 4 * 1024 * 1024)).await {
        Ok(Ok(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
        Ok(Err(e)) => {
            let _ = tx.send(LlmEvent::Error(format!("LLM: чтение: {e}"))).await;
            return;
        }
        Err(_) => {
            let _ = tx
                .send(LlmEvent::Error(format!(
                    "LLM: ответ не получен за {} мс",
                    idle.as_millis()
                )))
                .await;
            return;
        }
    };
    let v: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            let _ = tx
                .send(LlmEvent::Error(format!(
                    "LLM: не JSON: {e}: {}",
                    redact(&text)
                )))
                .await;
            return;
        }
    };
    if let Some(err) = v.get("error") {
        let _ = tx
            .send(LlmEvent::Error(format!(
                "LLM: {}",
                redact(&err.to_string())
            )))
            .await;
        return;
    }
    let choice = v.get("choices").and_then(|c| c.get(0));
    let message = choice.and_then(|c| c.get("message"));
    if let Some(text) = message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
    {
        if !text.is_empty() && tx.send(LlmEvent::TextDelta(text.to_owned())).await.is_err() {
            return;
        }
    }
    if let Some(tcs) = message
        .and_then(|m| m.get("tool_calls"))
        .and_then(Value::as_array)
    {
        let calls: Vec<ToolCall> = tcs
            .iter()
            .enumerate()
            .filter_map(|(i, tc)| {
                let f = tc.get("function")?;
                let name = f.get("name")?.as_str()?.to_owned();
                let id = tc
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("call_{i}_{name}"));
                Some(ToolCall {
                    id,
                    kind: "function".into(),
                    function: FunctionCall {
                        name,
                        arguments: f
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("{}")
                            .to_owned(),
                    },
                })
            })
            .collect();
        if !calls.is_empty() && tx.send(LlmEvent::ToolCalls(calls)).await.is_err() {
            return;
        }
    }
    let _ = tx
        .send(LlmEvent::Done {
            finish_reason: choice
                .and_then(|c| c.get("finish_reason"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            usage: v.get("usage").filter(|u| !u.is_null()).cloned(),
        })
        .await;
}

/// Достаёт из ошибки Groq (`tool_use_failed`) сгенерированный вызов
/// инструмента и приводит его к схеме, которую принимает реестр. Модель
/// иногда пишет `music.play`, `youtube.search` или `web_find`; это не
/// повод терять ход диалога. Возвращает `None`, если ошибка не про
/// вызов инструмента или имя не входит в `allowed`.
pub fn repair_failed_tool_call(error: &str, allowed: &[ToolDefinition]) -> Option<ToolCall> {
    if allowed.is_empty()
        || (!error.contains("tool_use_failed") && !error.contains("did not match schema"))
    {
        return None;
    }
    let start = error.find('{')?;
    let body: Value = serde_json::from_str(error[start..].trim()).ok()?;
    let generated = body
        .pointer("/error/failed_generation")
        .or_else(|| body.get("failed_generation"))?;
    let generated: Value = match generated {
        Value::String(s) => serde_json::from_str(s).ok()?,
        v => v.clone(),
    };
    let raw_name = generated.get("name")?.as_str()?;
    let raw_args = generated
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let (name, args) = normalize_tool_call(raw_name, raw_args)?;
    if !allowed.iter().any(|t| t.function.name == name) {
        return None;
    }
    Some(ToolCall {
        id: format!("repair_{name}"),
        kind: "function".into(),
        function: FunctionCall {
            name,
            arguments: args.to_string(),
        },
    })
}

/// Приводит имя и аргументы к точной схеме инструмента. Поддерживаются
/// только известные синонимы, чтобы ошибка модели не превратилась в
/// неожиданное действие.
fn normalize_tool_call(raw_name: &str, raw_args: Value) -> Option<(String, Value)> {
    let args = match raw_args {
        Value::String(s) => serde_json::from_str(&s).ok()?,
        v => v,
    };
    let mut map = args.as_object()?.clone();
    let (base, suffix) = raw_name.split_once('.').unwrap_or((raw_name, ""));
    let name = match base {
        "spotify" | "music" => "music",
        "youtube" => "youtube",
        "web_find" => "web_search",
        _ => base,
    };
    if name == "web_search" && !map.contains_key("query") {
        for key in ["pattern", "q", "text", "search"] {
            if let Some(v) = map.remove(key) {
                map.insert("query".into(), v);
                break;
            }
        }
    }
    if (name == "music" || name == "youtube") && !map.contains_key("action") {
        let action = if !suffix.is_empty() {
            suffix
        } else if name == "music" {
            "play"
        } else {
            "search"
        };
        map.insert("action".into(), json!(action));
    }
    Some((name.to_owned(), Value::Object(map)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{secrets_with, serve_once, serve_sequence, serve_sequence_captured};

    fn cfg(url: &str, stream: bool) -> LlmConfig {
        LlmConfig {
            base_url: url.into(),
            stream,
            timeout_ms: 5000,
            retries: 0,
            ..LlmConfig::default()
        }
    }

    fn tool_defs() -> Vec<ToolDefinition> {
        vec![
            ToolDefinition::new("music", "", json!({})),
            ToolDefinition::new("youtube", "", json!({})),
            ToolDefinition::new("web_search", "", json!({})),
        ]
    }

    #[test]
    fn repairs_music_and_youtube_tool_names() {
        let error = r#"LLM: gpt: HTTP 400 Bad Request: {"error":{"code":"tool_use_failed","failed_generation":"{\"name\": \"music.play\", \"arguments\": {\"query\":\"Битые огурцы\"}}"}}"#;
        let call = repair_failed_tool_call(error, &tool_defs()).expect("music.play");
        assert_eq!(call.function.name, "music");
        let args: Value = serde_json::from_str(&call.function.arguments).unwrap();
        assert_eq!(args["action"], "play");
        assert_eq!(args["query"], "Битые огурцы");

        let error = r#"LLM: gpt: HTTP 400 Bad Request: {"error":{"code":"tool_use_failed","failed_generation":"{\"name\": \"youtube.search\", \"arguments\": {\"query\":\"подкаст\",\"limit\":5}}"}}"#;
        let call = repair_failed_tool_call(error, &tool_defs()).expect("youtube.search");
        assert_eq!(call.function.name, "youtube");
        let args: Value = serde_json::from_str(&call.function.arguments).unwrap();
        assert_eq!(args["action"], "search");
        assert_eq!(args["limit"], 5);
    }

    #[test]
    fn repairs_web_find_without_executing_unknown_tool() {
        let error = r#"LLM: gpt: HTTP 400 Bad Request: {"error":{"code":"tool_use_failed","failed_generation":"{\"name\": \"web_find\", \"arguments\": {\"pattern\":\"Тихорецк\"}}"}}"#;
        let call = repair_failed_tool_call(error, &tool_defs()).expect("web_find");
        assert_eq!(call.function.name, "web_search");
        let args: Value = serde_json::from_str(&call.function.arguments).unwrap();
        assert_eq!(args["query"], "Тихорецк");

        assert!(repair_failed_tool_call(
            r#"{"error":{"code":"tool_use_failed","failed_generation":"{\"name\":\"run_code\",\"arguments\":{}}"}}"#,
            &tool_defs()
        )
        .is_none());
    }

    async fn collect(mut rx: mpsc::Receiver<LlmEvent>) -> (String, Vec<ToolCall>, Option<String>) {
        let mut text = String::new();
        let mut calls = Vec::new();
        let mut err = None;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmEvent::TextDelta(t) => text.push_str(&t),
                LlmEvent::ToolCalls(c) => calls = c,
                LlmEvent::Done { .. } => {}
                LlmEvent::Error(e) => err = Some(e),
            }
        }
        (text, calls, err)
    }

    #[tokio::test]
    async fn streams_text() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"При\"}}]}\n\n\
                    data: {\"choices\":[{\"delta\":{\"content\":\"вет\"}}]}\n\n\
                    data: [DONE]\n\n";
        let (url, handle) = serve_once(200, "text/event-stream", body).await;
        let llm = OpenAiLlm::new(&cfg(&url, true), &Secrets::default()).unwrap();
        let rx = llm
            .chat_stream(vec![ChatMessage::user("hi")], vec![])
            .await
            .unwrap();
        let (text, calls, err) = collect(rx).await;
        assert_eq!(text, "Привет");
        assert!(calls.is_empty());
        assert_eq!(err, None);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn truncated_stream_does_not_dispatch_partial_tool_calls() {
        let body = concat!(
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"timer"}}]}}]}"#,
            "\n\n"
        );
        let (url, handle) = serve_once(200, "text/event-stream", body).await;
        let llm = OpenAiLlm::new(&cfg(&url, true), &Secrets::default()).unwrap();
        let rx = llm
            .chat_stream(vec![ChatMessage::user("timer")], vec![])
            .await
            .unwrap();
        let (_, calls, err) = collect(rx).await;
        assert!(calls.is_empty());
        assert!(err.unwrap().contains("до конца ответа"));
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn accumulates_tool_call_arguments() {
        let body = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"timer\",\"arguments\":\"{\\\"sec\"}}]}}]}\n\n\
                    data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"onds\\\":5}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n\
                    data: [DONE]\n\n";
        let (url, handle) = serve_once(200, "text/event-stream", body).await;
        let llm = OpenAiLlm::new(&cfg(&url, true), &Secrets::default()).unwrap();
        let rx = llm
            .chat_stream(vec![ChatMessage::user("timer")], vec![])
            .await
            .unwrap();
        let (text, calls, err) = collect(rx).await;
        assert!(text.is_empty());
        assert_eq!(err, None);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "c1");
        assert_eq!(calls[0].function.name, "timer");
        assert_eq!(calls[0].function.arguments, "{\"seconds\":5}");
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn parses_non_stream_response() {
        let body = r#"{"choices":[{"message":{"content":"ответ"},"finish_reason":"stop"}],"usage":{"total_tokens":3}}"#;
        let (url, handle) = serve_once(200, "application/json", body).await;
        let llm = OpenAiLlm::new(&cfg(&url, false), &Secrets::default()).unwrap();
        let rx = llm
            .chat_stream(vec![ChatMessage::user("hi")], vec![])
            .await
            .unwrap();
        let (text, calls, err) = collect(rx).await;
        assert_eq!(text, "ответ");
        assert!(calls.is_empty());
        assert_eq!(err, None);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn http_error_is_returned_before_stream() {
        let (url, handle) = serve_once(401, "application/json", r#"{"error":"no key"}"#).await;
        let llm = OpenAiLlm::new(&cfg(&url, true), &Secrets::default()).unwrap();
        let e = llm.chat_stream(vec![ChatMessage::user("hi")], vec![]).await;
        assert!(e.is_err());
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn switches_to_fallback_model_on_rate_limit() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"резерв\"}}]}\n\n\
                   data: [DONE]\n\n";
        let (url, handle) = serve_sequence(vec![
            (
                429,
                "application/json".into(),
                br#"{"error":{"message":"tokens per day","code":"rate_limit_exceeded"}}"#.to_vec(),
            ),
            (200, "text/event-stream".into(), sse.as_bytes().to_vec()),
        ])
        .await;
        let mut config = cfg(&url, true);
        config.model = "primary".into();
        config.fallback_models = vec!["backup".into()];
        let llm = OpenAiLlm::new(&config, &Secrets::default()).unwrap();
        let rx = llm
            .chat_stream(vec![ChatMessage::user("hi")], vec![])
            .await
            .unwrap();
        let (text, calls, err) = collect(rx).await;
        assert_eq!(text, "резерв");
        assert!(calls.is_empty());
        assert_eq!(err, None);
        let requests = handle.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["model"], "primary");
        assert_eq!(requests[1]["model"], "backup");
    }

    #[tokio::test]
    async fn retries_with_next_key_before_model_fallback() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"второй ключ\"}}]}\n\n\
                   data: [DONE]\n\n";
        let (url, handle) = serve_sequence_captured(vec![
            (
                429,
                "application/json".into(),
                br#"{"error":{"message":"tokens per day","code":"rate_limit_exceeded"}}"#.to_vec(),
            ),
            (200, "text/event-stream".into(), sse.as_bytes().to_vec()),
        ])
        .await;
        let mut config = cfg(&url, true);
        config.model = "primary".into();
        config.retries = 0;
        config.api_key_env = "KEY1".into();
        config.api_key_envs = vec!["KEY2".into()];
        let secrets = secrets_with(&[("KEY1", "one"), ("KEY2", "two")]);
        let llm = OpenAiLlm::new(&config, &secrets).unwrap();
        let rx = llm
            .chat_stream(vec![ChatMessage::user("hi")], vec![])
            .await
            .unwrap();
        let (text, calls, err) = collect(rx).await;
        assert_eq!(text, "второй ключ");
        assert!(calls.is_empty());
        assert_eq!(err, None);
        let requests = handle.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].auth.as_deref(), Some("Bearer one"));
        assert_eq!(requests[1].auth.as_deref(), Some("Bearer two"));
        assert_eq!(requests[0].json.as_ref().unwrap()["model"], "primary");
        assert_eq!(requests[1].json.as_ref().unwrap()["model"], "primary");
    }

    #[tokio::test]
    async fn fallback_endpoint_rotates_keys_on_rate_limit() {
        let (primary_url, primary_handle) = serve_sequence_captured(vec![(
            429,
            "application/json".into(),
            br#"{"error":{"message":"primary limited"}}"#.to_vec(),
        )])
        .await;
        let body = r#"{"choices":[{"message":{"content":"резерв 2"},"finish_reason":"stop"}]}"#;
        let (fb_url, fb_handle) = serve_sequence_captured(vec![
            (
                429,
                "application/json".into(),
                br#"{"error":{"message":"fb key 1 limited"}}"#.to_vec(),
            ),
            (200, "application/json".into(), body.as_bytes().to_vec()),
        ])
        .await;
        let mut config = cfg(&primary_url, false);
        config.model = "primary".into();
        config.api_key_env = "P1".into();
        config.fallbacks = vec![petrovich_core::config::LlmFallbackConfig {
            base_url: fb_url,
            model: "backup".into(),
            api_key_env: "FB1".into(),
            api_key_envs: vec!["FB2".into()],
            tls_ca_file: None,
            proxy: String::new(),
        }];
        let secrets = secrets_with(&[("P1", "p-one"), ("FB1", "fb-one"), ("FB2", "fb-two")]);
        let llm = OpenAiLlm::new(&config, &secrets).unwrap();
        let rx = llm
            .chat_stream(vec![ChatMessage::user("hi")], vec![])
            .await
            .unwrap();
        let (text, _, err) = collect(rx).await;
        assert_eq!(text, "резерв 2");
        assert_eq!(err, None);
        let p_reqs = primary_handle.await.unwrap();
        assert_eq!(p_reqs.len(), 1);
        let fb_reqs = fb_handle.await.unwrap();
        assert_eq!(fb_reqs.len(), 2);
        assert_eq!(fb_reqs[0].auth.as_deref(), Some("Bearer fb-one"));
        assert_eq!(fb_reqs[1].auth.as_deref(), Some("Bearer fb-two"));
    }

    #[tokio::test]
    async fn switches_to_fallback_on_broken_tool_call() {
        let body = r#"{"choices":[{"message":{"content":"готово"},"finish_reason":"stop"}]}"#;
        let (url, handle) = serve_sequence(vec![
            (
                400,
                "application/json".into(),
                br#"{"error":{"message":"tool call validation failed","code":"tool_use_failed"}}"#
                    .to_vec(),
            ),
            (200, "application/json".into(), body.as_bytes().to_vec()),
        ])
        .await;
        let mut config = cfg(&url, false);
        config.model = "primary".into();
        config.fallback_models = vec!["backup".into()];
        let llm = OpenAiLlm::new(&config, &Secrets::default()).unwrap();
        let rx = llm
            .chat_stream(vec![ChatMessage::user("hi")], vec![])
            .await
            .unwrap();
        let (text, _, err) = collect(rx).await;
        assert_eq!(text, "готово");
        assert_eq!(err, None);
        let requests = handle.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1]["model"], "backup");
    }

    #[tokio::test]
    async fn auth_error_does_not_try_fallbacks() {
        let (url, handle) = serve_sequence(vec![(
            401,
            "application/json".into(),
            br#"{"error":"no key"}"#.to_vec(),
        )])
        .await;
        let mut config = cfg(&url, true);
        config.fallback_models = vec!["backup".into()];
        let llm = OpenAiLlm::new(&config, &Secrets::default()).unwrap();
        let e = llm.chat_stream(vec![ChatMessage::user("hi")], vec![]).await;
        assert!(e.is_err());
        let requests = handle.await.unwrap();
        assert_eq!(requests.len(), 1);
    }
}

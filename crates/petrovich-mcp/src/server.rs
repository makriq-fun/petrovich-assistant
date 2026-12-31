//! Встроенный MCP-сервер Станции (Streamable HTTP JSON-RPC 2.0).
//!
//! Предоставляет внешним агентам (облачным и локальным в LAN: Dot, Hermes,
//! OpenClaw, Claude, Codex и др.) доступ к инструментам и ресурсам Станции
//! через единый авторизованный шлюз [`AuthorizedToolExecutor`].
//!
//! Безопасность:
//! - выключен по умолчанию (`[mcp.server] enabled = false`);
//! - при привязке к внешнему интерфейсу (не loopback) требует токен в `secrets.env`;
//! - права ограничиваются [`petrovich_control::PermissionEngine`];
//! - администрирование ОС намеренно не экспортируется (для него есть отдельный Bridge).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use petrovich_control::{AuthorizedToolExecutor, CallerIdentity, PermissionDecision};
use petrovich_core::config::McpServerConfig;
use petrovich_core::Secrets;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::protocol::{
    CallToolResult, ImplementationInfo, InitializeResult, JsonRpcRequest, JsonRpcResponse,
    McpResource, McpTool, ResourceContents, ServerCapabilities, ERR_INTERNAL, ERR_INVALID_PARAMS,
    ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND, ERR_PARSE, PROTOCOL_VERSION, SUPPORTED_VERSIONS,
};

const MAX_HTTP_BYTES: usize = 256 * 1024;
const MAX_CONNECTIONS: usize = 24;
const READ_TIMEOUT: Duration = Duration::from_secs(15);

/// Мост от MCP-сервера к высокоуровневым функциям Станции (агенты, озвучка, статус).
#[async_trait]
pub trait StationBridge: Send + Sync {
    async fn status_json(&self) -> Result<Value>;
    async fn say(&self, text: String) -> Result<String>;
    async fn ask(&self, agent: Option<String>, text: String, speak: bool) -> Result<Value>;
    async fn agents_list(&self) -> Result<Value>;
    async fn agent_switch(&self, id: String) -> Result<String>;
    async fn agent_start_task(&self, agent: String, task: String) -> Result<Value>;
    async fn notify(&self, agent: Option<String>, text: String) -> Result<String>;
    async fn timers_json(&self) -> Result<Value>;
    async fn memory_json(&self) -> Result<Value>;
    async fn history_json(&self, agent: Option<String>) -> Result<Value>;
}

/// Ядро обработки MCP-запросов (не зависит от HTTP и легко тестируется напрямую).
#[derive(Clone)]
pub struct McpDispatcher {
    executor: AuthorizedToolExecutor,
    station: Option<Arc<dyn StationBridge>>,
    caller: CallerIdentity,
    expose_station_controls: bool,
}

impl McpDispatcher {
    pub fn new(
        executor: AuthorizedToolExecutor,
        station: Option<Arc<dyn StationBridge>>,
        client_id: impl Into<String>,
        expose_station_controls: bool,
    ) -> Self {
        Self {
            executor,
            station,
            caller: CallerIdentity::McpClient(client_id.into()),
            expose_station_controls,
        }
    }

    pub async fn handle_request(&self, req: JsonRpcRequest) -> Option<JsonRpcResponse> {
        if req.jsonrpc != "2.0" {
            return Some(JsonRpcResponse::err(
                req.id.unwrap_or(Value::Null),
                ERR_INVALID_REQUEST,
                "jsonrpc должен быть \"2.0\"",
            ));
        }
        if req.is_notification() {
            tracing::debug!("MCP notification: {}", req.method);
            return None;
        }
        let id = req.id.unwrap_or(Value::Null);
        let resp = match req.method.as_str() {
            "initialize" => self.handle_initialize(id, req.params),
            "ping" => JsonRpcResponse::ok(id, json!({})),
            "tools/list" => self.handle_tools_list(id),
            "tools/call" => self.handle_tools_call(id, req.params).await,
            "resources/list" => self.handle_resources_list(id),
            "resources/read" => self.handle_resources_read(id, req.params).await,
            "prompts/list" => JsonRpcResponse::ok(id, json!({ "prompts": [] })),
            other => JsonRpcResponse::err(
                id,
                ERR_METHOD_NOT_FOUND,
                format!("неизвестный метод MCP: {other}"),
            ),
        };
        Some(resp)
    }

    fn handle_initialize(&self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        let requested = params
            .as_ref()
            .and_then(|p| p.get("protocolVersion"))
            .and_then(Value::as_str);
        let version = requested
            .filter(|v| SUPPORTED_VERSIONS.contains(v))
            .unwrap_or(PROTOCOL_VERSION);
        let result = InitializeResult {
            protocol_version: version.to_owned(),
            capabilities: ServerCapabilities {
                tools: Some(json!({ "listChanged": true })),
                resources: Some(json!({ "subscribe": false, "listChanged": false })),
                prompts: Some(json!({})),
            },
            server_info: ImplementationInfo {
                name: "petrovich-station".into(),
                version: petrovich_core::VERSION.into(),
            },
            instructions: Some(
                "MCP-сервер Яндекс Станции Мини 2 (Петрович 2.0): управление музыкой, \
                 громкостью, таймерами, умным домом, агентами и уведомлениями."
                    .into(),
            ),
        };
        match serde_json::to_value(result) {
            Ok(v) => JsonRpcResponse::ok(id, v),
            Err(e) => JsonRpcResponse::err(id, ERR_INTERNAL, e.to_string()),
        }
    }

    fn station_control_tools(&self) -> Vec<McpTool> {
        if !self.expose_station_controls || self.station.is_none() {
            return Vec::new();
        }
        let candidates = vec![
            McpTool {
                name: "station_status".into(),
                description: Some(
                    "Текущее состояние Станции, активный агент, таймеры и режим.".into(),
                ),
                input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            },
            McpTool {
                name: "station_say".into(),
                description: Some("Озвучить произвольную фразу на динамике Станции.".into()),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "text": {"type": "string", "description": "Текст для озвучки"}
                    },
                    "required": ["text"],
                    "additionalProperties": false
                }),
            },
            McpTool {
                name: "station_ask".into(),
                description: Some(
                    "Отправить текстовый запрос активному или указанному агенту Станции.".into(),
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "text": {"type": "string", "description": "Текст запроса"},
                        "agent": {"type": "string", "description": "ID агента (необязательно)"},
                        "speak": {"type": "boolean", "description": "Озвучить ли ответ"}
                    },
                    "required": ["text"],
                    "additionalProperties": false
                }),
            },
            McpTool {
                name: "station_agents_list".into(),
                description: Some(
                    "Список настроенных агентов, их возможностей, цветов и статуса.".into(),
                ),
                input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            },
            McpTool {
                name: "station_agent_switch".into(),
                description: Some(
                    "Переключить активного собеседника на Станции по ID или имени.".into(),
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "agent": {"type": "string", "description": "ID или имя агента"}
                    },
                    "required": ["agent"],
                    "additionalProperties": false
                }),
            },
            McpTool {
                name: "station_agent_task".into(),
                description: Some(
                    "Запустить фоновую задачу у указанного агента с уведомлением по завершении."
                        .into(),
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "agent": {"type": "string", "description": "ID агента"},
                        "task": {"type": "string", "description": "Описание поручения"}
                    },
                    "required": ["agent", "task"],
                    "additionalProperties": false
                }),
            },
            McpTool {
                name: "station_notify".into(),
                description: Some(
                    "Поставить инициативное голосовое уведомление от агента в очередь озвучки."
                        .into(),
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "text": {"type": "string", "description": "Текст уведомления"},
                        "agent": {"type": "string", "description": "Имя или ID отправителя"}
                    },
                    "required": ["text"],
                    "additionalProperties": false
                }),
            },
        ];
        candidates
            .into_iter()
            .filter(|t| {
                !matches!(
                    self.executor.check_permission(&self.caller, &t.name, true),
                    PermissionDecision::Deny(_)
                )
            })
            .collect()
    }

    fn handle_tools_list(&self, id: Value) -> JsonRpcResponse {
        let mut tools: Vec<McpTool> = self
            .executor
            .definitions_for(&self.caller)
            .into_iter()
            .map(|d| McpTool {
                name: d.function.name,
                description: Some(d.function.description),
                input_schema: d.function.parameters,
            })
            .collect();
        tools.extend(self.station_control_tools());
        JsonRpcResponse::ok(id, json!({ "tools": tools }))
    }

    async fn handle_tools_call(&self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        let Some(params) = params else {
            return JsonRpcResponse::err(id, ERR_INVALID_PARAMS, "отсутствуют params");
        };
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return JsonRpcResponse::err(id, ERR_INVALID_PARAMS, "отсутствует поле name");
        };
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        // Признак подтверждения от самого клиента никогда не принимаем:
        // подтверждение может исходить только от владельца Станции.
        let confirmed = false;

        if name.starts_with("station_") && self.expose_station_controls {
            if let Some(station) = &self.station {
                return match self
                    .executor
                    .check_permission(&self.caller, name, confirmed)
                {
                    PermissionDecision::Allow => {
                        let call_res = self.call_station_tool(station, name, &args).await;
                        JsonRpcResponse::ok(
                            id,
                            serde_json::to_value(call_res).unwrap_or_else(|_| json!({})),
                        )
                    }
                    PermissionDecision::Deny(reason)
                    | PermissionDecision::RequireConfirmation(reason) => JsonRpcResponse::ok(
                        id,
                        serde_json::to_value(CallToolResult::error(reason))
                            .unwrap_or_else(|_| json!({})),
                    ),
                };
            }
        }

        let args_json = args.to_string();
        let result = match self
            .executor
            .execute(&self.caller, name, &args_json, confirmed)
            .await
        {
            Ok(out) => CallToolResult::text(out.content),
            Err(e) => CallToolResult::error(format!("{e:#}")),
        };
        JsonRpcResponse::ok(
            id,
            serde_json::to_value(result).unwrap_or_else(|_| json!({})),
        )
    }

    async fn call_station_tool(
        &self,
        station: &Arc<dyn StationBridge>,
        name: &str,
        args: &Value,
    ) -> CallToolResult {
        let res: Result<String> = match name {
            "station_status" => station.status_json().await.map(|v| v.to_string()),
            "station_say" => match args.get("text").and_then(Value::as_str) {
                Some(text) if !text.trim().is_empty() => station.say(text.trim().to_owned()).await,
                _ => Err(anyhow::anyhow!("параметр text обязателен")),
            },
            "station_ask" => match args.get("text").and_then(Value::as_str) {
                Some(text) if !text.trim().is_empty() => {
                    let agent = args.get("agent").and_then(Value::as_str).map(str::to_owned);
                    let speak = args.get("speak").and_then(Value::as_bool).unwrap_or(false);
                    station
                        .ask(agent, text.trim().to_owned(), speak)
                        .await
                        .map(|v| v.to_string())
                }
                _ => Err(anyhow::anyhow!("параметр text обязателен")),
            },
            "station_agents_list" => station.agents_list().await.map(|v| v.to_string()),
            "station_agent_switch" => match args.get("agent").and_then(Value::as_str) {
                Some(agent) if !agent.trim().is_empty() => {
                    station.agent_switch(agent.trim().to_owned()).await
                }
                _ => Err(anyhow::anyhow!("параметр agent обязателен")),
            },
            "station_agent_task" => {
                let agent = args.get("agent").and_then(Value::as_str).unwrap_or("");
                let task = args.get("task").and_then(Value::as_str).unwrap_or("");
                if agent.trim().is_empty() || task.trim().is_empty() {
                    Err(anyhow::anyhow!("параметры agent и task обязательны"))
                } else {
                    station
                        .agent_start_task(agent.trim().to_owned(), task.trim().to_owned())
                        .await
                        .map(|v| v.to_string())
                }
            }
            "station_notify" => match args.get("text").and_then(Value::as_str) {
                Some(text) if !text.trim().is_empty() => {
                    let agent = args.get("agent").and_then(Value::as_str).map(str::to_owned);
                    station.notify(agent, text.trim().to_owned()).await
                }
                _ => Err(anyhow::anyhow!("параметр text обязателен")),
            },
            _ => Err(anyhow::anyhow!(
                "неизвестный управляющий инструмент: {name}"
            )),
        };
        match res {
            Ok(text) => CallToolResult::text(text),
            Err(e) => CallToolResult::error(format!("{e:#}")),
        }
    }

    fn handle_resources_list(&self, id: Value) -> JsonRpcResponse {
        let mut resources = Vec::new();
        if self.station.is_some() {
            resources.extend([
                McpResource {
                    uri: "station://status".into(),
                    name: "Статус Станции".into(),
                    description: Some(
                        "Текущее состояние, активный агент, таймеры и метрики".into(),
                    ),
                    mime_type: Some("application/json".into()),
                },
                McpResource {
                    uri: "station://agents".into(),
                    name: "Агенты".into(),
                    description: Some("Список агентов, их статусы и фоновые задачи".into()),
                    mime_type: Some("application/json".into()),
                },
                McpResource {
                    uri: "station://timers".into(),
                    name: "Таймеры и будильники".into(),
                    description: Some("Активные таймеры и будильники колонки".into()),
                    mime_type: Some("application/json".into()),
                },
                McpResource {
                    uri: "station://memory".into(),
                    name: "Память".into(),
                    description: Some("Закреплённые и обычные факты долговременной памяти".into()),
                    mime_type: Some("application/json".into()),
                },
                McpResource {
                    uri: "station://history".into(),
                    name: "История диалога".into(),
                    description: Some("Последние реплики активного агента".into()),
                    mime_type: Some("application/json".into()),
                },
            ]);
        }
        JsonRpcResponse::ok(id, json!({ "resources": resources }))
    }

    async fn handle_resources_read(&self, id: Value, params: Option<Value>) -> JsonRpcResponse {
        let Some(uri) = params
            .as_ref()
            .and_then(|p| p.get("uri"))
            .and_then(Value::as_str)
        else {
            return JsonRpcResponse::err(id, ERR_INVALID_PARAMS, "отсутствует uri");
        };
        let Some(station) = &self.station else {
            return JsonRpcResponse::err(id, ERR_INTERNAL, "мост Станции недоступен");
        };
        let permission_tool = match uri {
            "station://status" => "station_status",
            "station://timers" => "station_timers",
            "station://agents" => "station_agents_list",
            "station://memory" => "station_memory",
            "station://history" => "station_history",
            _ => {
                return JsonRpcResponse::err(
                    id,
                    ERR_INVALID_PARAMS,
                    format!("неизвестный URI: {uri}"),
                )
            }
        };
        match self
            .executor
            .check_permission(&self.caller, permission_tool, false)
        {
            PermissionDecision::Allow => {}
            PermissionDecision::Deny(reason) | PermissionDecision::RequireConfirmation(reason) => {
                return JsonRpcResponse::err(id, ERR_INTERNAL, reason);
            }
        }

        let val = match uri {
            "station://status" => station.status_json().await,
            "station://agents" => station.agents_list().await,
            "station://timers" => station.timers_json().await,
            "station://memory" => station.memory_json().await,
            "station://history" => station.history_json(None).await,
            _ => unreachable!(),
        };
        match val {
            Ok(data) => JsonRpcResponse::ok(
                id,
                json!({
                    "contents": [ResourceContents {
                        uri: uri.to_owned(),
                        mime_type: Some("application/json".into()),
                        text: data.to_string(),
                    }]
                }),
            ),
            Err(e) => JsonRpcResponse::err(id, ERR_INTERNAL, format!("{e:#}")),
        }
    }
}

pub struct McpServerGuard {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl McpServerGuard {
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for McpServerGuard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Запускает Streamable HTTP MCP-сервер на адресе из `[mcp.server]`.
pub async fn start_http_server(
    cfg: &McpServerConfig,
    secrets: &Secrets,
    dispatcher: McpDispatcher,
) -> Result<McpServerGuard> {
    let addr: SocketAddr = cfg
        .bind
        .trim()
        .parse()
        .with_context(|| format!("mcp.server.bind: неверный адрес {}", cfg.bind))?;
    let token = secrets
        .get(&cfg.token_env)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    if !addr.ip().is_loopback() && token.is_none() {
        bail!(
            "mcp.server.bind={addr} слушает внешний интерфейс, но {} не задан в secrets.env",
            cfg.token_env
        );
    }
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("mcp.server: bind {addr}"))?;
    let local_addr = listener.local_addr()?;
    tracing::info!("MCP-сервер: http://{local_addr}/mcp");
    let task = tokio::spawn(serve(listener, token, Arc::new(dispatcher)));
    Ok(McpServerGuard {
        addr: local_addr,
        task,
    })
}

async fn serve(listener: TcpListener, token: Option<String>, dispatcher: Arc<McpDispatcher>) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                tracing::warn!("MCP-сервер accept: {e}");
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            tokio::spawn(async move {
                let mut stream = stream;
                let _ = write_http(
                    &mut stream,
                    503,
                    "application/json; charset=utf-8",
                    None,
                    br#"{"error":"service_unavailable"}"#,
                )
                .await;
            });
            continue;
        };
        let token = token.clone();
        let dispatcher = dispatcher.clone();
        tokio::spawn(async move {
            let _ = handle_http_conn(stream, token.as_deref(), dispatcher).await;
            drop(slot);
        });
    }
}

fn token_matches(expected: &str, supplied: Option<&str>) -> bool {
    let Some(supplied) = supplied else {
        return false;
    };
    let (a, b) = (expected.as_bytes(), supplied.as_bytes());
    let mut diff = a.len() ^ b.len();
    for (i, x) in a.iter().enumerate() {
        diff |= usize::from(x ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

async fn read_some(
    stream: &mut TcpStream,
    buf: &mut [u8],
    deadline: tokio::time::Instant,
) -> usize {
    tokio::time::timeout_at(deadline, stream.read(buf))
        .await
        .ok()
        .and_then(std::result::Result::ok)
        .unwrap_or(0)
}

async fn handle_http_conn(
    mut stream: TcpStream,
    expected_token: Option<&str>,
    dispatcher: Arc<McpDispatcher>,
) -> Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + READ_TIMEOUT;
    let header_end = loop {
        let n = read_some(&mut stream, &mut tmp, deadline).await;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_HTTP_BYTES {
            write_http(&mut stream, 413, "text/plain", None, b"Payload Too Large").await?;
            return Ok(());
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    let path = raw_target.split_once('?').map_or(raw_target, |(p, _)| p);

    let mut content_length = 0usize;
    let mut bad_content_length = false;
    let mut auth = None::<String>;
    let mut session_id = None::<String>;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                match v.trim().parse::<usize>() {
                    Ok(n) => content_length = n,
                    Err(_) => bad_content_length = true,
                }
            } else if k.eq_ignore_ascii_case("authorization") {
                if let Some((scheme, tok)) = v.trim().split_once(' ') {
                    if scheme.eq_ignore_ascii_case("bearer") && !tok.trim().is_empty() {
                        auth = Some(tok.trim().to_owned());
                    }
                }
            } else if k.eq_ignore_ascii_case("x-token") {
                auth = Some(v.trim().to_owned());
            } else if k.eq_ignore_ascii_case("mcp-session-id") {
                session_id = Some(v.trim().to_owned());
            }
        }
    }
    if bad_content_length {
        write_http(
            &mut stream,
            400,
            "text/plain",
            None,
            b"Invalid Content-Length",
        )
        .await?;
        return Ok(());
    }
    if content_length > MAX_HTTP_BYTES {
        write_http(&mut stream, 413, "text/plain", None, b"Payload Too Large").await?;
        return Ok(());
    }
    while buf.len() < header_end + content_length {
        let n = read_some(&mut stream, &mut tmp, deadline).await;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = &buf[header_end..buf.len().min(header_end + content_length)];

    if method == "GET" && path == "/health" {
        write_http(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            None,
            br#"{"ok":true,"protocol":"mcp"}"#,
        )
        .await?;
        return Ok(());
    }

    if let Some(secret) = expected_token {
        if !token_matches(secret, auth.as_deref()) {
            write_http(
                &mut stream,
                401,
                "application/json; charset=utf-8",
                None,
                br#"{"error":"unauthorized"}"#,
            )
            .await?;
            return Ok(());
        }
    }

    if path != "/mcp" && path != "/" {
        write_http(
            &mut stream,
            404,
            "application/json; charset=utf-8",
            None,
            br#"{"error":"not_found"}"#,
        )
        .await?;
        return Ok(());
    }

    match method {
        "GET" => {
            let info = json!({
                "name": "petrovich-station",
                "version": petrovich_core::VERSION,
                "protocol": "mcp",
                "protocolVersion": PROTOCOL_VERSION,
                "transport": "streamable-http",
            });
            let payload = serde_json::to_vec(&info)?;
            write_http(
                &mut stream,
                200,
                "application/json; charset=utf-8",
                session_id.as_deref(),
                &payload,
            )
            .await?;
        }
        "DELETE" => {
            write_http(&mut stream, 204, "text/plain", None, b"").await?;
        }
        "POST" => {
            let req: JsonRpcRequest = match serde_json::from_slice(body) {
                Ok(r) => r,
                Err(e) => {
                    let err = JsonRpcResponse::err(
                        Value::Null,
                        ERR_PARSE,
                        format!("ошибка разбора JSON-RPC: {e}"),
                    );
                    let payload = serde_json::to_vec(&err)?;
                    write_http(
                        &mut stream,
                        400,
                        "application/json; charset=utf-8",
                        None,
                        &payload,
                    )
                    .await?;
                    return Ok(());
                }
            };
            let out_session = if req.method == "initialize" {
                Some(session_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()))
            } else {
                session_id
            };
            match dispatcher.handle_request(req).await {
                Some(resp) => {
                    let payload = serde_json::to_vec(&resp)?;
                    write_http(
                        &mut stream,
                        200,
                        "application/json; charset=utf-8",
                        out_session.as_deref(),
                        &payload,
                    )
                    .await?;
                }
                None => {
                    write_http(
                        &mut stream,
                        202,
                        "application/json; charset=utf-8",
                        out_session.as_deref(),
                        b"",
                    )
                    .await?;
                }
            }
        }
        _ => {
            write_http(
                &mut stream,
                405,
                "application/json; charset=utf-8",
                None,
                br#"{"error":"method_not_allowed"}"#,
            )
            .await?;
        }
    }
    Ok(())
}

async fn write_http(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    session_id: Option<&str>,
    body: &[u8],
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let mut header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n",
        body.len()
    );
    if let Some(sid) = session_id {
        header.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
    }
    header.push_str("\r\n");
    stream.write_all(header.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.shutdown().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use petrovich_control::PermissionEngine;
    use petrovich_core::config::{
        ControlConfig, PermissionRuleConfig, PermissionTier, ToolsConfig,
    };
    use petrovich_core::ports::{VolumeControl, VolumeStatus};
    use petrovich_tools::{AlarmManager, TimerManager, ToolContext, Web};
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

    struct DummyBridge;
    #[async_trait]
    impl StationBridge for DummyBridge {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({"ok": true}))
        }
        async fn say(&self, _text: String) -> Result<String> {
            Ok("ok".into())
        }
        async fn ask(&self, _agent: Option<String>, _text: String, _speak: bool) -> Result<Value> {
            Ok(json!({}))
        }
        async fn agents_list(&self) -> Result<Value> {
            Ok(json!([]))
        }
        async fn agent_switch(&self, _id: String) -> Result<String> {
            Ok("ok".into())
        }
        async fn agent_start_task(&self, _agent: String, _task: String) -> Result<Value> {
            Ok(json!({}))
        }
        async fn notify(&self, _agent: Option<String>, _text: String) -> Result<String> {
            Ok("ok".into())
        }
        async fn timers_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn memory_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn history_json(&self, _agent: Option<String>) -> Result<Value> {
            Ok(json!([]))
        }
    }

    fn test_dispatcher() -> McpDispatcher {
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
        let perms = {
            let mut control = ControlConfig::default();
            control.clients.insert(
                "ext".into(),
                PermissionRuleConfig {
                    tier: PermissionTier::StationControl,
                    require_confirmation: vec!["volume".into(), "station_status".into()],
                    ..Default::default()
                },
            );
            PermissionEngine::new(control, BTreeMap::new(), PermissionTier::User)
        };
        let executor = AuthorizedToolExecutor::new(tools, perms);
        McpDispatcher::new(executor, Some(Arc::new(DummyBridge)), "ext", true)
    }

    #[tokio::test]
    async fn ignores_client_confirmed_flag_and_blocks_resource_requiring_confirmation() {
        let dispatcher = test_dispatcher();
        let call_resp = dispatcher
            .handle_request(JsonRpcRequest {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: "tools/call".into(),
                params: Some(json!({
                    "name": "volume",
                    "arguments": {"action": "set", "value": 80},
                    "_confirmed": true,
                })),
            })
            .await
            .unwrap();
        assert_eq!(call_resp.result.unwrap()["isError"], true);

        let res_resp = dispatcher
            .handle_request(JsonRpcRequest {
                jsonrpc: "2.0".into(),
                id: Some(json!(2)),
                method: "resources/read".into(),
                params: Some(json!({ "uri": "station://status" })),
            })
            .await
            .unwrap();
        assert!(res_resp.error.is_some());
    }

    #[tokio::test]
    async fn accepts_case_insensitive_bearer_and_rejects_bad_content_length() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dispatcher = Arc::new(test_dispatcher());
        let task = tokio::spawn(serve(listener, Some("secret-token-123".into()), dispatcher));

        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(
            b"GET /mcp HTTP/1.1\r\nHost: x\r\nAuthorization: bearer secret-token-123\r\n\r\n",
        )
        .await
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");

        let mut s2 = TcpStream::connect(addr).await.unwrap();
        s2.write_all(
            b"POST /mcp HTTP/1.1\r\nHost: x\r\nContent-Length: nope\r\nAuthorization: Bearer secret-token-123\r\n\r\n",
        )
        .await
        .unwrap();
        let mut out2 = String::new();
        s2.read_to_string(&mut out2).await.unwrap();
        assert!(out2.starts_with("HTTP/1.1 400"), "{out2}");

        task.abort();
    }
}

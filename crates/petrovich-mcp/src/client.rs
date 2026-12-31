//! MCP-клиент: подключение внешних MCP-серверов (Streamable HTTP и stdio)
//! и регистрация их инструментов в едином реестре Станции.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use petrovich_control::ExternalToolProvider;
use petrovich_core::chat::ToolDefinition;
use petrovich_core::config::{McpClientConfig, McpClientTransport};
use petrovich_core::Secrets;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::protocol::{CallToolResult, JsonRpcRequest, JsonRpcResponse, McpTool, PROTOCOL_VERSION};

const MAX_RESPONSE_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, Serialize)]
pub struct McpClientStatus {
    pub name: String,
    pub transport: String,
    pub connected: bool,
    pub tool_count: usize,
    pub tools: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone)]
struct RegisteredTool {
    server_name: String,
    remote_name: String,
    untrusted: bool,
    definition: ToolDefinition,
}

#[derive(Clone)]
struct ServerEntry {
    name: String,
    cfg: McpClientConfig,
    token: Option<String>,
    http: Option<reqwest::Client>,
    session_id: Arc<RwLock<Option<String>>>,
}

/// Управляет всеми подключёнными внешними MCP-серверами.
#[derive(Clone, Default)]
pub struct McpClientManager {
    servers: Arc<RwLock<BTreeMap<String, ServerEntry>>>,
    tools: Arc<RwLock<BTreeMap<String, RegisteredTool>>>,
    statuses: Arc<RwLock<Vec<McpClientStatus>>>,
    next_id: Arc<AtomicU64>,
}

impl McpClientManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Подключается к настроенным MCP-серверам и загружает список их инструментов.
    /// Ошибка одного внешнего сервера не мешает запуску демона и остальных серверов.
    pub async fn sync_from_config(
        &self,
        clients: &BTreeMap<String, McpClientConfig>,
        default_proxy: &str,
        secrets: &Secrets,
    ) -> Vec<McpClientStatus> {
        let mut entries = BTreeMap::new();
        let mut all_tools = BTreeMap::new();
        let mut statuses = Vec::new();

        for (name, cfg) in clients {
            if !cfg.enabled {
                continue;
            }
            let proxy = effective_proxy(&cfg.proxy, default_proxy);
            let token = if cfg.token_env.trim().is_empty() {
                None
            } else {
                secrets
                    .get(cfg.token_env.trim())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };

            let http = if cfg.transport == McpClientTransport::Http {
                match build_http_client(&proxy, cfg.timeout_ms) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        statuses.push(McpClientStatus {
                            name: name.clone(),
                            transport: "http".into(),
                            connected: false,
                            tool_count: 0,
                            tools: Vec::new(),
                            error: Some(format!("HTTP-клиент: {e:#}")),
                        });
                        continue;
                    }
                }
            } else {
                None
            };

            let entry = ServerEntry {
                name: name.clone(),
                cfg: cfg.clone(),
                token,
                http,
                session_id: Arc::new(RwLock::new(None)),
            };

            match self.discover_tools(&entry).await {
                Ok(discovered) => {
                    let prefix = cfg
                        .tool_prefix
                        .clone()
                        .unwrap_or_else(|| format!("mcp_{name}_"));
                    let mut names = Vec::with_capacity(discovered.len());
                    for tool in discovered {
                        let exposed = sanitize_tool_name(&format!("{prefix}{}", tool.name));
                        let desc = tool
                            .description
                            .unwrap_or_else(|| format!("MCP-инструмент {name}/{}", tool.name));
                        let def = ToolDefinition::new(&exposed, &desc, tool.input_schema);
                        all_tools.insert(
                            exposed.clone(),
                            RegisteredTool {
                                server_name: name.clone(),
                                remote_name: tool.name,
                                untrusted: cfg.untrusted,
                                definition: def,
                            },
                        );
                        names.push(exposed);
                    }
                    tracing::info!(
                        "MCP-клиент '{name}': подключён, инструментов: {}",
                        names.len()
                    );
                    statuses.push(McpClientStatus {
                        name: name.clone(),
                        transport: transport_label(cfg.transport).into(),
                        connected: true,
                        tool_count: names.len(),
                        tools: names,
                        error: None,
                    });
                    entries.insert(name.clone(), entry);
                }
                Err(e) => {
                    tracing::warn!("MCP-клиент '{name}': не удалось подключиться: {e:#}");
                    statuses.push(McpClientStatus {
                        name: name.clone(),
                        transport: transport_label(cfg.transport).into(),
                        connected: false,
                        tool_count: 0,
                        tools: Vec::new(),
                        error: Some(format!("{e:#}")),
                    });
                    entries.insert(name.clone(), entry);
                }
            }
        }

        if let Ok(mut guard) = self.servers.write() {
            *guard = entries;
        }
        if let Ok(mut guard) = self.tools.write() {
            *guard = all_tools;
        }
        if let Ok(mut guard) = self.statuses.write() {
            *guard = statuses.clone();
        }
        statuses
    }

    pub fn statuses(&self) -> Vec<McpClientStatus> {
        self.statuses
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn next_rpc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    async fn discover_tools(&self, entry: &ServerEntry) -> Result<Vec<McpTool>> {
        let init_req = JsonRpcRequest::request(
            self.next_rpc_id(),
            "initialize",
            Some(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "petrovichd",
                    "version": petrovich_core::VERSION,
                }
            })),
        );
        let list_req = JsonRpcRequest::request(self.next_rpc_id(), "tools/list", Some(json!({})));

        let list_resp = match entry.cfg.transport {
            McpClientTransport::Http => {
                let _init_resp = self.http_rpc(entry, &init_req).await?;
                let notify = JsonRpcRequest::notification("notifications/initialized", None);
                let _ = self.http_notify(entry, &notify).await;
                self.http_rpc(entry, &list_req).await?
            }
            McpClientTransport::Stdio => {
                let notify = JsonRpcRequest::notification("notifications/initialized", None);
                let mut responses = self
                    .stdio_exchange(entry, &[init_req, notify, list_req])
                    .await?;
                responses
                    .pop()
                    .ok_or_else(|| anyhow!("stdio MCP-сервер не вернул ответ на tools/list"))?
            }
        };

        let result = extract_result(list_resp)?;
        let tools_val = result
            .get("tools")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let tools: Vec<McpTool> =
            serde_json::from_value(tools_val).context("разбор tools/list MCP")?;
        Ok(tools)
    }

    async fn invoke_remote(
        &self,
        entry: &ServerEntry,
        remote_name: &str,
        args: Value,
    ) -> Result<String> {
        let call_req = JsonRpcRequest::request(
            self.next_rpc_id(),
            "tools/call",
            Some(json!({
                "name": remote_name,
                "arguments": args,
            })),
        );

        let resp = match entry.cfg.transport {
            McpClientTransport::Http => self.http_rpc(entry, &call_req).await?,
            McpClientTransport::Stdio => {
                let init_req = JsonRpcRequest::request(
                    self.next_rpc_id(),
                    "initialize",
                    Some(json!({
                        "protocolVersion": PROTOCOL_VERSION,
                        "capabilities": {},
                        "clientInfo": {
                            "name": "petrovichd",
                            "version": petrovich_core::VERSION,
                        }
                    })),
                );
                let notify = JsonRpcRequest::notification("notifications/initialized", None);
                let mut responses = self
                    .stdio_exchange(entry, &[init_req, notify, call_req])
                    .await?;
                responses
                    .pop()
                    .ok_or_else(|| anyhow!("stdio MCP-сервер не вернул ответ на tools/call"))?
            }
        };

        let result = extract_result(resp)?;
        if let Ok(parsed) = serde_json::from_value::<CallToolResult>(result.clone()) {
            let text = parsed.plain_text();
            if parsed.is_error {
                bail!("MCP-инструмент {}/{remote_name}: {text}", entry.name);
            }
            return Ok(text);
        }
        Ok(result.to_string())
    }

    async fn http_rpc(&self, entry: &ServerEntry, req: &JsonRpcRequest) -> Result<JsonRpcResponse> {
        let client = entry
            .http
            .as_ref()
            .ok_or_else(|| anyhow!("HTTP-клиент не инициализирован"))?;
        let mut builder = client
            .post(entry.cfg.url.trim())
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json");
        if let Some(tok) = &entry.token {
            builder = builder.bearer_auth(tok);
        }
        if let Ok(guard) = entry.session_id.read() {
            if let Some(sid) = guard.as_deref() {
                builder = builder.header("Mcp-Session-Id", sid);
            }
        }
        for (k, v) in &entry.cfg.headers {
            builder = builder.header(k, v);
        }

        let mut resp = builder
            .json(req)
            .send()
            .await
            .with_context(|| format!("MCP HTTP POST {}", entry.cfg.url))?;
        let status = resp.status();
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            if let Ok(mut guard) = entry.session_id.write() {
                *guard = Some(sid.to_owned());
            }
        }
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.context("чтение ответа MCP")? {
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                bail!("ответ MCP превышает {MAX_RESPONSE_BYTES} байт");
            }
            bytes.extend_from_slice(&chunk);
        }
        let body = String::from_utf8_lossy(&bytes);
        if !status.is_success() {
            bail!("MCP HTTP {}: {}", status.as_u16(), body.trim());
        }
        if content_type.contains("text/event-stream") {
            return parse_sse_jsonrpc(&body);
        }
        serde_json::from_slice(&bytes).context("некорректный JSON-RPC ответ от MCP-сервера")
    }

    async fn http_notify(&self, entry: &ServerEntry, req: &JsonRpcRequest) -> Result<()> {
        let Some(client) = entry.http.as_ref() else {
            return Ok(());
        };
        let mut builder = client
            .post(entry.cfg.url.trim())
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json");
        if let Some(tok) = &entry.token {
            builder = builder.bearer_auth(tok);
        }
        if let Ok(guard) = entry.session_id.read() {
            if let Some(sid) = guard.as_deref() {
                builder = builder.header("Mcp-Session-Id", sid);
            }
        }
        for (k, v) in &entry.cfg.headers {
            builder = builder.header(k, v);
        }
        let _ = builder.json(req).send().await?;
        Ok(())
    }

    async fn stdio_exchange(
        &self,
        entry: &ServerEntry,
        requests: &[JsonRpcRequest],
    ) -> Result<Vec<JsonRpcResponse>> {
        let program = entry
            .cfg
            .command
            .first()
            .ok_or_else(|| anyhow!("mcp stdio command пуст"))?;
        let mut cmd = Command::new(program);
        cmd.args(&entry.cfg.command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (k, v) in &entry.cfg.env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("запуск stdio MCP-сервера '{program}'"))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("нет stdin у stdio MCP"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("нет stdout у stdio MCP"))?;
        let mut reader = BufReader::new(stdout);

        let expected = requests.iter().filter(|r| !r.is_notification()).count();
        for req in requests {
            let mut line = serde_json::to_string(req)?;
            line.push('\n');
            stdin.write_all(line.as_bytes()).await?;
        }
        stdin.flush().await?;
        drop(stdin);

        let timeout = Duration::from_millis(entry.cfg.timeout_ms);
        let mut responses = Vec::with_capacity(expected);
        let read_fut = async {
            while responses.len() < expected {
                let Some(line) = read_bounded_line(&mut reader, MAX_RESPONSE_BYTES).await? else {
                    break;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(trimmed) {
                    responses.push(resp);
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(timeout, read_fut)
            .await
            .context("тайм-аут stdio MCP-сервера")??;
        let _ = child.kill().await;
        Ok(responses)
    }
}

#[async_trait]
impl ExternalToolProvider for McpClientManager {
    fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|t| t.definition.clone())
            .collect()
    }

    fn contains(&self, name: &str) -> bool {
        self.tools
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(name)
    }

    fn is_untrusted(&self, name: &str) -> bool {
        self.tools
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .is_none_or(|t| t.untrusted)
    }

    async fn execute(&self, name: &str, args_json: &str) -> Result<String> {
        let reg = self
            .tools
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
            .ok_or_else(|| anyhow!("MCP-инструмент '{name}' не найден"))?;
        let server = self
            .servers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&reg.server_name)
            .cloned()
            .ok_or_else(|| anyhow!("MCP-сервер '{}' не подключён", reg.server_name))?;
        let args: Value = if args_json.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(args_json)
                .context("некорректные JSON-аргументы MCP-инструмента")?
        };
        self.invoke_remote(&server, &reg.remote_name, args).await
    }
}

fn extract_result(resp: JsonRpcResponse) -> Result<Value> {
    if let Some(err) = resp.error {
        bail!("MCP ошибка {}: {}", err.code, err.message);
    }
    resp.result
        .ok_or_else(|| anyhow!("пустой результат JSON-RPC от MCP-сервера"))
}

async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            if buf.len().saturating_add(pos) > max_bytes {
                bail!("строка stdio MCP превышает {max_bytes} байт");
            }
            buf.extend_from_slice(&chunk[..=pos]);
            reader.consume(pos + 1);
            return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
        }
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            bail!("строка stdio MCP превышает {max_bytes} байт");
        }
        buf.extend_from_slice(chunk);
        let consumed = chunk.len();
        reader.consume(consumed);
    }
}

fn parse_sse_jsonrpc(body: &str) -> Result<JsonRpcResponse> {
    let mut last = None;
    for line in body.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            let trimmed = data.trim();
            if let Ok(resp) = serde_json::from_str::<JsonRpcResponse>(trimmed) {
                last = Some(resp);
            }
        }
    }
    last.ok_or_else(|| anyhow!("SSE-ответ MCP не содержит JSON-RPC сообщения"))
}

fn sanitize_tool_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "mcp_tool".into()
    } else {
        out
    }
}

fn transport_label(t: McpClientTransport) -> &'static str {
    match t {
        McpClientTransport::Http => "http",
        McpClientTransport::Stdio => "stdio",
    }
}

fn effective_proxy(specific: &str, default_proxy: &str) -> String {
    let p = if specific.trim().is_empty() {
        default_proxy.trim()
    } else {
        specific.trim()
    };
    if petrovich_core::config::is_direct_proxy(p) {
        String::new()
    } else {
        p.to_owned()
    }
}

fn build_http_client(proxy: &str, timeout_ms: u64) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_millis(timeout_ms))
        .user_agent(format!("petrovich-mcp/{}", petrovich_core::VERSION));
    if !proxy.is_empty() {
        builder = builder.proxy(reqwest::Proxy::all(proxy).context("прокси MCP")?);
    }
    builder.build().context("сборка HTTP-клиента MCP")
}

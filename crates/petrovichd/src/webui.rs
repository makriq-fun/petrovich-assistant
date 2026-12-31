//! Минимальный встроенный веб-интерфейс управления и диагностики Петровича.
//!
//! Включается явно через `[web_ui] enabled = true`. Для не-loopback адресов
//! требует токен доступа из `secrets.env` (`[web_ui] token_env`). Работает на
//! чистом `tokio::net::TcpListener` без сторонних HTTP-фреймворков.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use petrovich_core::config::WebUiConfig;
use petrovich_core::Secrets;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Semaphore};

use crate::ipc::{ControlCommand, ControlRequest, ControlResponse};

const MAX_HTTP_BYTES: usize = 64 * 1024;
/// Одновременных соединений. Панель открывают с одного-двух телефонов;
/// остальное — сканеры сети, которым незачем отнимать память колонки.
const MAX_CONNECTIONS: usize = 16;
/// Весь запрос (заголовки и тело) должен прийти за это время: медленный
/// клиент не держит соединение и разрешение семафора бесконечно.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(15);
/// Короче токен легко перебрать по сети.
const MIN_TOKEN_CHARS: usize = 16;

pub struct WebUiGuard {
    task: tokio::task::JoinHandle<()>,
}

impl Drop for WebUiGuard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn start(
    cfg: &WebUiConfig,
    secrets: &Secrets,
    tx: mpsc::Sender<ControlRequest>,
) -> Result<WebUiGuard> {
    let addr: SocketAddr = cfg
        .bind
        .trim()
        .parse()
        .with_context(|| format!("web_ui.bind: неверный адрес {}", cfg.bind))?;
    let token = secrets
        .get(&cfg.token_env)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    if !addr.ip().is_loopback() && token.is_none() {
        bail!(
            "web_ui.bind={} слушает внешний интерфейс, но {} не задан в secrets.env",
            addr,
            cfg.token_env
        );
    }
    if token
        .as_deref()
        .is_some_and(|t| t.chars().count() < MIN_TOKEN_CHARS)
    {
        tracing::warn!(
            "Web UI: токен {} короче {MIN_TOKEN_CHARS} символов, его легко подобрать",
            cfg.token_env
        );
    }
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("web_ui: bind {addr}"))?;
    tracing::info!("Web UI: http://{addr}/");
    let task = tokio::spawn(serve(listener, token, tx));
    Ok(WebUiGuard { task })
}

async fn serve(listener: TcpListener, token: Option<String>, tx: mpsc::Sender<ControlRequest>) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                // Например, кончились дескрипторы. Панель не должна умирать
                // навсегда из-за временной ошибки.
                tracing::warn!("Web UI: accept: {e}");
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            tracing::debug!("Web UI: слишком много соединений, отвечаю 503");
            tokio::spawn(async move {
                let mut stream = stream;
                let _ = write_response(
                    &mut stream,
                    503,
                    "application/json; charset=utf-8",
                    br#"{"ok":false,"message":"too_many_connections"}"#,
                )
                .await;
            });
            continue;
        };
        let tx = tx.clone();
        let token = token.clone();
        tokio::spawn(async move {
            let _ = handle_conn(stream, token.as_deref(), tx).await;
            drop(slot);
        });
    }
}

/// Сравнение токена за время, не зависящее от совпавшего префикса.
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

async fn handle_conn(
    mut stream: TcpStream,
    expected_token: Option<&str>,
    tx: mpsc::Sender<ControlRequest>,
) -> Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + REQUEST_READ_TIMEOUT;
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
            write_response(&mut stream, 413, "text/plain", b"Payload Too Large").await?;
            return Ok(());
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    // Токен в адресе оседает в истории браузера и журналах прокси, поэтому
    // принимается только в заголовке; строка запроса не нужна.
    let path = raw_target.split_once('?').map_or(raw_target, |(p, _)| p);

    let mut json_body = false;
    let mut content_length = 0usize;
    let mut bad_content_length = false;
    let mut auth_header = None::<String>;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-type") {
                json_body = v
                    .trim()
                    .split(';')
                    .next()
                    .is_some_and(|s| s.eq_ignore_ascii_case("application/json"));
            } else if k.eq_ignore_ascii_case("content-length") {
                match v.trim().parse::<usize>() {
                    Ok(n) => content_length = n,
                    Err(_) => bad_content_length = true,
                }
            } else if k.eq_ignore_ascii_case("authorization") {
                if let Some((scheme, tok)) = v.trim().split_once(' ') {
                    if scheme.eq_ignore_ascii_case("bearer") && !tok.trim().is_empty() {
                        auth_header = Some(tok.trim().to_owned());
                    }
                }
            } else if k.eq_ignore_ascii_case("x-token") {
                auth_header = Some(v.trim().to_owned());
            }
        }
    }
    if bad_content_length {
        write_response(&mut stream, 400, "text/plain", b"Invalid Content-Length").await?;
        return Ok(());
    }
    if method == "POST" && !json_body {
        write_response(&mut stream, 400, "text/plain", b"Expected application/json").await?;
        return Ok(());
    }
    if content_length > MAX_HTTP_BYTES {
        write_response(&mut stream, 413, "text/plain", b"Payload Too Large").await?;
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

    if method == "GET" && (path == "/" || path == "/index.html") {
        write_response(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            INDEX_HTML.as_bytes(),
        )
        .await?;
        return Ok(());
    }

    if let Some(secret) = expected_token {
        if !token_matches(secret, auth_header.as_deref()) {
            write_response(
                &mut stream,
                401,
                "application/json; charset=utf-8",
                r#"{"ok":false,"message":"требуется токен доступа"}"#.as_bytes(),
            )
            .await?;
            return Ok(());
        }
    }

    let command = match (method, path) {
        ("GET", "/api/history") => Ok(ControlCommand::History),
        ("GET", "/api/routines") => Ok(ControlCommand::Routines),
        ("GET", "/api/settings") => Ok(ControlCommand::Settings),
        ("GET", "/api/agents") => Ok(ControlCommand::AgentsList),
        ("GET", "/api/agents/tasks") => Ok(ControlCommand::AgentTasks),
        ("GET", "/api/mcp/status") => Ok(ControlCommand::McpStatus),
        ("GET", "/api/tools") => Ok(ControlCommand::ToolsList { caller: None }),
        ("POST", "/api/control") => parse_body::<ControlCommand>(body).and_then(|cmd| {
            if matches!(cmd, ControlCommand::PluginsReload) {
                Err("управление плагинами доступно только через локальный сокет".into())
            } else {
                Ok(cmd)
            }
        }),
        ("GET", "/api/status") => Ok(ControlCommand::Status),
        ("GET", "/api/memory") => Ok(ControlCommand::MemoryList),
        ("GET", "/api/timers") => Ok(ControlCommand::Timers),
        ("GET", "/api/logs") => Ok(ControlCommand::Logs { lines: 100 }),
        ("POST", "/api/reload") => Ok(ControlCommand::Reload),
        ("POST", "/api/mcp/reload") => Ok(ControlCommand::McpReload),
        ("POST", "/api/say") => {
            parse_body::<SayBody>(body).map(|b| ControlCommand::Say { text: b.text })
        }
        ("POST", "/api/ask") => parse_body::<AskBody>(body).map(|b| ControlCommand::Ask {
            text: b.text,
            speak: b.speak,
            agent: b.agent,
        }),
        ("POST", "/api/agents/switch") => parse_body::<AgentSwitchBody>(body)
            .map(|b| ControlCommand::AgentSwitch { agent: b.agent }),
        ("POST", "/api/agents/task") => {
            parse_body::<AgentTaskBody>(body).map(|b| ControlCommand::AgentTaskStart {
                agent: b.agent,
                task: b.task,
            })
        }
        ("POST", "/api/agents/pair") => parse_body::<AgentSwitchBody>(body)
            .map(|b| ControlCommand::AgentPair { agent: b.agent }),
        ("POST", "/api/agents/notify") => {
            parse_body::<AgentNotifyBody>(body).map(|b| ControlCommand::AgentNotify {
                agent: b.agent,
                text: b.text,
            })
        }
        ("POST", "/api/execute") => {
            parse_body::<ExecuteBody>(body).map(|b| ControlCommand::Execute {
                tool: b.tool,
                args: b.args,
                confirmed: b.confirmed,
            })
        }
        ("POST", "/api/memory/add") => {
            parse_body::<MemAddBody>(body).map(|b| ControlCommand::MemoryAdd {
                text: b.text,
                pinned: b.pinned,
            })
        }
        ("POST", "/api/memory/forget") => {
            parse_body::<TextBody>(body).map(|b| ControlCommand::MemoryForget { text: b.text })
        }
        ("POST", "/api/memory/pin") => {
            parse_body::<MemPinBody>(body).map(|b| ControlCommand::MemoryPin {
                text: b.text,
                pinned: b.pinned,
            })
        }
        _ => {
            write_response(
                &mut stream,
                404,
                "application/json; charset=utf-8",
                r#"{"ok":false,"message":"неизвестный маршрут"}"#.as_bytes(),
            )
            .await?;
            return Ok(());
        }
    };

    let resp = match command {
        Ok(cmd) => {
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx.send(ControlRequest::web(cmd, reply_tx)).await.is_err() {
                ControlResponse::err("демон остановлен")
            } else {
                reply_rx
                    .await
                    .unwrap_or_else(|_| ControlResponse::err("демон не ответил"))
            }
        }
        Err(e) => ControlResponse::err(e),
    };
    let json = serde_json::to_vec(&resp).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    let status = if resp.ok { 200 } else { 400 };
    write_response(
        &mut stream,
        status,
        "application/json; charset=utf-8",
        &json,
    )
    .await?;
    Ok(())
}

#[derive(serde::Deserialize)]
struct SayBody {
    text: String,
}
#[derive(serde::Deserialize)]
struct AskBody {
    text: String,
    #[serde(default)]
    speak: bool,
    #[serde(default)]
    agent: Option<String>,
}
#[derive(serde::Deserialize)]
struct AgentSwitchBody {
    agent: String,
}
#[derive(serde::Deserialize)]
struct AgentTaskBody {
    agent: String,
    task: String,
}
#[derive(serde::Deserialize)]
struct AgentNotifyBody {
    #[serde(default)]
    agent: Option<String>,
    text: String,
}
#[derive(serde::Deserialize)]
struct ExecuteBody {
    tool: String,
    #[serde(default)]
    args: serde_json::Value,
    #[serde(default)]
    confirmed: bool,
}
#[derive(serde::Deserialize)]
struct MemAddBody {
    text: String,
    #[serde(default)]
    pinned: bool,
}
#[derive(serde::Deserialize)]
struct MemPinBody {
    text: String,
    #[serde(default = "default_true")]
    pinned: bool,
}
#[derive(serde::Deserialize)]
struct TextBody {
    text: String,
}
fn default_true() -> bool {
    true
}

fn parse_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> std::result::Result<T, String> {
    serde_json::from_slice(body).map_err(|e| format!("неверный JSON: {e}"))
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        413 => "Payload Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.shutdown().await?;
    Ok(())
}

const INDEX_HTML: &str = include_str!("panel.html");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_comparison() {
        assert!(token_matches("секрет-токен", Some("секрет-токен")));
        assert!(!token_matches("секрет-токен", Some("секрет-токе")));
        assert!(!token_matches("секрет-токен", Some("секрет-токенX")));
        assert!(!token_matches("секрет-токен", Some("")));
        assert!(!token_matches("секрет-токен", None));
    }

    /// Поднимает панель на свободном порту и отвечает на команды демона.
    async fn panel(token: &str) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = mpsc::channel::<ControlRequest>(4);
        tokio::spawn(async move {
            while let Some(req) = rx.recv().await {
                let _ = req.reply.send(ControlResponse::ok_msg("ок"));
            }
        });
        tokio::spawn(serve(listener, Some(token.to_owned()), tx));
        addr
    }

    async fn request(addr: SocketAddr, raw: &str) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(raw.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn api_requires_token_in_header_not_in_url() {
        let addr = panel("0123456789abcdef").await;
        let by_query = request(
            addr,
            "GET /api/status?token=0123456789abcdef HTTP/1.1\r\nHost: x\r\n\r\n",
        )
        .await;
        assert!(by_query.starts_with("HTTP/1.1 401"), "{by_query}");
        let by_header = request(
            addr,
            "GET /api/status HTTP/1.1\r\nHost: x\r\nX-Token: 0123456789abcdef\r\n\r\n",
        )
        .await;
        assert!(by_header.starts_with("HTTP/1.1 200"), "{by_header}");
        assert!(by_header.contains("X-Frame-Options: DENY"));
        let page = request(addr, "GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(page.starts_with("HTTP/1.1 200"));
    }
}

//! Минимальный встроенный веб-интерфейс управления и диагностики Петровича.
//!
//! Включается явно через `[modules] web_ui = true`. Для не-loopback адресов
//! требует токен доступа из `secrets.env` (`[web_ui] token_env`). Работает на
//! чистом `tokio::net::TcpListener` без сторонних HTTP-фреймворков.

use std::net::SocketAddr;

use anyhow::{bail, Context, Result};
use petrovich_core::config::WebUiConfig;
use petrovich_core::Secrets;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

use crate::ipc::{ControlCommand, ControlRequest, ControlResponse};

const MAX_HTTP_BYTES: usize = 64 * 1024;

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
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("web_ui: bind {addr}"))?;
    tracing::info!("Web UI: http://{addr}/");
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let tx = tx.clone();
            let token = token.clone();
            tokio::spawn(async move {
                let _ = handle_conn(stream, token.as_deref(), tx).await;
            });
        }
    });
    Ok(WebUiGuard { task })
}

async fn handle_conn(
    mut stream: TcpStream,
    expected_token: Option<&str>,
    tx: mpsc::Sender<ControlRequest>,
) -> Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut tmp))
            .await
            .ok()
            .and_then(std::result::Result::ok)
            .unwrap_or(0);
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
    let (path, query) = raw_target.split_once('?').unwrap_or((raw_target, ""));

    let mut json_body = false;
    let mut content_length = 0usize;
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
                content_length = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("authorization") {
                if let Some(tok) = v.trim().strip_prefix("Bearer ") {
                    auth_header = Some(tok.trim().to_owned());
                }
            } else if k.eq_ignore_ascii_case("x-token") {
                auth_header = Some(v.trim().to_owned());
            }
        }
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
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut tmp))
            .await
            .ok()
            .and_then(std::result::Result::ok)
            .unwrap_or(0);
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
        let query_tok = query
            .split('&')
            .find_map(|kv| kv.strip_prefix("token="))
            .map(str::to_owned);
        let supplied = auth_header.or(query_tok);
        if supplied.as_deref() != Some(secret) {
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
        ("POST", "/api/control") => parse_body::<ControlCommand>(body),
        ("GET", "/api/status") => Ok(ControlCommand::Status),
        ("GET", "/api/memory") => Ok(ControlCommand::MemoryList),
        ("GET", "/api/timers") => Ok(ControlCommand::Timers),
        ("GET", "/api/logs") => Ok(ControlCommand::Logs { lines: 100 }),
        ("POST", "/api/reload") => Ok(ControlCommand::Reload),
        ("POST", "/api/say") => {
            parse_body::<SayBody>(body).map(|b| ControlCommand::Say { text: b.text })
        }
        ("POST", "/api/ask") => parse_body::<AskBody>(body).map(|b| ControlCommand::Ask {
            text: b.text,
            speak: b.speak,
        }),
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
            if tx
                .send(ControlRequest {
                    command: cmd,
                    reply: reply_tx,
                })
                .await
                .is_err()
            {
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
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.shutdown().await?;
    Ok(())
}

const INDEX_HTML: &str = include_str!("panel.html");

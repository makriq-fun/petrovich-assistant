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

    let mut content_length = 0usize;
    let mut auth_header = None::<String>;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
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

const INDEX_HTML: &str = r#"<!doctype html>
<html lang="ru">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Петрович</title>
<style>
  body { font-family: system-ui, sans-serif; max-width: 820px; margin: 20px auto; padding: 0 14px; background: #11161c; color: #e8edf2; }
  h1 { margin: 0 0 12px; font-size: 1.4rem; }
  section { background: #1a222c; border: 1px solid #2b3644; border-radius: 10px; padding: 14px; margin-bottom: 14px; }
  h2 { margin: 0 0 10px; font-size: 1.05rem; color: #8ecae6; }
  input, button { font: inherit; padding: 7px 10px; border-radius: 6px; border: 1px solid #39485a; background: #0f141a; color: #e8edf2; }
  button { cursor: pointer; background: #1f4e79; border-color: #2b6ca3; }
  button:hover { background: #296399; }
  .row { display: flex; gap: 8px; flex-wrap: wrap; margin-bottom: 8px; }
  .row input[type=text] { flex: 1; min-width: 180px; }
  pre { background: #0b0f14; padding: 10px; border-radius: 6px; overflow: auto; max-height: 240px; font-size: 0.85rem; }
  ul { padding-left: 18px; margin: 6px 0; }
  li { margin-bottom: 4px; }
</style>
</head>
<body>
<h1>Петрович — панель управления</h1>
<div class="row">
  <input id="tok" type="password" placeholder="Токен доступа (если задан)">
  <button onclick="saveTok()">Сохранить токен</button>
  <button onclick="refreshAll()">Обновить</button>
  <button onclick="post('/api/reload',{})">Перечитать конфиг</button>
</div>
<section>
  <h2>Состояние и задержки</h2>
  <pre id="status">Загрузка…</pre>
</section>
<section>
  <h2>Озвучить / спросить</h2>
  <div class="row">
    <input id="say" type="text" placeholder="Фраза для озвучки или вопрос">
    <button onclick="doSay()">Сказать</button>
    <button onclick="doAsk()">Спросить</button>
  </div>
  <pre id="reply"></pre>
</section>
<section>
  <h2>Долговременная память</h2>
  <div class="row">
    <input id="mem" type="text" placeholder="Например: Умный дом: лампа -> A61">
    <label><input id="pin" type="checkbox" checked> Закрепить</label>
    <button onclick="addMem()">Добавить</button>
  </div>
  <ul id="memlist"></ul>
</section>
<section>
  <h2>Журнал</h2>
  <pre id="logs"></pre>
</section>
<script>
const tokEl = document.getElementById('tok');
tokEl.value = localStorage.getItem('petrovich_token') || '';
function saveTok(){ localStorage.setItem('petrovich_token', tokEl.value); refreshAll(); }
function hdrs(){ const h={'Content-Type':'application/json'}; if(tokEl.value) h['X-Token']=tokEl.value; return h; }
async function get(u){ const r=await fetch(u,{headers:hdrs()}); return r.json(); }
async function post(u,b){ const r=await fetch(u,{method:'POST',headers:hdrs(),body:JSON.stringify(b)}); return r.json(); }
async function doSay(){ const t=document.getElementById('say').value; const r=await post('/api/say',{text:t}); document.getElementById('reply').textContent=JSON.stringify(r,null,2); }
async function doAsk(){ const t=document.getElementById('say').value; document.getElementById('reply').textContent='Думаю…'; const r=await post('/api/ask',{text:t,speak:false}); document.getElementById('reply').textContent=JSON.stringify(r,null,2); }
async function addMem(){ const t=document.getElementById('mem').value; const p=document.getElementById('pin').checked; await post('/api/memory/add',{text:t,pinned:p}); document.getElementById('mem').value=''; refreshMem(); }
async function delMem(t){ await post('/api/memory/forget',{text:t}); refreshMem(); }
async function refreshMem(){
  const r = await get('/api/memory');
  const ul = document.getElementById('memlist'); ul.innerHTML = '';
  if(!r.ok || !r.data) return;
  for(const [pinned, list] of [[true, r.data.pinned||[]],[false, r.data.facts||[]]]){
    for(const item of list){
      const li = document.createElement('li');
      li.textContent = (pinned ? '📌 ' : '') + item + ' ';
      const b = document.createElement('button'); b.textContent = '×'; b.onclick = () => delMem(item);
      li.appendChild(b); ul.appendChild(li);
    }
  }
}
async function refreshAll(){
  const st = await get('/api/status');
  document.getElementById('status').textContent = JSON.stringify(st, null, 2);
  await refreshMem();
  const lg = await get('/api/logs');
  document.getElementById('logs').textContent = (lg.data && lg.data.lines) ? lg.data.lines.join('\n') : JSON.stringify(lg);
}
refreshAll();
</script>
</body>
</html>"#;

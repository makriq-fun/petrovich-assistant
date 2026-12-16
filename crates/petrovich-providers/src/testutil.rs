//! Мини-сервер для интеграционных тестов провайдеров.

use petrovich_core::Secrets;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Заголовок Authorization и тело JSON, принятые тестовым сервером.
pub struct CapturedRequest {
    pub auth: Option<String>,
    pub json: Option<serde_json::Value>,
}

/// Создаёт `Secrets` из пар `(KEY, VALUE)` во временном файле с правами 0600.
pub fn secrets_with(pairs: &[(&str, &str)]) -> Secrets {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "petrovich-secrets-{}-{}-{seq}.env",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let text: String = pairs.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    std::fs::write(&path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let secrets = Secrets::load(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    secrets
}

/// Отвечает один раз; возвращает базовый URL и задачу сервера.
pub async fn serve_once(
    status: u16,
    content_type: &str,
    body: &str,
) -> (String, tokio::task::JoinHandle<()>) {
    serve_once_bytes(status, content_type, body.as_bytes().to_vec()).await
}

pub async fn serve_once_bytes(
    status: u16,
    content_type: &str,
    body: Vec<u8>,
) -> (String, tokio::task::JoinHandle<()>) {
    let (url, handle) = serve_sequence(vec![(status, content_type.to_owned(), body)]).await;
    (
        url,
        tokio::spawn(async move {
            let _ = handle.await;
        }),
    )
}

/// Отвечает по очереди на несколько запросов и возвращает тела запросов,
/// разобранные как JSON.
pub async fn serve_sequence(
    responses: Vec<(u16, String, Vec<u8>)>,
) -> (String, tokio::task::JoinHandle<Vec<serde_json::Value>>) {
    let (url, handle) = serve_sequence_captured(responses).await;
    (
        url,
        tokio::spawn(async move {
            handle
                .await
                .unwrap()
                .into_iter()
                .filter_map(|r| r.json)
                .collect()
        }),
    )
}

/// Отвечает по очереди на несколько запросов, возвращая для каждого заголовок
/// `Authorization` и разобранное тело JSON (если запрос JSON).
pub async fn serve_sequence_captured(
    responses: Vec<(u16, String, Vec<u8>)>,
) -> (String, tokio::task::JoinHandle<Vec<CapturedRequest>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let mut requests = Vec::new();
        for (status, content_type, body) in responses {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let buf = read_request(&mut sock).await;
            let (auth, json) = if let Some(pos) = find_headers_end(&buf) {
                let headers = String::from_utf8_lossy(&buf[..pos]);
                let auth = headers.lines().find_map(|line| {
                    let (name, val) = line.split_once(':')?;
                    if name.eq_ignore_ascii_case("authorization") {
                        Some(val.trim().to_owned())
                    } else {
                        None
                    }
                });
                let json = serde_json::from_slice(&buf[pos..]).ok();
                (auth, json)
            } else {
                (None, None)
            };
            requests.push(CapturedRequest { auth, json });
            let reason = match status {
                200 => "OK",
                400 => "Bad Request",
                401 => "Unauthorized",
                402 => "Payment Required",
                403 => "Forbidden",
                404 => "Not Found",
                429 => "Too Many Requests",
                500 => "Internal Server Error",
                _ => "Status",
            };
            let head = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&body).await;
            let _ = sock.shutdown().await;
        }
        requests
    });
    (format!("http://{addr}"), handle)
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut need = None;
    loop {
        match sock.read(&mut tmp).await {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if need.is_none() {
                    if let Some(pos) = find_headers_end(&buf) {
                        let headers = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                        let len = headers
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        need = Some(pos + len);
                    }
                }
                if need.is_some_and(|n| buf.len() >= n) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    buf
}

fn find_headers_end(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

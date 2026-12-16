//! Мини-сервер для тестов инструментов.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub async fn serve_once(
    status: u16,
    content_type: &str,
    body: &str,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let content_type = content_type.to_owned();
    let body = body.as_bytes().to_vec();
    let handle = tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            match sock.read(&mut tmp).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }
        let reason = if status == 200 { "OK" } else { "Status" };
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = sock.write_all(head.as_bytes()).await;
        let _ = sock.write_all(&body).await;
        let _ = sock.shutdown().await;
    });
    (format!("http://{addr}"), handle)
}

/// Отвечает на последовательность запросов и возвращает заголовки `Authorization`.
pub async fn serve_sequence_auth(
    responses: Vec<(u16, &str, &str)>,
) -> (String, tokio::task::JoinHandle<Vec<Option<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let responses: Vec<(u16, String, Vec<u8>)> = responses
        .into_iter()
        .map(|(s, ct, b)| (s, ct.to_owned(), b.as_bytes().to_vec()))
        .collect();
    let handle = tokio::spawn(async move {
        let mut auths = Vec::new();
        for (status, content_type, body) in responses {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut need = None;
            loop {
                match sock.read(&mut tmp).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if need.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                let headers_end = pos + 4;
                                let headers =
                                    String::from_utf8_lossy(&buf[..headers_end]).to_lowercase();
                                let len = headers
                                    .lines()
                                    .find_map(|l| l.strip_prefix("content-length:"))
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                                    .unwrap_or(0);
                                need = Some(headers_end + len);
                            }
                        }
                        if need.is_some_and(|total| buf.len() >= total) {
                            break;
                        }
                    }
                }
            }
            let auth = buf
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .and_then(|pos| {
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    headers.lines().find_map(|line| {
                        let (name, val) = line.split_once(':')?;
                        if name.eq_ignore_ascii_case("authorization") {
                            Some(val.trim().to_owned())
                        } else {
                            None
                        }
                    })
                });
            auths.push(auth);
            let reason = if status == 200 { "OK" } else { "Status" };
            let head = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&body).await;
            let _ = sock.shutdown().await;
        }
        auths
    });
    (format!("http://{addr}"), handle)
}

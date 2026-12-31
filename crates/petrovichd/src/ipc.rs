//! Локальный Unix-сокет управления работающим демоном (`/run/petrovichd.sock`).
//!
//! Протокол: одна строка JSON-запроса → одна строка JSON-ответа. Сокет
//! создаётся с правами `0600`, чтобы управлять демоном мог только владелец.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use petrovich_control::CallerIdentity;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlCommand {
    Status,
    History,
    ClearHistory,
    Routines,
    EditRoutine {
        id: Option<u64>,
        text: Option<String>,
    },
    Settings,
    ResetSettings,
    Configure {
        llm: String,
        stt: String,
        tts: String,
        voice: String,
        threshold: f32,
    },
    Execute {
        tool: String,
        args: serde_json::Value,
        #[serde(default)]
        confirmed: bool,
    },
    Say {
        text: String,
    },
    Ask {
        text: String,
        #[serde(default = "default_true")]
        speak: bool,
        #[serde(default)]
        agent: Option<String>,
    },
    AgentsList,
    AgentSwitch {
        agent: String,
    },
    AgentStatus {
        agent: String,
    },
    AgentTaskStart {
        agent: String,
        task: String,
    },
    AgentTasks,
    AgentHistory {
        #[serde(default)]
        agent: Option<String>,
    },
    AgentClearHistory {
        #[serde(default)]
        agent: Option<String>,
    },
    AgentPair {
        agent: String,
    },
    AgentNotify {
        #[serde(default)]
        agent: Option<String>,
        text: String,
    },
    McpStatus,
    McpReload,
    ToolsList {
        #[serde(default)]
        caller: Option<String>,
    },
    Reload,
    PluginsReload,
    MemoryList,
    EditFact {
        old: String,
        text: Option<String>,
        pinned: bool,
    },
    MemoryAdd {
        text: String,
        #[serde(default)]
        pinned: bool,
    },
    MemoryForget {
        text: String,
    },
    MemoryPin {
        text: String,
        #[serde(default = "default_true")]
        pinned: bool,
    },
    Timers,
    Logs {
        #[serde(default = "default_log_lines")]
        lines: usize,
    },
}

fn default_true() -> bool {
    true
}
fn default_log_lines() -> usize {
    80
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ControlResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl ControlResponse {
    pub fn ok_data(data: serde_json::Value) -> Self {
        Self {
            ok: true,
            message: None,
            data: Some(data),
        }
    }

    pub fn ok_msg(msg: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: Some(msg.into()),
            data: None,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: Some(msg.into()),
            data: None,
        }
    }
}

pub struct ControlRequest {
    pub command: ControlCommand,
    pub source: CallerIdentity,
    pub reply: oneshot::Sender<ControlResponse>,
}

impl ControlRequest {
    pub fn local(command: ControlCommand, reply: oneshot::Sender<ControlResponse>) -> Self {
        Self {
            command,
            source: CallerIdentity::LocalIpc,
            reply,
        }
    }

    pub fn web(command: ControlCommand, reply: oneshot::Sender<ControlResponse>) -> Self {
        Self {
            command,
            source: CallerIdentity::WebUi,
            reply,
        }
    }

    pub fn mcp(
        client_id: impl Into<String>,
        command: ControlCommand,
        reply: oneshot::Sender<ControlResponse>,
    ) -> Self {
        Self {
            command,
            source: CallerIdentity::McpClient(client_id.into()),
            reply,
        }
    }
}

pub struct IpcGuard {
    path: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for IpcGuard {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Поднимает Unix-сокет управления и пересылает запросы в канал демона.
pub fn start(path: &Path, tx: mpsc::Sender<ControlRequest>) -> Result<IpcGuard> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).ok();
    }
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("IPC-сокет {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 0600 {}", path.display()))?;
    let sock_path = path.to_path_buf();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let tx = tx.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let mut line = String::new();
                let resp = match tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    reader.read_line(&mut line),
                )
                .await
                {
                    Ok(Ok(0)) => return,
                    Ok(Ok(_)) if line.len() > 64 * 1024 => {
                        ControlResponse::err("запрос слишком большой")
                    }
                    Ok(Ok(_)) => match serde_json::from_str::<ControlCommand>(line.trim()) {
                        Ok(command) => {
                            let (reply_tx, reply_rx) = oneshot::channel();
                            if tx
                                .send(ControlRequest::local(command, reply_tx))
                                .await
                                .is_err()
                            {
                                ControlResponse::err("демон остановлен")
                            } else {
                                match tokio::time::timeout(
                                    std::time::Duration::from_secs(120),
                                    reply_rx,
                                )
                                .await
                                {
                                    Ok(Ok(r)) => r,
                                    Ok(Err(_)) => ControlResponse::err("демон не ответил"),
                                    Err(_) => ControlResponse::err("тайм-аут выполнения команды"),
                                }
                            }
                        }
                        Err(e) => ControlResponse::err(format!("неверный JSON: {e}")),
                    },
                    Ok(Err(e)) => ControlResponse::err(format!("чтение сокета: {e}")),
                    Err(_) => ControlResponse::err("тайм-аут чтения запроса"),
                };
                if let Ok(mut json) = serde_json::to_string(&resp) {
                    json.push('\n');
                    let _ = write_half.write_all(json.as_bytes()).await;
                    let _ = write_half.shutdown().await;
                }
            });
        }
    });
    tracing::info!("IPC-сокет: {}", path.display());
    Ok(IpcGuard {
        path: sock_path,
        task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixStream;

    #[tokio::test]
    async fn handles_status_command_over_unix_socket() {
        let sock = std::env::temp_dir().join(format!("petrovich-ipc-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let (tx, mut rx) = mpsc::channel(4);
        let _guard = start(&sock, tx).unwrap();

        tokio::spawn(async move {
            if let Some(req) = rx.recv().await {
                assert!(matches!(req.command, ControlCommand::Status));
                let _ = req
                    .reply
                    .send(ControlResponse::ok_data(serde_json::json!({"mode":"idle"})));
            }
        });

        let mut stream = UnixStream::connect(&sock).await.unwrap();
        stream.write_all(b"{\"cmd\":\"status\"}\n").await.unwrap();
        stream.shutdown().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let resp: ControlResponse = serde_json::from_str(&line).unwrap();
        assert!(resp.ok);
        assert_eq!(resp.data.unwrap()["mode"], "idle");
    }
}

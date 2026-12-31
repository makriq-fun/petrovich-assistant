//! Мосты между подсистемами Петровича 2.0 (MCP-сервер, фоновые задачи встроенного
//! агента) и главным циклом демона `petrovichd`.

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use petrovich_agents::BuiltinTextRunner;
use petrovich_core::chat::ChatMessage;
use petrovich_mcp::StationBridge;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::ipc::{ControlCommand, ControlRequest, ControlResponse};
use crate::turn::{run_text_turn, TurnContext};

/// Реализация [`StationBridge`] для встроенного MCP-сервера: направляет
/// управляющие запросы в канал команд демона с идентификатором MCP-клиента.
pub(super) struct DaemonStationBridge {
    tx: mpsc::Sender<ControlRequest>,
    client_id: String,
}

impl DaemonStationBridge {
    pub(super) fn new(tx: mpsc::Sender<ControlRequest>, client_id: impl Into<String>) -> Self {
        Self {
            tx,
            client_id: client_id.into(),
        }
    }

    async fn call(&self, command: ControlCommand) -> Result<ControlResponse> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ControlRequest::mcp(
                self.client_id.clone(),
                command,
                reply_tx,
            ))
            .await
            .map_err(|_| anyhow::anyhow!("демон остановлен"))?;
        let resp = reply_rx.await.context("демон не ответил на запрос MCP")?;
        if !resp.ok {
            bail!(
                "{}",
                resp.message
                    .unwrap_or_else(|| "ошибка выполнения команды Станции".into())
            );
        }
        Ok(resp)
    }
}

#[async_trait]
impl StationBridge for DaemonStationBridge {
    async fn status_json(&self) -> Result<Value> {
        Ok(self
            .call(ControlCommand::Status)
            .await?
            .data
            .unwrap_or_else(|| json!({})))
    }

    async fn say(&self, text: String) -> Result<String> {
        let resp = self.call(ControlCommand::Say { text }).await?;
        Ok(resp.message.unwrap_or_else(|| "озвучено".into()))
    }

    async fn ask(&self, agent: Option<String>, text: String, speak: bool) -> Result<Value> {
        let resp = self
            .call(ControlCommand::Ask { text, speak, agent })
            .await?;
        Ok(resp
            .data
            .unwrap_or_else(|| json!({"message": resp.message})))
    }

    async fn agents_list(&self) -> Result<Value> {
        Ok(self
            .call(ControlCommand::AgentsList)
            .await?
            .data
            .unwrap_or_else(|| json!([])))
    }

    async fn agent_switch(&self, id: String) -> Result<String> {
        let resp = self.call(ControlCommand::AgentSwitch { agent: id }).await?;
        let msg = resp
            .data
            .as_ref()
            .and_then(|d| d.get("message"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or(resp.message)
            .unwrap_or_else(|| "переключено".into());
        Ok(msg)
    }

    async fn agent_start_task(&self, agent: String, task: String) -> Result<Value> {
        let resp = self
            .call(ControlCommand::AgentTaskStart { agent, task })
            .await?;
        Ok(resp
            .data
            .unwrap_or_else(|| json!({"message": resp.message})))
    }

    async fn notify(&self, agent: Option<String>, text: String) -> Result<String> {
        let resp = self
            .call(ControlCommand::AgentNotify { agent, text })
            .await?;
        Ok(resp
            .message
            .unwrap_or_else(|| "уведомление поставлено в очередь".into()))
    }

    async fn timers_json(&self) -> Result<Value> {
        Ok(self
            .call(ControlCommand::Timers)
            .await?
            .data
            .unwrap_or_else(|| json!({})))
    }

    async fn memory_json(&self) -> Result<Value> {
        Ok(self
            .call(ControlCommand::MemoryList)
            .await?
            .data
            .unwrap_or_else(|| json!({})))
    }

    async fn history_json(&self, agent: Option<String>) -> Result<Value> {
        Ok(self
            .call(ControlCommand::AgentHistory { agent })
            .await?
            .data
            .unwrap_or_else(|| json!([])))
    }
}

/// Исполнитель фоновых текстовых задач для встроенного агента «Петрович».
pub(super) struct DaemonBuiltinRunner {
    turn: TurnContext,
    system_prompt: String,
}

impl DaemonBuiltinRunner {
    pub(super) fn new(turn: TurnContext, system_prompt: String) -> Self {
        Self {
            turn,
            system_prompt,
        }
    }
}

#[async_trait]
impl BuiltinTextRunner for DaemonBuiltinRunner {
    async fn run_text(&self, text: &str, speak: bool) -> Result<String> {
        let mut ctx = self.turn.clone();
        ctx.tools = ctx.tools.for_background();
        ctx.cancelled = std::sync::Arc::default();
        ctx.speech_started = None;
        let history = vec![ChatMessage::system(self.system_prompt.clone())];
        let outcome = run_text_turn(&ctx, history, text.to_owned(), speak).await?;
        Ok(outcome.spoken)
    }
}

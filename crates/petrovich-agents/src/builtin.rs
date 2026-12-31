//! Встроенный агент «Петрович» (`type = "builtin"`).
//!
//! В полном рантайме `petrovichd` диалоги `builtin`-агента выполняются напрямую
//! через штатный потоковый конвейер (`run_turn` / `run_text_turn`) без потери
//! задержки, кеша TTS, локальных интентов и субагентов. Здесь хранится его
//! метаинформация, история и возможность запускать текстовые поручения через
//! callback-хук (для фоновых задач и тестов).

use std::sync::Arc;

use anyhow::{bail, Result};
use async_trait::async_trait;
use petrovich_core::config::{AgentConfig, AgentType};
use tokio::sync::RwLock;

use crate::types::{
    Agent, AgentCapabilities, AgentConnectionState, AgentMessage, AgentResponse,
    AgentRuntimeStatus, AgentTurnContext,
};

/// Хук текстового исполнения для встроенного агента (привязывается в `petrovichd`).
#[async_trait]
pub trait BuiltinTextRunner: Send + Sync {
    async fn run_text(&self, text: &str, speak: bool) -> Result<String>;
}

pub struct BuiltinAgent {
    id: String,
    cfg: AgentConfig,
    runner: Option<Arc<dyn BuiltinTextRunner>>,
    history: RwLock<Vec<AgentMessage>>,
}

impl BuiltinAgent {
    pub fn new(
        id: impl Into<String>,
        cfg: AgentConfig,
        runner: Option<Arc<dyn BuiltinTextRunner>>,
    ) -> Self {
        Self {
            id: id.into(),
            cfg,
            runner,
            history: RwLock::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Agent for BuiltinAgent {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        if self.cfg.name.is_empty() {
            "Петрович"
        } else {
            &self.cfg.name
        }
    }

    fn kind(&self) -> AgentType {
        AgentType::Builtin
    }

    fn config(&self) -> &AgentConfig {
        &self.cfg
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            text_dialog: true,
            native_voice: false,
            full_duplex: false,
            own_memory: true,
            background_tasks: true,
            proactive_notifications: true,
            native_tools: true,
        }
    }

    async fn status(&self) -> AgentRuntimeStatus {
        AgentRuntimeStatus {
            id: self.id.clone(),
            name: self.display_name().to_owned(),
            kind: AgentType::Builtin,
            active: false,
            enabled: self.cfg.enabled,
            color: self.cfg.color.clone(),
            voice: self.cfg.voice.clone(),
            state: AgentConnectionState::Ready,
            capabilities: self.capabilities(),
            detail: Some("встроенный конвейер STT → LLM → TTS".into()),
        }
    }

    async fn send_text(&self, _ctx: &AgentTurnContext, text: &str) -> Result<AgentResponse> {
        let Some(runner) = &self.runner else {
            bail!("встроенный агент выполняется основным конвейером демона");
        };
        let answer = runner.run_text(text, false).await?;
        let mut h = self.history.write().await;
        h.push(AgentMessage::now("user", text));
        h.push(AgentMessage::now("assistant", &answer));
        let limit = self.cfg.history_turns.max(1) * 2;
        if h.len() > limit {
            let drain = h.len() - limit;
            h.drain(..drain);
        }
        Ok(AgentResponse {
            text: answer,
            keep_listening: true,
            ..AgentResponse::default()
        })
    }

    async fn history(&self) -> Vec<AgentMessage> {
        self.history.read().await.clone()
    }

    async fn clear_history(&self) -> Result<()> {
        self.history.write().await.clear();
        Ok(())
    }
}

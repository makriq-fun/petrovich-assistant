//! Многоагентный слой Петровича 2.0.
//!
//! Содержит единый интерфейс [`Agent`], менеджер агентов [`AgentManager`] и
//! адаптеры для всех поддерживаемых агентов:
//! - [`builtin::BuiltinAgent`] — встроенный Петрович;
//! - [`dot::DotAgent`] — прямой нативный клиент OpenAI Dot;
//! - [`muse::MuseGadgetAgent`] — Meta Muse через протокол Muse Gadget SDK;
//! - [`openai_live::OpenAiLiveAgent`] — GPT-Live (`api_key`, `codex`, `chatgpt_web`);
//! - [`gemini_live::GeminiLiveAgent`] — Gemini Multimodal Live (по API-ключу);
//! - [`hermes::HermesAgent`] — Nous Research Hermes Agent;
//! - [`openclaw::OpenClawAgent`] — OpenClaw Gateway (HTTP + WebSocket).

pub mod builtin;
pub mod dot;
pub mod gemini_live;
pub mod hermes;
pub mod manager;
pub mod muse;
pub mod muse_ble;
pub mod muse_bluez;
pub mod openai_live;
pub mod openclaw;
pub mod types;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use petrovich_core::config::{AgentConfig, AgentType, AgentsConfig, PermissionRuleConfig};
use petrovich_core::Secrets;
use tokio::sync::mpsc;

pub use builtin::{BuiltinAgent, BuiltinTextRunner};
pub use manager::{AgentManager, BackgroundTaskInfo, BackgroundTaskStatus, VoiceRoute};
pub use types::{
    pcm16le_to_samples, resample_mono_i16, samples_to_pcm16le, try_local_command_fallback, Agent,
    AgentAudio, AgentCapabilities, AgentConnectionState, AgentMessage, AgentNotification,
    AgentResponse, AgentRuntimeStatus, AgentTurnContext, LiveEvent,
};

/// Создаёт карту включённых агентов из конфигурации.
/// Выключенные агенты не инициализируются и не создают сетевых клиентов.
pub fn build_agents(
    cfg: &AgentsConfig,
    default_proxy: &str,
    secrets: &Secrets,
    state_dir: Option<PathBuf>,
    builtin_runner: Option<Arc<dyn BuiltinTextRunner>>,
) -> Result<BTreeMap<String, Arc<dyn Agent>>> {
    let entries = cfg.effective_entries();
    let mut map: BTreeMap<String, Arc<dyn Agent>> = BTreeMap::new();
    for (id, agent_cfg) in entries {
        if !agent_cfg.enabled {
            continue;
        }
        let agent = instantiate_agent(
            &id,
            agent_cfg,
            default_proxy,
            secrets,
            state_dir.clone(),
            builtin_runner.clone(),
        )?;
        map.insert(id, agent);
    }
    Ok(map)
}

/// Извлекает карту правил разрешений агентов для передачи в `PermissionEngine`.
pub fn extract_agent_permissions(cfg: &AgentsConfig) -> BTreeMap<String, PermissionRuleConfig> {
    cfg.effective_entries()
        .into_iter()
        .map(|(id, a)| (id, a.permissions))
        .collect()
}

fn instantiate_agent(
    id: &str,
    cfg: AgentConfig,
    default_proxy: &str,
    secrets: &Secrets,
    state_dir: Option<PathBuf>,
    builtin_runner: Option<Arc<dyn BuiltinTextRunner>>,
) -> Result<Arc<dyn Agent>> {
    match cfg.kind {
        AgentType::Builtin => Ok(Arc::new(BuiltinAgent::new(id, cfg, builtin_runner))),
        AgentType::ChatgptDot => Ok(Arc::new(dot::DotAgent::new(
            id,
            cfg,
            default_proxy,
            secrets,
        )?)),
        AgentType::MuseGadget => Ok(Arc::new(muse::MuseGadgetAgent::new(
            id,
            cfg,
            default_proxy,
            secrets,
            state_dir,
        )?)),
        AgentType::OpenaiLive => Ok(Arc::new(openai_live::OpenAiLiveAgent::new(
            id,
            cfg,
            default_proxy,
            secrets,
        )?)),
        AgentType::GeminiLive => Ok(Arc::new(gemini_live::GeminiLiveAgent::new(
            id,
            cfg,
            default_proxy,
            secrets,
        ))),
        AgentType::Hermes => Ok(Arc::new(hermes::HermesAgent::new(
            id,
            cfg,
            default_proxy,
            secrets,
        )?)),
        AgentType::Openclaw => Ok(Arc::new(openclaw::OpenClawAgent::new(
            id,
            cfg,
            default_proxy,
            secrets,
        )?)),
    }
}

/// Удобный конструктор [`AgentManager`] с каналом инициативных уведомлений.
pub fn build_agent_manager(
    cfg: &AgentsConfig,
    default_proxy: &str,
    secrets: &Secrets,
    state_dir: Option<PathBuf>,
    builtin_runner: Option<Arc<dyn BuiltinTextRunner>>,
) -> Result<(AgentManager, mpsc::UnboundedReceiver<AgentNotification>)> {
    let (tx, rx) = mpsc::unbounded_channel();
    let agents = build_agents(cfg, default_proxy, secrets, state_dir, builtin_runner)?;
    let manager = AgentManager::new(cfg, agents, tx)?;
    Ok((manager, rx))
}

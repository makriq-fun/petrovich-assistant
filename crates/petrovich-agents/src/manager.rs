//! Менеджер агентов Станции:
//! - реестр подключённых и активных агентов;
//! - разделение «активного собеседника» и параллельных фоновых агентов;
//! - голосовая маршрутизация («Муся, подбери…», «Переключись на Дота»);
//! - трекер фоновых задач и очередь инициативных уведомлений.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::{anyhow, bail, Result};
use petrovich_control::{AuthorizedToolExecutor, CallerIdentity};
use petrovich_core::config::{parse_hex_color, AgentType, AgentsConfig};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::types::{Agent, AgentMessage, AgentNotification, AgentRuntimeStatus, AgentTurnContext};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackgroundTaskInfo {
    pub id: u64,
    pub agent_id: String,
    pub agent_name: String,
    pub prompt: String,
    pub status: BackgroundTaskStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    pub started_at_s: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at_s: Option<u64>,
}

/// Результат разбора голосового обращения на предмет смены/выбора агента.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceRoute {
    /// Пользователь попросил переключить активного агента без вопроса («переключись на Мусю»).
    SwitchOnly {
        agent_id: String,
        agent_name: String,
    },
    /// Пользователь обратился к конкретному агенту с запросом («Муся, подбери путешествие»).
    Addressed {
        agent_id: String,
        agent_name: String,
        remainder: String,
        /// Следует ли сделать этого агента активным (true) или выполнить одноразовый запрос.
        make_active: bool,
    },
    /// Обычное обращение к текущему активному агенту.
    Active,
}

#[derive(Clone)]
pub struct AgentManager {
    agents: Arc<RwLock<BTreeMap<String, Arc<dyn Agent>>>>,
    active_id: Arc<RwLock<String>>,
    voice_routing: Arc<AtomicBool>,
    proactive_notifications: Arc<AtomicBool>,
    max_background_tasks: usize,
    notifications_tx: mpsc::UnboundedSender<AgentNotification>,
    tasks: Arc<RwLock<BTreeMap<u64, BackgroundTaskInfo>>>,
    next_task_id: Arc<AtomicU64>,
}

impl AgentManager {
    pub fn new(
        cfg: &AgentsConfig,
        agents: BTreeMap<String, Arc<dyn Agent>>,
        notifications_tx: mpsc::UnboundedSender<AgentNotification>,
    ) -> Result<Self> {
        let active = if agents.contains_key(&cfg.default) {
            cfg.default.clone()
        } else if let Some(first) = agents.keys().next() {
            first.clone()
        } else {
            bail!("нет ни одного включённого агента");
        };
        Ok(Self {
            agents: Arc::new(RwLock::new(agents)),
            active_id: Arc::new(RwLock::new(active)),
            voice_routing: Arc::new(AtomicBool::new(cfg.voice_routing)),
            proactive_notifications: Arc::new(AtomicBool::new(cfg.proactive_notifications)),
            max_background_tasks: cfg.max_background_tasks.max(1),
            notifications_tx,
            tasks: Arc::new(RwLock::new(BTreeMap::new())),
            next_task_id: Arc::new(AtomicU64::new(1)),
        })
    }

    pub fn notifications_sender(&self) -> mpsc::UnboundedSender<AgentNotification> {
        self.notifications_tx.clone()
    }

    pub fn proactive_enabled(&self) -> bool {
        self.proactive_notifications.load(Ordering::Relaxed)
    }

    pub fn active_id(&self) -> String {
        self.active_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn active_agent(&self) -> Option<Arc<dyn Agent>> {
        let id = self.active_id();
        self.get(&id)
    }

    pub fn active_is_builtin(&self) -> bool {
        self.active_agent()
            .is_some_and(|a| a.kind() == AgentType::Builtin)
    }

    pub fn active_color_rgb(&self) -> Option<[u8; 3]> {
        let agent = self.active_agent()?;
        if agent.kind() == AgentType::Builtin && agent.config().color.as_deref() == Some("#36C98D")
        {
            return None;
        }
        agent.config().color.as_deref().and_then(parse_hex_color)
    }

    pub fn len(&self) -> usize {
        self.agents.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn Agent>> {
        self.agents
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    /// Поиск агента по точному ID, отображаемому имени или псевдониму (без учёта регистра).
    pub fn resolve(&self, query: &str) -> Option<Arc<dyn Agent>> {
        let needle = normalize_name(query);
        if needle.is_empty() {
            return None;
        }
        let guard = self.agents.read().unwrap_or_else(|e| e.into_inner());
        if let Some(exact) = guard.get(query.trim()) {
            return Some(exact.clone());
        }
        for (id, agent) in guard.iter() {
            if normalize_name(id) == needle || normalize_name(agent.display_name()) == needle {
                return Some(agent.clone());
            }
            if agent
                .config()
                .aliases
                .iter()
                .any(|a| normalize_name(a) == needle)
            {
                return Some(agent.clone());
            }
        }
        None
    }

    /// Переключает активного агента по ID, имени или псевдониму.
    pub fn switch_active(&self, target: &str) -> Result<Arc<dyn Agent>> {
        let agent = self
            .resolve(target)
            .ok_or_else(|| anyhow!("агент '{target}' не найден"))?;
        if !agent.config().enabled {
            bail!("агент '{}' отключён в конфигурации", agent.display_name());
        }
        if let Ok(mut guard) = self.active_id.write() {
            *guard = agent.id().to_owned();
        }
        tracing::info!(
            "активный агент переключён на '{}' ({})",
            agent.display_name(),
            agent.id()
        );
        Ok(agent)
    }

    /// Явная команда переключения активного агента («переключись на Петровича» и т.п.).
    /// Используется в том числе во время полнодуплексной Live-сессии без ложных срабатываний.
    pub fn explicit_switch(&self, text: &str) -> Option<(String, String)> {
        if !self.voice_routing.load(Ordering::Relaxed) {
            return None;
        }
        let mut lower = text.trim().to_lowercase();
        if lower.is_empty() {
            return None;
        }
        // Снимаем возможное обращение к текущему агенту в начале («Джемини, переключись на Петровича»).
        if let Some((agent, remainder)) = self.match_leading_agent(&lower) {
            if !remainder.is_empty() && agent.id() == self.active_id() {
                lower = remainder.to_lowercase();
            }
        }
        let switch_prefixes = [
            "переключись на ",
            "переключи на ",
            "смени агента на ",
            "выбери агента ",
            "позови ",
            "передай слово ",
            "активируй агента ",
        ];
        for prefix in switch_prefixes {
            if let Some(rest) = lower.strip_prefix(prefix) {
                let candidate = rest
                    .trim()
                    .trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_');
                if let Some(agent) = self.resolve_inflected(candidate) {
                    return Some((agent.id().to_owned(), agent.display_name().to_owned()));
                }
            }
        }
        None
    }

    /// Анализирует распознанную фразу: переключение или прямое обращение к другому агенту.
    ///
    /// Примеры:
    /// - «Переключись на Мусю» / «Позови Дота» / «Включи Джарвиса» → `VoiceRoute::SwitchOnly`
    /// - «Муся, подбери мне варианты путешествия» → `VoiceRoute::Addressed`
    /// - «Спроси у Дота, какие сегодня встречи» → `VoiceRoute::Addressed`
    pub fn route_voice_text(&self, text: &str) -> VoiceRoute {
        if !self.voice_routing.load(Ordering::Relaxed) {
            return VoiceRoute::Active;
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return VoiceRoute::Active;
        }
        // 1. Явные команды переключения активного агента.
        if let Some((agent_id, agent_name)) = self.explicit_switch(trimmed) {
            return VoiceRoute::SwitchOnly {
                agent_id,
                agent_name,
            };
        }

        // 2. Косвенное обращение: «спроси у Муси ...» / «передай Доту ...».
        let ask_prefixes = ["спроси у ", "скажи ", "передай ", "попроси "];
        for prefix in ask_prefixes {
            if let Some(rest) = strip_prefix_case_insensitive(trimmed, prefix) {
                if let Some((agent, remainder)) = self.match_leading_agent(rest) {
                    if !remainder.is_empty() {
                        return VoiceRoute::Addressed {
                            agent_id: agent.id().to_owned(),
                            agent_name: agent.display_name().to_owned(),
                            remainder,
                            make_active: false,
                        };
                    }
                }
            }
        }

        // 3. Прямое обращение в начале фразы: «Муся, подбери ...» / «Дот проверь ...».
        if let Some((agent, remainder)) = self.match_leading_agent(trimmed) {
            if remainder.is_empty() {
                return VoiceRoute::SwitchOnly {
                    agent_id: agent.id().to_owned(),
                    agent_name: agent.display_name().to_owned(),
                };
            }
            return VoiceRoute::Addressed {
                agent_id: agent.id().to_owned(),
                agent_name: agent.display_name().to_owned(),
                remainder,
                make_active: true,
            };
        }

        VoiceRoute::Active
    }

    fn resolve_inflected(&self, word: &str) -> Option<Arc<dyn Agent>> {
        if let Some(exact) = self.resolve(word) {
            return Some(exact);
        }
        // Простое снятие падежных окончаний для русских имён агентов («Мусю»→«Муся», «Дота»→«Дот», «Петровича»→«Петрович»).
        let w = normalize_name(word);
        let guard = self.agents.read().unwrap_or_else(|e| e.into_inner());
        for (id, agent) in guard.iter() {
            let candidates = std::iter::once(id.as_str())
                .chain(std::iter::once(agent.display_name()))
                .chain(agent.config().aliases.iter().map(String::as_str));
            for cand in candidates {
                let c = normalize_name(cand);
                if russian_stem_matches(&w, &c) {
                    return Some(agent.clone());
                }
            }
        }
        None
    }

    fn match_leading_agent(&self, text: &str) -> Option<(Arc<dyn Agent>, String)> {
        let mut iter = text.splitn(2, |c: char| {
            c.is_whitespace() || matches!(c, ',' | ':' | ';' | '!' | '?')
        });
        let first = iter.next()?.trim();
        let rest = iter.next().unwrap_or("").trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, ',' | ':' | ';' | '-' | '—')
        });
        if first.chars().count() < 2 {
            return None;
        }
        let agent = self.resolve_inflected(first)?;
        Some((agent, rest.trim().to_owned()))
    }

    /// Статус всех настроенных агентов.
    pub async fn list_statuses(&self) -> Vec<AgentRuntimeStatus> {
        let active = self.active_id();
        let agents: Vec<Arc<dyn Agent>> = self
            .agents
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        let mut out = Vec::with_capacity(agents.len());
        for agent in agents {
            let mut st = agent.status().await;
            st.active = st.id == active;
            out.push(st);
        }
        out
    }

    /// Запускает асинхронную фоновую задачу у указанного агента; по завершении
    /// отправляет инициативное уведомление в очередь озвучки Станции.
    pub fn start_background_task(
        &self,
        agent_query: &str,
        prompt: String,
        executor: AuthorizedToolExecutor,
    ) -> Result<BackgroundTaskInfo> {
        let agent = self
            .resolve(agent_query)
            .ok_or_else(|| anyhow!("агент '{agent_query}' не найден"))?;
        if !agent.capabilities().background_tasks {
            bail!(
                "агент '{}' не поддерживает фоновые задачи",
                agent.display_name()
            );
        }
        let running = self
            .tasks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|t| t.status == BackgroundTaskStatus::Running)
            .count();
        if running >= self.max_background_tasks {
            bail!(
                "достигнут предел одновременных фоновых задач ({})",
                self.max_background_tasks
            );
        }

        let id = self.next_task_id.fetch_add(1, Ordering::Relaxed);
        let now_s = unix_now_s();
        let info = BackgroundTaskInfo {
            id,
            agent_id: agent.id().to_owned(),
            agent_name: agent.display_name().to_owned(),
            prompt: prompt.clone(),
            status: BackgroundTaskStatus::Running,
            result: None,
            started_at_s: now_s,
            finished_at_s: None,
        };
        if let Ok(mut guard) = self.tasks.write() {
            guard.insert(id, info.clone());
            // Храним не более 64 последних задач.
            while guard.len() > 64 {
                if let Some(oldest) = guard
                    .iter()
                    .find(|(_, t)| t.status != BackgroundTaskStatus::Running)
                    .map(|(k, _)| *k)
                {
                    guard.remove(&oldest);
                } else {
                    break;
                }
            }
        }

        let tasks = self.tasks.clone();
        let notify_tx = self.notifications_tx.clone();
        let proactive = self.proactive_enabled();
        let caller = if agent.kind() == AgentType::Builtin {
            CallerIdentity::Builtin
        } else {
            CallerIdentity::Agent(agent.id().to_owned())
        };
        let ctx = AgentTurnContext {
            executor,
            caller,
            cancelled: Arc::new(AtomicBool::new(false)),
            notifications: notify_tx.clone(),
            speak: false,
            audio_tx: None,
        };

        tokio::spawn(async move {
            let outcome = agent.send_text(&ctx, &prompt).await;
            let finished = unix_now_s();
            match outcome {
                Ok(resp) => {
                    if let Ok(mut guard) = tasks.write() {
                        if let Some(entry) = guard.get_mut(&id) {
                            entry.status = BackgroundTaskStatus::Completed;
                            entry.result = Some(resp.text.clone());
                            entry.finished_at_s = Some(finished);
                        }
                    }
                    if proactive && !resp.text.trim().is_empty() {
                        let _ = notify_tx.send(AgentNotification {
                            agent_id: agent.id().to_owned(),
                            agent_name: agent.display_name().to_owned(),
                            text: resp.text,
                            task_id: Some(id),
                            color: agent.config().color.clone(),
                        });
                    }
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    tracing::warn!("фоновая задача #{id} агента '{}': {msg}", agent.id());
                    if let Ok(mut guard) = tasks.write() {
                        if let Some(entry) = guard.get_mut(&id) {
                            entry.status = BackgroundTaskStatus::Failed;
                            entry.result = Some(msg);
                            entry.finished_at_s = Some(finished);
                        }
                    }
                }
            }
        });

        Ok(info)
    }

    pub fn list_tasks(&self) -> Vec<BackgroundTaskInfo> {
        self.tasks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Перезагружает набор агентов при горячей перезагрузке конфига,
    /// сохраняя текущего активного агента, если он всё ещё существует.
    pub fn replace_agents(&self, cfg: &AgentsConfig, next: BTreeMap<String, Arc<dyn Agent>>) {
        self.voice_routing
            .store(cfg.voice_routing, Ordering::Relaxed);
        self.proactive_notifications
            .store(cfg.proactive_notifications, Ordering::Relaxed);
        let current = self.active_id();
        let next_active = if next.contains_key(&current) {
            current
        } else if next.contains_key(&cfg.default) {
            cfg.default.clone()
        } else {
            next.keys()
                .next()
                .cloned()
                .unwrap_or_else(|| "petrovich".into())
        };
        if let Ok(mut guard) = self.agents.write() {
            *guard = next;
        }
        if let Ok(mut guard) = self.active_id.write() {
            *guard = next_active;
        }
    }

    pub async fn agent_history(&self, agent_id: Option<&str>) -> Result<Vec<AgentMessage>> {
        let id = agent_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.active_id());
        let agent = self
            .resolve(&id)
            .ok_or_else(|| anyhow!("агент '{id}' не найден"))?;
        Ok(agent.history().await)
    }

    pub async fn clear_agent_history(&self, agent_id: Option<&str>) -> Result<String> {
        let id = agent_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.active_id());
        let agent = self
            .resolve(&id)
            .ok_or_else(|| anyhow!("агент '{id}' не найден"))?;
        agent.clear_history().await?;
        Ok(format!("История агента «{}» очищена", agent.display_name()))
    }
}

fn normalize_name(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .replace('ё', "е")
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .to_owned()
}

fn strip_prefix_case_insensitive<'a>(text: &'a str, prefix_lower: &str) -> Option<&'a str> {
    let prefix_chars = prefix_lower.chars().count();
    let mut split_byte = 0usize;
    let mut taken = 0usize;
    for (idx, ch) in text.char_indices() {
        if taken == prefix_chars {
            split_byte = idx;
            break;
        }
        taken += 1;
        split_byte = idx + ch.len_utf8();
    }
    if taken < prefix_chars {
        return None;
    }
    let head = text[..split_byte].to_lowercase().replace('ё', "е");
    (head == prefix_lower).then_some(&text[split_byte..])
}

fn russian_stem_matches(word: &str, base: &str) -> bool {
    if word == base {
        return true;
    }
    let base_chars: Vec<char> = base.chars().collect();
    let word_chars: Vec<char> = word.chars().collect();
    if base_chars.len() < 3 || word_chars.len() < 3 {
        return false;
    }
    // Совпадение по основе с допуском 1-2 символов падежного окончания:
    // «муся» ↔ «мусю»/«муси»/«мусе», «дот» ↔ «дота»/«доту»/«дотом», «петрович» ↔ «петровича».
    let stem_len = if matches!(
        base_chars.last(),
        Some('а' | 'я' | 'е' | 'о' | 'у' | 'ю' | 'и' | 'ы' | 'ь')
    ) {
        base_chars.len() - 1
    } else {
        base_chars.len()
    };
    if stem_len < 3 || word_chars.len() < stem_len || word_chars.len() > stem_len + 2 {
        return false;
    }
    word_chars[..stem_len] == base_chars[..stem_len]
}

fn unix_now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::BuiltinAgent;
    use petrovich_core::config::AgentConfig;

    fn manager_with_agents() -> AgentManager {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut map: BTreeMap<String, Arc<dyn Agent>> = BTreeMap::new();
        map.insert(
            "petrovich".into(),
            Arc::new(BuiltinAgent::new(
                "petrovich",
                AgentConfig {
                    kind: AgentType::Builtin,
                    name: "Петрович".into(),
                    aliases: vec!["петрович".into()],
                    color: Some("#36C98D".into()),
                    ..AgentConfig::default()
                },
                None,
            )),
        );
        map.insert(
            "muse".into(),
            Arc::new(BuiltinAgent::new(
                "muse",
                AgentConfig {
                    kind: AgentType::MuseGadget,
                    name: "Муся".into(),
                    aliases: vec!["муся".into(), "muse".into()],
                    color: Some("#628BFF".into()),
                    ..AgentConfig::default()
                },
                None,
            )),
        );
        map.insert(
            "dot".into(),
            Arc::new(BuiltinAgent::new(
                "dot",
                AgentConfig {
                    kind: AgentType::ChatgptDot,
                    name: "Дот".into(),
                    aliases: vec!["дот".into(), "dot".into()],
                    color: Some("#FFFFFF".into()),
                    ..AgentConfig::default()
                },
                None,
            )),
        );
        AgentManager::new(&AgentsConfig::default(), map, tx).unwrap()
    }

    #[test]
    fn routes_voice_switches_and_addressed_queries() {
        let mgr = manager_with_agents();
        assert_eq!(
            mgr.route_voice_text("Переключись на Мусю"),
            VoiceRoute::SwitchOnly {
                agent_id: "muse".into(),
                agent_name: "Муся".into(),
            }
        );
        assert_eq!(
            mgr.route_voice_text("Муся, подбери варианты путешествия"),
            VoiceRoute::Addressed {
                agent_id: "muse".into(),
                agent_name: "Муся".into(),
                remainder: "подбери варианты путешествия".into(),
                make_active: true,
            }
        );
        assert_eq!(
            mgr.route_voice_text("Спроси у Дота какие сегодня встречи"),
            VoiceRoute::Addressed {
                agent_id: "dot".into(),
                agent_name: "Дот".into(),
                remainder: "какие сегодня встречи".into(),
                make_active: false,
            }
        );
        assert_eq!(mgr.route_voice_text("Который час?"), VoiceRoute::Active);
    }

    #[test]
    fn switches_active_agent_and_resolves_color() {
        let mgr = manager_with_agents();
        assert_eq!(mgr.active_id(), "petrovich");
        mgr.switch_active("Муся").unwrap();
        assert_eq!(mgr.active_id(), "muse");
        assert_eq!(mgr.active_color_rgb(), Some([0x62, 0x8B, 0xFF]));
    }
}

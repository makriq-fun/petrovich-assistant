//! Фоновый планировщик отложенных и последовательных действий.
//! Позволяет модели запускать цепочки любых разрешённых инструментов и плагинов
//! с паузами и повторами, не блокируя голосовой диалог.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};
use tokio::task::AbortHandle;

use crate::registry::ToolContext;

const MAX_ACTIVE_TASKS: usize = 16;
const MAX_STEPS: usize = 50;
const MAX_REPEATS: u32 = 100;
const MAX_DELAY_S: f64 = 86_400.0;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledStep {
    /// Пауза перед выполнением этого шага (секунды, 0..86400).
    #[serde(default)]
    pub delay_s: f64,
    /// Имя встроенного инструмента или плагина.
    #[serde(default)]
    pub tool: Option<String>,
    /// JSON-аргументы для инструмента.
    #[serde(default = "default_args")]
    pub args: Value,
    /// Фраза, которую нужно произнести вслух на этом шаге.
    #[serde(default)]
    pub say: Option<String>,
}

fn default_args() -> Value {
    json!({})
}

struct ActiveTask {
    id: u64,
    name: String,
    total_steps: usize,
    repeat: u32,
    current_step: Arc<AtomicUsize>,
    abort: AbortHandle,
}

#[derive(Clone, Debug)]
pub struct TaskSummary {
    pub id: u64,
    pub name: String,
    pub current_step: usize,
    pub total_steps: usize,
    pub repeat: u32,
}

#[derive(Clone)]
pub struct Scheduler {
    tasks: Arc<Mutex<HashMap<u64, ActiveTask>>>,
    next_id: Arc<AtomicU64>,
    announce: Option<mpsc::Sender<String>>,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Scheduler {
    pub fn new(announce: Option<mpsc::Sender<String>>) -> Self {
        Self {
            tasks: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(AtomicU64::new(1)),
            announce,
        }
    }

    /// Общая очередь задач, отдельный канал озвучки для голосовой сессии.
    pub fn with_announcer(&self, tx: mpsc::Sender<String>) -> Self {
        Self {
            announce: Some(tx),
            ..self.clone()
        }
    }

    pub fn start<'a>(
        &'a self,
        tools: ToolContext,
        name: String,
        steps: Vec<ScheduledStep>,
        repeat: u32,
        replace: bool,
    ) -> Pin<Box<dyn Future<Output = Result<u64>> + Send + 'a>> {
        Box::pin(async move {
            ensure!(
                !steps.is_empty() && steps.len() <= MAX_STEPS,
                "schedule: укажите от 1 до {MAX_STEPS} шагов"
            );
            ensure!(
                (1..=MAX_REPEATS).contains(&repeat),
                "schedule: repeat должен быть 1..={MAX_REPEATS}"
            );
            for (idx, step) in steps.iter().enumerate() {
                ensure!(
                    step.delay_s.is_finite() && (0.0..=MAX_DELAY_S).contains(&step.delay_s),
                    "schedule: шаг {}: delay_s вне 0..{MAX_DELAY_S}",
                    idx + 1
                );
                let has_tool = step.tool.as_deref().is_some_and(|t| !t.trim().is_empty());
                let has_say = step.say.as_deref().is_some_and(|s| !s.trim().is_empty());
                ensure!(
                    has_tool || has_say,
                    "schedule: шаг {} должен содержать tool и/или say",
                    idx + 1
                );
                if let Some(tool) = step
                    .tool
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    ensure!(
                        !matches!(
                            tool,
                            "schedule" | "wait" | "reset_dialog" | "stop" | "not_for_me"
                        ),
                        "schedule: инструмент {tool} нельзя вызывать внутри фоновой задачи"
                    );
                    ensure!(
                        tools.is_tool_enabled(tool),
                        "schedule: инструмент {tool} недоступен или отключён"
                    );
                    ensure!(
                        step.args.is_object(),
                        "schedule: шаг {}: args должен быть JSON-объектом",
                        idx + 1
                    );
                }
            }

            let name = if name.trim().is_empty() {
                "задача".to_owned()
            } else {
                name.trim().chars().take(80).collect()
            };

            let mut guard = self.tasks.lock().await;
            if replace {
                let key = name.to_lowercase();
                let to_remove: Vec<u64> = guard
                    .iter()
                    .filter(|(_, t)| t.name.to_lowercase() == key)
                    .map(|(id, _)| *id)
                    .collect();
                for id in to_remove {
                    if let Some(old) = guard.remove(&id) {
                        old.abort.abort();
                    }
                }
            }
            if guard.len() >= MAX_ACTIVE_TASKS {
                bail!("schedule: слишком много активных задач (максимум {MAX_ACTIVE_TASKS})");
            }

            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let total_steps = steps.len() * repeat as usize;
            let current_step = Arc::new(AtomicUsize::new(0));
            let step_counter = current_step.clone();
            let tasks = self.tasks.clone();
            let announce = self.announce.clone();
            let task_name = name.clone();

            let handle = tokio::spawn(async move {
                let mut step_no = 0usize;
                let mut failed = 0usize;
                for _ in 0..repeat {
                    for step in &steps {
                        if step.delay_s > 0.0 {
                            tokio::time::sleep(Duration::from_secs_f64(step.delay_s)).await;
                        }
                        step_no += 1;
                        step_counter.store(step_no, Ordering::Release);
                        if let Some(tool) = step
                            .tool
                            .as_deref()
                            .map(str::trim)
                            .filter(|t| !t.is_empty())
                        {
                            let args_str = step.args.to_string();
                            let result = tools.execute(tool, &args_str).await;
                            let error = match result {
                                Err(e) => Some(format!("{e:#}")),
                                Ok(r)
                                    if tool == "smart_home"
                                        && (r.content.contains("Не удалось")
                                            || (step.args["action"] == "set"
                                                && !r.content.starts_with("Готово."))) =>
                                {
                                    Some(r.content)
                                }
                                _ => None,
                            };
                            if let Some(e) = error {
                                tracing::warn!(
                                    "schedule #{id} ({task_name}) шаг {step_no} ({tool}): {e}"
                                );
                                failed += 1;
                                continue;
                            }
                        }
                        if let Some(say) =
                            step.say.as_deref().map(str::trim).filter(|s| !s.is_empty())
                        {
                            if let Some(tx) = &announce {
                                let _ = tx.send(say.to_owned()).await;
                            }
                        }
                    }
                }
                tasks.lock().await.remove(&id);
                if failed > 0 {
                    if let Some(tx) = &announce {
                        let _ = tx.send(format!("В задаче «{task_name}» не выполнено шагов: {failed} из {total_steps}.")).await;
                    }
                }
                tracing::debug!("schedule #{id} ({task_name}) завершена");
            });

            guard.insert(
                id,
                ActiveTask {
                    id,
                    name,
                    total_steps,
                    repeat,
                    current_step,
                    abort: handle.abort_handle(),
                },
            );
            Ok(id)
        })
    }

    pub async fn list(&self) -> Vec<TaskSummary> {
        let guard = self.tasks.lock().await;
        let mut out: Vec<TaskSummary> = guard
            .values()
            .map(|t| TaskSummary {
                id: t.id,
                name: t.name.clone(),
                current_step: t.current_step.load(Ordering::Acquire),
                total_steps: t.total_steps,
                repeat: t.repeat,
            })
            .collect();
        out.sort_by_key(|t| t.id);
        out
    }

    pub async fn cancel_id(&self, id: u64) -> bool {
        let mut guard = self.tasks.lock().await;
        if let Some(task) = guard.remove(&id) {
            task.abort.abort();
            true
        } else {
            false
        }
    }

    pub async fn cancel_by_name(&self, name: &str) -> usize {
        let needle = name.trim().to_lowercase();
        if needle.is_empty() {
            return 0;
        }
        let mut guard = self.tasks.lock().await;
        let ids: Vec<u64> = guard
            .iter()
            .filter(|(_, t)| t.name.to_lowercase().contains(&needle))
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            if let Some(task) = guard.remove(id) {
                task.abort.abort();
            }
        }
        ids.len()
    }

    pub async fn cancel_all(&self) -> usize {
        let mut guard = self.tasks.lock().await;
        let count = guard.len();
        for (_, task) in guard.drain() {
            task.abort.abort();
        }
        count
    }
}

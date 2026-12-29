//! Базовые типы и интерфейс подключаемых агентов Петровича 2.0.
//!
//! Ядро Станции не предполагает, что каждый агент — это LLM с системным промптом.
//! Вместо этого каждый агент объявляет свои возможности ([`AgentCapabilities`]):
//! текстовый диалог, нативный аудиопоток, собственная память, фоновые задачи,
//! инициативные уведомления и вызов инструментов Станции.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use petrovich_control::{AuthorizedToolExecutor, CallerIdentity};
use petrovich_core::config::{AgentConfig, AgentType};
use petrovich_tools::ControlAction;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// Матрица возможностей конкретного агента.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCapabilities {
    /// Поддержка текстового диалога (`send_text`).
    pub text_dialog: bool,
    /// Поддержка нативного голосового потока (`send_audio` → PCM ответ без локальных STT/TTS).
    pub native_voice: bool,
    /// Агент ведёт собственную память на стороне сервиса/шлюза.
    pub own_memory: bool,
    /// Поддержка фоновых длительных задач.
    pub background_tasks: bool,
    /// Поддержка инициативных уведомлений в очередь озвучки Станции.
    pub proactive_notifications: bool,
    /// Агент может нативно вызывать инструменты Станции.
    pub native_tools: bool,
}

/// Состояние подключения / готовности агента.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentConnectionState {
    Ready,
    Connected,
    PairingRequired,
    Unconfigured,
    Busy,
    Error,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentRuntimeStatus {
    pub id: String,
    pub name: String,
    pub kind: AgentType,
    pub active: bool,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    pub state: AgentConnectionState,
    pub capabilities: AgentCapabilities,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Реплика в локальной истории диалога конкретного агента.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentMessage {
    pub role: String,
    pub text: String,
    pub timestamp_s: u64,
}

impl AgentMessage {
    pub fn now(role: impl Into<String>, text: impl Into<String>) -> Self {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self {
            role: role.into(),
            text: text.into(),
            timestamp_s: ts,
        }
    }
}

/// Аудиоданные, возвращённые нативным голосовым агентом (PCM16 mono).
#[derive(Clone, Debug)]
pub struct AgentAudio {
    pub pcm: Vec<i16>,
    pub sample_rate: u32,
}

/// Результат одного обращения к агенту.
#[derive(Clone, Debug, Default)]
pub struct AgentResponse {
    /// Текстовый ответ (или транскрипция голосового ответа).
    pub text: String,
    /// Нативный голосовой ответ (если агент вернул аудио напрямую).
    pub audio: Option<AgentAudio>,
    /// Распознанный текст реплики пользователя (если нативный агент прислал транскрипт).
    pub user_transcript: Option<String>,
    /// Управляющее действие (стоп, сброс диалога и т.д.).
    pub control: Option<ControlAction>,
    /// Открывать ли окно follow-up после ответа.
    pub keep_listening: bool,
    /// Идентификатор запущенной фоновой задачи (если агент перевёл поручение в фон).
    pub background_task_id: Option<String>,
}

/// Инициативное уведомление от фонового агента в очередь озвучки Станции.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentNotification {
    pub agent_id: String,
    pub agent_name: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// Контекст выполнения хода диалога агента.
#[derive(Clone)]
pub struct AgentTurnContext {
    pub executor: AuthorizedToolExecutor,
    pub caller: CallerIdentity,
    pub cancelled: Arc<AtomicBool>,
    pub notifications: mpsc::UnboundedSender<AgentNotification>,
    pub speak: bool,
}

impl AgentTurnContext {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Единый интерфейс любого агента Станции.
#[async_trait]
pub trait Agent: Send + Sync {
    fn id(&self) -> &str;
    fn display_name(&self) -> &str;
    fn kind(&self) -> AgentType;
    fn config(&self) -> &AgentConfig;
    fn capabilities(&self) -> AgentCapabilities;

    /// Текущий статус готовности и детали подключения.
    async fn status(&self) -> AgentRuntimeStatus;

    /// Текстовый диалог (для `petrovichctl ask`, Web UI, MCP, или после STT).
    async fn send_text(&self, ctx: &AgentTurnContext, text: &str) -> Result<AgentResponse>;

    /// Нативный голосовой ход (PCM16 16 кГц моно). По умолчанию возвращает ошибку —
    /// ядро Станции вызывает этот метод только при `capabilities().native_voice == true`.
    async fn send_audio(&self, _ctx: &AgentTurnContext, _pcm_16k: &[i16]) -> Result<AgentResponse> {
        anyhow::bail!(
            "агент '{}' не поддерживает прямой аудиопоток",
            self.display_name()
        )
    }

    /// Локальная история диалога этого агента.
    async fn history(&self) -> Vec<AgentMessage>;

    /// Очистить локальную историю диалога этого агента.
    async fn clear_history(&self) -> Result<()>;

    /// Запустить процедуру сопряжения/авторизации (например, BLE/токен для Muse или статус Codex).
    async fn pair_info(&self) -> Result<serde_json::Value> {
        Ok(serde_json::json!({
            "agent": self.id(),
            "kind": self.kind().as_str(),
            "pairing_required": false,
            "message": "дополнительное сопряжение не требуется",
        }))
    }
}

/// Перекодирование сырого PCM16LE в вектор сэмплов `i16`.
pub fn pcm16le_to_samples(bytes: &[u8]) -> Vec<i16> {
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.chunks_exact(2) {
        out.push(i16::from_le_bytes([chunk[0], chunk[1]]));
    }
    out
}

/// Перекодирование сэмплов `i16` в байты PCM16LE.
pub fn samples_to_pcm16le(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Линейный ресемплер моно PCM16 (достаточен для голосовых 16↔24↔48 кГц потоков на ARMv7).
pub fn resample_mono_i16(input: &[i16], from_rate: u32, to_rate: u32) -> Vec<i16> {
    if input.is_empty() || from_rate == 0 || to_rate == 0 || from_rate == to_rate {
        return input.to_vec();
    }
    let out_len =
        ((input.len() as u64 * u64::from(to_rate)) / u64::from(from_rate)).max(1) as usize;
    let mut out = Vec::with_capacity(out_len);
    let ratio = f64::from(from_rate) / f64::from(to_rate);
    let max_idx = input.len() - 1;
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = (pos.floor() as usize).min(max_idx);
        let next = (idx + 1).min(max_idx);
        let frac = pos - idx as f64;
        let s0 = f64::from(input[idx]);
        let s1 = f64::from(input[next]);
        let sample = (s0 + (s1 - s0) * frac)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
        out.push(sample);
    }
    out
}

/// Локальный обработчик базовых бытовых команд для агентов, чей удалённый
/// протокол ограничивает нативный вызов инструментов (например, `chatgpt_web` или `chatgpt_dot`).
pub async fn try_local_command_fallback(
    ctx: &AgentTurnContext,
    text: &str,
) -> Option<AgentResponse> {
    let lower = text.trim().to_lowercase();
    let clean = lower
        .trim_matches(|c: char| !c.is_alphanumeric() && !c.is_whitespace())
        .trim();
    if clean.is_empty() {
        return None;
    }

    let (tool, args): (&str, serde_json::Value) = match clean {
        "громче" | "сделай громче" | "прибавь громкость" => {
            ("volume", serde_json::json!({"action": "up"}))
        }
        "тише" | "сделай тише" | "убавь громкость" => {
            ("volume", serde_json::json!({"action": "down"}))
        }
        "пауза" | "поставь на паузу" | "останови музыку" => {
            ("music", serde_json::json!({"action": "pause"}))
        }
        "продолжи" | "продолжить" | "включи музыку" => {
            ("music", serde_json::json!({"action": "resume"}))
        }
        "дальше" | "следующий трек" | "следующая песня" => {
            ("music", serde_json::json!({"action": "next"}))
        }
        "назад" | "предыдущий трек" | "предыдущая песня" => {
            ("music", serde_json::json!({"action": "previous"}))
        }
        "стоп" | "хватит" | "замолчи" => {
            return Some(AgentResponse {
                text: String::new(),
                control: Some(ControlAction::StopSpeaking),
                ..AgentResponse::default()
            });
        }
        "включи свет" => (
            "smart_home",
            serde_json::json!({"action": "set", "power": true}),
        ),
        "выключи свет" => (
            "smart_home",
            serde_json::json!({"action": "set", "power": false}),
        ),
        _ => {
            let rest = clean.strip_prefix("громкость ")?;
            let pct = rest.trim().trim_end_matches('%').parse::<i32>().ok()?;
            (
                "volume",
                serde_json::json!({"action": "set", "value": pct.clamp(0, 100)}),
            )
        }
    };

    match ctx
        .executor
        .execute(&ctx.caller, tool, &args.to_string(), false)
        .await
    {
        Ok(out) => Some(AgentResponse {
            text: out.content,
            control: out.control,
            keep_listening: false,
            ..AgentResponse::default()
        }),
        Err(e) => {
            tracing::debug!("локальный fallback для '{tool}' отклонён: {e:#}");
            None
        }
    }
}

/// Строит HTTP-клиент с учётом прокси агента и общего прокси Станции.
pub fn build_http_client(
    agent_proxy: &str,
    default_proxy: &str,
    timeout_ms: u64,
) -> Result<reqwest::Client> {
    let proxy = effective_proxy(agent_proxy, default_proxy);
    let mut builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(timeout_ms))
        .user_agent(format!("petrovich-agents/{}", petrovich_core::VERSION));
    if !proxy.is_empty() {
        builder = builder.proxy(reqwest::Proxy::all(&proxy)?);
    }
    Ok(builder.build()?)
}

pub fn effective_proxy(agent_proxy: &str, default_proxy: &str) -> String {
    let p = if agent_proxy.trim().is_empty() {
        default_proxy.trim()
    } else {
        agent_proxy.trim()
    };
    if petrovich_core::config::is_direct_proxy(p) {
        String::new()
    } else {
        p.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_16k_to_24k_and_48k_cleanly() {
        let input: Vec<i16> = (0..160).map(|i| (i * 100) as i16).collect();
        let at_24k = resample_mono_i16(&input, 16_000, 24_000);
        assert_eq!(at_24k.len(), 240);
        let at_48k = resample_mono_i16(&at_24k, 24_000, 48_000);
        assert_eq!(at_48k.len(), 480);
        assert_eq!(at_48k[0], input[0]);
    }

    #[test]
    fn pcm16le_roundtrips() {
        let samples = vec![0i16, -32768, 32767, 1234, -5678];
        let bytes = samples_to_pcm16le(&samples);
        assert_eq!(pcm16le_to_samples(&bytes), samples);
    }
}

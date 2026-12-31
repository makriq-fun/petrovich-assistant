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
    /// Поддержка непрерывной полнодуплексной Live-сессии (стриминг микрофона в реальном
    /// времени, серверный VAD и естественное перебивание без нарезки на ходы).
    #[serde(default)]
    pub full_duplex: bool,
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
    /// Необязательный канал потоковой отправки PCM16-чанков от нативных голосовых
    /// агентов. Если агент отправляет аудио туда, `AgentResponse.audio` остаётся `None`.
    pub audio_tx: Option<mpsc::UnboundedSender<AgentAudio>>,
}

impl AgentTurnContext {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Событие от полнодуплексной Live-сессии к ядру Станции.
#[derive(Clone, Debug)]
pub enum LiveEvent {
    /// WebSocket-сессия установлена и готова к двустороннему аудиопотоку.
    Connected,
    /// Очередной аудиочанк от модели (PCM16 mono).
    Audio(AgentAudio),
    /// Пользователь перебил модель — нужно мгновенно очистить очередь воспроизведения.
    Interrupted,
    /// Сервер получает речь. Продлевает сеанс, не прерывая воспроизведение.
    InputActivity,
    /// Транскрипция речи пользователя.
    UserTranscript(String),
    /// Модель завершила очередную реплику.
    TurnComplete { text: String },
    /// Управляющее действие от инструмента (сброс диалога, завершение, повтор).
    Control(ControlAction),
    /// Сессия закрыта (инструментом stop, по `goAway`, тайм-ауту или ошибке).
    Closed {
        reason: Option<String>,
        is_error: bool,
    },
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

    /// Непрерывная полнодуплексная голосовая сессия (микрофон → агент → динамик).
    /// Ядро вызывает этот метод только при `capabilities().full_duplex == true`.
    /// `speaker_playing` отражает, идёт ли прямо сейчас вывод звука через динамик
    /// (для защиты от самоперебивания по остаточному эху).
    async fn run_live_duplex(
        &self,
        _ctx: AgentTurnContext,
        _mic_rx: mpsc::Receiver<Vec<i16>>,
        _speaker_playing: Arc<AtomicBool>,
        events_tx: mpsc::UnboundedSender<LiveEvent>,
    ) {
        let _ = events_tx.send(LiveEvent::Closed {
            reason: Some(format!(
                "агент '{}' не поддерживает полнодуплексную Live-сессию",
                self.display_name()
            )),
            is_error: true,
        });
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

pub type AgentWsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Преобразует аргументы вызова инструмента (строку JSON или JSON-объект) в строку JSON.
pub(crate) fn parse_tool_args(val: Option<&serde_json::Value>) -> String {
    match val {
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => s.clone(),
        Some(serde_json::Value::String(_)) | None => "{}".into(),
        Some(other) => other.to_string(),
    }
}

/// Выполняет инструмент с проверкой `UntrustedGuard` (защита от prompt injection)
/// и возвращает `(текст_или_ошибка, управляющее_действие, флаг_ошибки)`.
pub(crate) async fn execute_guarded_tool(
    ctx: &AgentTurnContext,
    guard: &mut petrovich_control::UntrustedGuard,
    name: &str,
    args_json: &str,
) -> (String, Option<ControlAction>, bool) {
    let is_ext = ctx.executor.is_external_tool(name) || ctx.executor.tool_context().is_plugin(name);
    if guard.blocks(name, is_ext) {
        tracing::warn!("инструмент {name} отклонён: в ходе есть внешние данные");
        return (petrovich_control::GUARDED_REFUSAL.to_owned(), None, true);
    }
    match ctx
        .executor
        .execute(&ctx.caller, name, args_json, false)
        .await
    {
        Ok(res) => {
            let content = guard.observe(name, args_json, res.untrusted, res.content);
            (content, res.control, false)
        }
        Err(e) => (format!("Ошибка инструмента {name}: {e:#}"), None, true),
    }
}

/// Потоковый AGC для полнодуплексных Live-сессий (после аппаратного AEC/VQE).
/// Повторный жёсткий гейт лишал пользователя возможности перебить ответ вблизи микрофона.
pub(crate) struct StreamingAgc {
    gain: f32,
}

impl Default for StreamingAgc {
    fn default() -> Self {
        Self { gain: 1.0 }
    }
}

impl StreamingAgc {
    pub(crate) fn process_in_place(&mut self, samples: &mut [i16], playing: bool) {
        if samples.is_empty() {
            return;
        }
        let energy: u64 = samples.iter().map(|&v| i32::from(v).pow(2) as u64).sum();
        let rms = (energy as f32 / samples.len() as f32).sqrt();
        let cap = if playing { 4.0 } else { 12.0 };
        if rms < 60.0 {
            self.gain += (1.0 - self.gain) * 0.1;
            return;
        }
        let desired = (3000.0 / rms).clamp(1.0, cap);
        let alpha = if desired < self.gain { 0.6 } else { 0.45 };
        self.gain = (self.gain + (desired - self.gain) * alpha).min(cap);
        for s in samples {
            *s = (f32::from(*s) * self.gain).round() as i16;
        }
    }
}

/// Подключается к `ws://` / `wss://` напрямую либо через SOCKS5 / HTTP CONNECT прокси.
pub async fn connect_ws(
    url: &str,
    proxy: &str,
    timeout: std::time::Duration,
) -> Result<AgentWsStream> {
    connect_ws_with_headers(url, proxy, timeout, &[]).await
}

/// То же, что [`connect_ws`], но с дополнительными HTTP-заголовками handshake
/// (например, `Authorization`, `ChatGPT-Account-Id`, `OpenAI-Beta`).
pub async fn connect_ws_with_headers(
    url: &str,
    proxy: &str,
    timeout: std::time::Duration,
    headers: &[(String, String)],
) -> Result<AgentWsStream> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};

    let build_request = || -> Result<tokio_tungstenite::tungstenite::handshake::client::Request> {
        let mut req = url
            .into_client_request()
            .map_err(|_| anyhow::anyhow!("некорректный WebSocket URL"))?;
        for (name, value) in headers {
            let hname = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| anyhow::anyhow!("некорректное имя заголовка WS: {name}"))?;
            let mut hval = HeaderValue::from_str(value)
                .map_err(|_| anyhow::anyhow!("некорректное значение заголовка WS: {name}"))?;
            if name.eq_ignore_ascii_case("authorization") {
                hval.set_sensitive(true);
            }
            req.headers_mut().insert(hname, hval);
        }
        Ok(req)
    };

    let proxy = proxy.trim();
    if proxy.is_empty() {
        let req = build_request()?;
        let (ws, _) = tokio::time::timeout(timeout, tokio_tungstenite::connect_async(req))
            .await
            .map_err(|_| anyhow::anyhow!("тайм-аут WebSocket-подключения"))?
            .map_err(|e| anyhow::anyhow!("ошибка WebSocket-подключения: {}", redact_ws_err(&e)))?;
        return Ok(ws);
    }

    let target = url::Url::parse(url).map_err(|_| anyhow::anyhow!("некорректный WebSocket URL"))?;
    let target_host = target
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("WebSocket URL без хоста"))?
        .trim_matches(['[', ']'])
        .to_owned();
    let target_port = target
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("WebSocket URL без порта"))?;

    let proxy_url =
        url::Url::parse(proxy).map_err(|e| anyhow::anyhow!("некорректный URL прокси: {e}"))?;
    let proxy_host = proxy_url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("URL прокси без хоста"))?
        .trim_matches(['[', ']'])
        .to_owned();
    let proxy_port = proxy_url
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("URL прокси без порта"))?;
    let scheme = proxy_url.scheme();

    let user = if proxy_url.username().is_empty() {
        None
    } else {
        Some(proxy_url.username().to_owned())
    };
    let pass = proxy_url.password().map(str::to_owned);
    let req = build_request()?;

    let ws_fut = async {
        let mut tcp = tokio::net::TcpStream::connect((proxy_host.as_str(), proxy_port))
            .await
            .map_err(|e| anyhow::anyhow!("подключение к прокси {proxy_host}:{proxy_port}: {e}"))?;
        let _ = tcp.set_nodelay(true);
        match scheme {
            "socks5" | "socks5h" => {
                socks5_tunnel(
                    &mut tcp,
                    &target_host,
                    target_port,
                    user.as_deref(),
                    pass.as_deref(),
                )
                .await?;
            }
            "http" => {
                http_connect_tunnel(
                    &mut tcp,
                    &target_host,
                    target_port,
                    user.as_deref(),
                    pass.as_deref(),
                )
                .await?;
            }
            other => anyhow::bail!("неподдерживаемая схема прокси для WebSocket: {other}"),
        }
        let (ws, _) = tokio_tungstenite::client_async_tls(req, tcp)
            .await
            .map_err(|e| {
                anyhow::anyhow!("ошибка WebSocket/TLS через прокси: {}", redact_ws_err(&e))
            })?;
        Ok::<_, anyhow::Error>(ws)
    };

    tokio::time::timeout(timeout, ws_fut)
        .await
        .map_err(|_| anyhow::anyhow!("тайм-аут WebSocket-подключения через прокси"))?
}

pub(crate) fn redact_ws_err_str(raw: &str) -> String {
    let mut out = raw.to_owned();
    for needle in ["access_token=", "api_key=", "token=", "key="] {
        let mut result = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find(needle) {
            result.push_str(&rest[..pos + needle.len()]);
            let after = &rest[pos + needle.len()..];
            let end = after
                .find(['&', ' ', '"', '\'', ')', ']', '\r', '\n'])
                .unwrap_or(after.len());
            result.push_str("***");
            rest = &after[end..];
        }
        result.push_str(rest);
        out = result;
    }
    out
}

fn redact_ws_err(err: &tokio_tungstenite::tungstenite::Error) -> String {
    redact_ws_err_str(&err.to_string())
}

async fn socks5_tunnel(
    stream: &mut tokio::net::TcpStream,
    host: &str,
    port: u16,
    user: Option<&str>,
    pass: Option<&str>,
) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let has_auth = user.is_some();
    let greeting: &[u8] = if has_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream.write_all(greeting).await?;

    let mut resp = [0u8; 2];
    stream.read_exact(&mut resp).await?;
    if resp[0] != 0x05 {
        anyhow::bail!("SOCKS5: неверная версия ответа {}", resp[0]);
    }
    match resp[1] {
        0x00 => {}
        0x02 => {
            let u = user.unwrap_or("").as_bytes();
            let p = pass.unwrap_or("").as_bytes();
            if u.len() > 255 || p.len() > 255 {
                anyhow::bail!("SOCKS5: логин или пароль длиннее 255 байт");
            }
            let mut auth = Vec::with_capacity(3 + u.len() + p.len());
            auth.push(0x01);
            auth.push(u.len() as u8);
            auth.extend_from_slice(u);
            auth.push(p.len() as u8);
            auth.extend_from_slice(p);
            stream.write_all(&auth).await?;
            let mut aresp = [0u8; 2];
            stream.read_exact(&mut aresp).await?;
            if aresp[1] != 0x00 {
                anyhow::bail!("SOCKS5: ошибка аутентификации ({})", aresp[1]);
            }
        }
        other => anyhow::bail!("SOCKS5: неподдерживаемый метод аутентификации ({other})"),
    }

    let mut req = Vec::with_capacity(7 + host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            std::net::IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        let h = host.as_bytes();
        if h.len() > 255 {
            anyhow::bail!("SOCKS5: имя хоста длиннее 255 байт");
        }
        req.push(0x03);
        req.push(h.len() as u8);
        req.extend_from_slice(h);
    }
    req.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&req).await?;

    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr).await?;
    if hdr[0] != 0x05 || hdr[1] != 0x00 {
        anyhow::bail!("SOCKS5 CONNECT к {host}:{port} отклонён (код {})", hdr[1]);
    }
    match hdr[3] {
        0x01 => {
            let mut skip = [0u8; 6];
            stream.read_exact(&mut skip).await?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            let mut skip = vec![0u8; len[0] as usize + 2];
            stream.read_exact(&mut skip).await?;
        }
        0x04 => {
            let mut skip = [0u8; 18];
            stream.read_exact(&mut skip).await?;
        }
        other => anyhow::bail!("SOCKS5: неизвестный тип адреса ответа ({other})"),
    }
    Ok(())
}

async fn http_connect_tunnel(
    stream: &mut tokio::net::TcpStream,
    host: &str,
    port: u16,
    user: Option<&str>,
    pass: Option<&str>,
) -> Result<()> {
    use base64::Engine;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(u) = user {
        let creds = format!("{u}:{}", pass.unwrap_or(""));
        let b64 = base64::engine::general_purpose::STANDARD.encode(creds.as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {b64}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;

    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() >= 8192 {
            anyhow::bail!("HTTP CONNECT: слишком длинный заголовок ответа прокси");
        }
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            anyhow::bail!("HTTP CONNECT: прокси закрыл соединение");
        }
        buf.push(byte[0]);
    }
    let header = String::from_utf8_lossy(&buf);
    let status_line = header.lines().next().unwrap_or("");
    if !status_line.contains(" 200") {
        anyhow::bail!("HTTP CONNECT к {authority} отклонён: {status_line}");
    }
    Ok(())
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

    #[test]
    fn redacts_all_secret_query_params() {
        let raw = "wss://x?key=secret1&api_key=secret2&token=secret3&ok=1 retry key=secret4";
        let red = redact_ws_err_str(raw);
        for s in ["secret1", "secret2", "secret3", "secret4"] {
            assert!(!red.contains(s), "{red}");
        }
        assert!(red.contains("ok=1"), "{red}");
    }

    #[test]
    fn streaming_agc_keeps_barge_in_and_does_not_boost_noise() {
        let mut agc = StreamingAgc::default();
        for playing in [true, false] {
            let mut quiet = [18; 640];
            agc.process_in_place(&mut quiet, playing);
            assert_eq!(quiet, [18; 640]);
            let mut voice = [220; 640];
            agc.process_in_place(&mut voice, playing);
            assert!(voice[0] > 220);
            if playing {
                assert!(voice[0] <= 880);
            }
        }
        agc.process_in_place(&mut [], false);
    }
}

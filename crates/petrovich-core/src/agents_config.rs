//! Конфигурация агентов, MCP и модели разрешений (Петрович 2.0).
//!
//! Все новые секции опциональны и имеют безопасные значения по умолчанию,
//! поэтому существующие конфиги v2 продолжают работать без изменений.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::errors::ConfigError;

/// Уровень разрешений для агента или удалённого клиента управления.
///
/// Администрирование операционной системы остаётся в отдельном проекте Bridge;
/// уровень `Admin` здесь относится только к расширенному управлению самим
/// демоном `petrovichd` (перезагрузка конфига, плагины, `run_code` с явным
/// разрешением).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum PermissionTier {
    /// Музыка, YouTube, громкость, таймеры, будильники, время, погода, эмоции, уведомления.
    #[default]
    User,
    /// Всё из `User` + умный дом, Bluetooth, сценарии, расписание, память, веб-поиск,
    /// управление агентами, история, настройки, диагностика и MCP-инструменты.
    StationControl,
    /// Всё из `StationControl` + `run_code`, перезагрузка конфигурации/плагинов и
    /// опасные действия (если они явно не требуют подтверждения).
    Admin,
}

impl PermissionTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::StationControl => "station_control",
            Self::Admin => "admin",
        }
    }
}

/// Тонкие настройки разрешений конкретного агента или внешнего клиента.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionRuleConfig {
    /// Базовый уровень доступа (`user`, `station_control`, `admin`).
    pub tier: PermissionTier,
    /// Явно разрешённые инструменты сверх уровня (или `"*"` для всех инструментов уровня).
    pub allow_tools: Vec<String>,
    /// Явно запрещённые инструменты (имеют приоритет над `allow_tools` и уровнем).
    pub deny_tools: Vec<String>,
    /// Инструменты, требующие явного подтверждения владельца перед запуском.
    pub require_confirmation: Vec<String>,
}

/// Общая политика доступа к инструментам и управлению Станцией (`[control]`).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ControlConfig {
    /// Уровень доступа по умолчанию для команд `execute` из Web UI / HTTP API.
    pub remote_tier: PermissionTier,
    /// Уровень доступа по умолчанию для локального Unix-сокета (`petrovichctl`).
    pub ipc_tier: PermissionTier,
    /// Инструменты, всегда требующие подтверждения для внешних/удалённых вызовов.
    pub require_confirmation: Vec<String>,
    /// Индивидуальные правила доступа по имени клиента (например, Web UI или MCP-клиент).
    pub clients: BTreeMap<String, PermissionRuleConfig>,
}

impl Default for ControlConfig {
    fn default() -> Self {
        Self {
            remote_tier: PermissionTier::StationControl,
            ipc_tier: PermissionTier::Admin,
            require_confirmation: Vec::new(),
            clients: BTreeMap::new(),
        }
    }
}

/// Тип подключаемого агента.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentType {
    /// Встроенный Петрович (STT → LLM + инструменты → TTS).
    #[default]
    Builtin,
    /// Прямой нативный клиент OpenAI Dot (голос/чат через внутренний протокол ChatGPT).
    ChatgptDot,
    /// Meta Muse через протокол Muse Gadget SDK (устройство + команды + голос).
    MuseGadget,
    /// OpenAI GPT-Live / Realtime API (api_key, codex, chatgpt_web).
    OpenaiLive,
    /// Google Gemini Multimodal Live API (только по API-ключу).
    GeminiLive,
    /// Nous Research Hermes Agent (локальный/облачный OpenAI-совместимый или gateway endpoint).
    Hermes,
    /// OpenClaw Gateway (HTTP OpenAI-compatible и/или WebSocket Gateway).
    Openclaw,
}

impl AgentType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::ChatgptDot => "chatgpt_dot",
            Self::MuseGadget => "muse_gadget",
            Self::OpenaiLive => "openai_live",
            Self::GeminiLive => "gemini_live",
            Self::Hermes => "hermes",
            Self::Openclaw => "openclaw",
        }
    }
}

/// Способ авторизации для `openai_live`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiLiveAuth {
    /// Официальный OpenAI Realtime API по ключу (`OPENAI_API_KEY`).
    #[default]
    ApiKey,
    /// Подписка ChatGPT через учётные данные Codex (`auth.json` или OAuth-токен).
    Codex,
    /// Подписка ChatGPT через веб-сессию (`chatgpt.com`).
    ChatgptWeb,
}

impl OpenAiLiveAuth {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ApiKey => "api_key",
            Self::Codex => "codex",
            Self::ChatgptWeb => "chatgpt_web",
        }
    }
}

/// Транспорт агента (для Dot и OpenClaw).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTransport {
    /// Предпочтительный нативный транспорт адаптера.
    #[default]
    Native,
    /// HTTP REST / SSE.
    Http,
    /// WebSocket.
    Websocket,
}

/// Конфигурация одного агента (`[agents.<id>]`).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    /// Тип адаптера агента.
    #[serde(rename = "type")]
    pub kind: AgentType,
    /// Включён ли агент (выключенные агенты не инициализируются и не тратят память).
    pub enabled: bool,
    /// Отображаемое имя агента (используется в панели, уведомлениях и голосовом обращении).
    pub name: String,
    /// Дополнительные имена/обращения для голосового переключения («Муся», «Дот», «Джарвис»).
    pub aliases: Vec<String>,
    /// Цвет кольца LED в HEX (`#36C98D`), отображаемый при активности агента.
    pub color: Option<String>,
    /// Голос агента (`"native"` для встроенного голоса модели либо имя голоса TTS).
    pub voice: Option<String>,
    /// Индивидуальный системный промпт / инструкции агента.
    pub system_prompt: Option<String>,
    /// Прокси агента; пусто — общий `[network] proxy`, `"direct"` — напрямую.
    pub proxy: String,
    /// Права доступа агента к инструментам Станции.
    pub permissions: PermissionRuleConfig,

    // --- Параметры провайдеров и протоколов ---
    /// Способ авторизации (для `openai_live`: `api_key`, `codex`, `chatgpt_web`).
    pub auth: OpenAiLiveAuth,
    /// Транспорт (`native`, `http`, `websocket`).
    pub transport: AgentTransport,
    /// Имя модели (например, `gpt-realtime`, `gemini-2.5-flash-native-audio-preview-12-2025`).
    pub model: String,
    /// Базовый HTTP(S) URL сервиса (OpenAI, ChatGPT, Muse API, Hermes, OpenClaw).
    pub base_url: String,
    /// WebSocket URL (для Realtime/Gemini Live/Muse Link/OpenClaw Gateway).
    pub ws_url: String,
    /// Переменная `secrets.env` с основным API-ключом или токеном.
    pub api_key_env: String,
    /// Запасные переменные `secrets.env` для ротации API-ключей.
    pub api_key_envs: Vec<String>,
    /// Переменная `secrets.env` с токеном сессии / доступом (ChatGPT Web, Dot, Muse, OpenClaw).
    pub session_token_env: String,
    /// Путь к файлу авторизации Codex (`auth.json`) на Станции.
    pub codex_auth_path: Option<PathBuf>,
    /// Идентификатор аккаунта ChatGPT (для `chatgpt_dot` и `codex`).
    pub account_id: String,
    /// Идентификатор персонального Dot (формат `<dot_id>` или `<owner>~<dot_id>`).
    pub dot_id: String,
    /// Идентификатор устройства / гаджета (для `muse_gadget`, по умолчанию `petrovich-mini2`).
    pub device_id: String,
    /// Имя модели устройства в протоколе Muse Gadget (`[a-z0-9-]{1,64}`).
    pub device_model_id: String,
    /// Включить ли BLE-сопряжение для `muse_gadget`.
    pub ble_pairing: bool,
    /// Идентификатор целевого агента на удалённом шлюзе (OpenClaw / Hermes).
    pub remote_agent_id: String,
    /// Использовать ли локальный обработчик бытовых команд как fallback при ограничениях протокола.
    pub local_command_fallback: bool,
    /// Тайм-аут одного запроса/соединения, мс.
    pub timeout_ms: u64,
    /// Максимальное число реплик в локальной истории агента.
    pub history_turns: usize,
    /// Настройка thinking/reasoning effort для ChatGPT Wingman (`instant`, `extended`, `disabled`).
    pub thinking_effort: String,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            kind: AgentType::Builtin,
            enabled: true,
            name: String::new(),
            aliases: Vec::new(),
            color: None,
            voice: None,
            system_prompt: None,
            proxy: String::new(),
            permissions: PermissionRuleConfig {
                tier: PermissionTier::StationControl,
                ..PermissionRuleConfig::default()
            },
            auth: OpenAiLiveAuth::ApiKey,
            transport: AgentTransport::Native,
            model: String::new(),
            base_url: String::new(),
            ws_url: String::new(),
            api_key_env: String::new(),
            api_key_envs: Vec::new(),
            session_token_env: String::new(),
            codex_auth_path: None,
            account_id: String::new(),
            dot_id: String::new(),
            device_id: "petrovich-mini2".into(),
            device_model_id: "petrovich-station-mini2".into(),
            ble_pairing: false,
            remote_agent_id: String::new(),
            local_command_fallback: true,
            timeout_ms: 45_000,
            history_turns: 12,
            thinking_effort: "extended".into(),
        }
    }
}

/// Конфигурация менеджера агентов (`[agents]`).
///
/// Пример:
/// ```toml
/// [agents]
/// default = "petrovich"
///
/// [agents.petrovich]
/// type = "builtin"
/// name = "Петрович"
/// color = "#36C98D"
///
/// [agents.muse]
/// type = "muse_gadget"
/// name = "Муся"
/// color = "#628BFF"
/// voice = "native"
/// session_token_env = "MUSE_DEVICE_TOKEN"
/// ```
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct AgentsConfig {
    /// Идентификатор активного агента по умолчанию (`"petrovich"`).
    pub default: String,
    /// Разрешить переключение и обращение к агентам по имени/псевдониму голосом.
    pub voice_routing: bool,
    /// Разрешить фоновым агентам присылать инициативные голосовые уведомления.
    pub proactive_notifications: bool,
    /// Максимальное число одновременных фоновых задач агентов.
    pub max_background_tasks: usize,
    /// Описания подключённых агентов: `[agents.<id>]`.
    #[serde(flatten)]
    pub entries: BTreeMap<String, AgentConfig>,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            default: "petrovich".into(),
            voice_routing: true,
            proactive_notifications: true,
            max_background_tasks: 8,
            entries: BTreeMap::new(),
        }
    }
}

impl AgentsConfig {
    /// Возвращает эффективную карту агентов: всегда гарантирует наличие
    /// встроенного агента `petrovich`, если пользователь не задал другой `builtin`.
    pub fn effective_entries(&self) -> BTreeMap<String, AgentConfig> {
        let mut map = self.entries.clone();
        let has_default = map.contains_key(&self.default);
        let has_builtin = map.values().any(|a| a.kind == AgentType::Builtin);
        if !has_default && self.default == "petrovich" && !has_builtin {
            map.insert(
                "petrovich".into(),
                AgentConfig {
                    kind: AgentType::Builtin,
                    enabled: true,
                    name: "Петрович".into(),
                    aliases: vec!["петрович".into(), "станция".into()],
                    color: Some("#36C98D".into()),
                    permissions: PermissionRuleConfig {
                        tier: PermissionTier::Admin,
                        ..PermissionRuleConfig::default()
                    },
                    ..AgentConfig::default()
                },
            );
        }
        // Заполняем читаемые имена по умолчанию.
        for (id, cfg) in &mut map {
            if cfg.name.trim().is_empty() {
                cfg.name = default_agent_name(id, cfg.kind);
            }
            if cfg.color.is_none() {
                cfg.color = Some(default_agent_color(cfg.kind).to_owned());
            }
        }
        map
    }
}

fn default_agent_name(id: &str, kind: AgentType) -> String {
    match kind {
        AgentType::Builtin if id != "petrovich" => id.to_owned(),
        AgentType::Builtin => "Петрович".into(),
        AgentType::ChatgptDot => "Дот".into(),
        AgentType::MuseGadget => "Муся".into(),
        AgentType::OpenaiLive => "GPT Live".into(),
        AgentType::GeminiLive => "Gemini Live".into(),
        AgentType::Hermes => "Hermes".into(),
        AgentType::Openclaw => "OpenClaw".into(),
    }
}

fn default_agent_color(kind: AgentType) -> &'static str {
    match kind {
        AgentType::Builtin => "#36C98D",
        AgentType::MuseGadget => "#628BFF",
        AgentType::ChatgptDot => "#FFFFFF",
        AgentType::OpenaiLive => "#A078FF",
        AgentType::GeminiLive => "#FFB340",
        AgentType::Hermes => "#38BDF8",
        AgentType::Openclaw => "#F97316",
    }
}

/// Транспорт внешнего MCP-сервера для MCP-клиента Петровича.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum McpClientTransport {
    /// Streamable HTTP (JSON-RPC 2.0 по POST).
    #[default]
    Http,
    /// Локальный процесс по stdin/stdout (JSON-RPC 2.0 по строкам).
    Stdio,
}

/// Настройки встроенного MCP-сервера Петровича (`[mcp.server]`).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpServerConfig {
    /// Включить встроенный MCP-сервер (Streamable HTTP `/mcp`). Выключен по умолчанию.
    pub enabled: bool,
    /// Адрес прослушивания: `"127.0.0.1:8081"` или `"0.0.0.0:8081"`.
    pub bind: String,
    /// Переменная `secrets.env` с Bearer-токеном доступа; обязательна вне loopback.
    pub token_env: String,
    /// Уровень разрешений по умолчанию для подключившихся MCP-клиентов.
    pub permission_tier: PermissionTier,
    /// Имя клиента в `[control.clients.<name>]` для тонкой настройки прав MCP-сервера.
    pub client_id: String,
    /// Предоставлять ли управляющие инструменты Станции (`station_say`, `station_ask`, `station_agents_*`).
    pub expose_station_controls: bool,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: "127.0.0.1:8081".into(),
            token_env: "PETROVICH_MCP_TOKEN".into(),
            permission_tier: PermissionTier::StationControl,
            client_id: "mcp_server".into(),
            expose_station_controls: true,
        }
    }
}

/// Настройки одного внешнего MCP-сервера для MCP-клиента (`[mcp.clients.<name>]`).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpClientConfig {
    /// Включён ли данный MCP-сервер.
    pub enabled: bool,
    /// Транспорт: `http` (Streamable HTTP) или `stdio`.
    pub transport: McpClientTransport,
    /// URL MCP-сервера для `transport = "http"` (например, `https://host/mcp` или `http://192.168.1.10:3000/mcp`).
    pub url: String,
    /// Разрешить открытый HTTP в локальной сети (для агентов/серверов на домашнем ПК в LAN).
    pub allow_lan_http: bool,
    /// Команда запуска для `transport = "stdio"`.
    pub command: Vec<String>,
    /// Дополнительные переменные окружения для `stdio` (имя → значение).
    pub env: BTreeMap<String, String>,
    /// Переменная `secrets.env` с Bearer-токеном для `http`.
    pub token_env: String,
    /// Дополнительные HTTP-заголовки.
    pub headers: BTreeMap<String, String>,
    /// Префикс имён инструментов; пусто — `mcp_<имя_сервера>_`.
    pub tool_prefix: Option<String>,
    /// Прокси для HTTP-транспорта; пусто — общий `[network] proxy`, `"direct"` — напрямую.
    pub proxy: String,
    /// Тайм-аут инициализации и вызова инструмента, мс.
    pub timeout_ms: u64,
    /// Помечать ли ответы этого MCP-сервера как недоверенные внешние данные.
    pub untrusted: bool,
}

impl Default for McpClientConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            transport: McpClientTransport::Http,
            url: String::new(),
            allow_lan_http: false,
            command: Vec::new(),
            env: BTreeMap::new(),
            token_env: String::new(),
            headers: BTreeMap::new(),
            tool_prefix: None,
            proxy: String::new(),
            timeout_ms: 15_000,
            untrusted: true,
        }
    }
}

/// Секция `[mcp]` — встроенный MCP-сервер и внешние MCP-клиенты.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    pub server: McpServerConfig,
    pub clients: BTreeMap<String, McpClientConfig>,
}

/// Разбирает HEX-цвет `#RRGGBB` или `RRGGBB` в RGB.
pub fn parse_hex_color(raw: &str) -> Option<[u8; 3]> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn is_private_or_loopback_host(host: &str) -> bool {
    if host == "localhost" || host == "127.0.0.1" || host == "::1" || host.ends_with(".local") {
        return true;
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
            std::net::IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
        };
    }
    false
}

fn validate_endpoint_url(
    field: &str,
    value: &str,
    allow_ws: bool,
    allow_lan_plain: bool,
) -> std::result::Result<(), ConfigError> {
    let url = Url::parse(value)
        .map_err(|e| ConfigError::Invalid(format!("{field}: неверный URL: {e}")))?;
    let host = url
        .host_str()
        .ok_or_else(|| ConfigError::Invalid(format!("{field}: нет хоста")))?;
    let loopback =
        host == "localhost" || host == "127.0.0.1" || host == "::1" || host.ends_with(".localhost");
    let plain_allowed = loopback || (allow_lan_plain && is_private_or_loopback_host(host));
    match url.scheme() {
        "https" => Ok(()),
        "wss" if allow_ws => Ok(()),
        "http" if plain_allowed => Ok(()),
        "ws" if allow_ws && plain_allowed => Ok(()),
        "http" | "ws" => Err(ConfigError::Invalid(format!(
            "{field}: незашифрованное соединение запрещено вне loopback{}",
            if allow_lan_plain { "/LAN" } else { "" }
        ))),
        other => Err(ConfigError::Invalid(format!(
            "{field}: схема {other} не поддерживается"
        ))),
    }
}

pub(crate) fn validate_agents_and_mcp(
    agents: &AgentsConfig,
    mcp: &McpConfig,
    proxy_ok: impl Fn(&str) -> bool,
) -> std::result::Result<(), ConfigError> {
    let invalid = |m: String| Err(ConfigError::Invalid(m));
    if !is_valid_id(&agents.default) {
        return invalid("agents.default должен содержать 1..64 символов [a-zA-Z0-9_-]".into());
    }
    if agents.max_background_tasks == 0 || agents.max_background_tasks > 64 {
        return invalid("agents.max_background_tasks должен быть 1..64".into());
    }

    let effective = agents.effective_entries();
    if !effective.contains_key(&agents.default) {
        return invalid(format!(
            "agents.default='{}' не найден среди настроенных агентов",
            agents.default
        ));
    }

    for (id, agent) in &agents.entries {
        if !is_valid_id(id) {
            return invalid(format!(
                "agents.{id}: недопустимый идентификатор (только ASCII буквы, цифры, '_' и '-')"
            ));
        }
        if let Some(color) = &agent.color {
            if parse_hex_color(color).is_none() {
                return invalid(format!(
                    "agents.{id}.color: ожидается HEX-цвет вида #RRGGBB, получено '{color}'"
                ));
            }
        }
        if !agent.proxy.trim().is_empty() && !proxy_ok(&agent.proxy) {
            return invalid(format!(
                "agents.{id}.proxy должен начинаться с socks5h://, socks5://, http://, https:// или быть \"direct\""
            ));
        }
        if agent.timeout_ms < 1_000 || agent.timeout_ms > 600_000 {
            return invalid(format!(
                "agents.{id}.timeout_ms должен быть в диапазоне 1000..600000"
            ));
        }
        if agent.api_key_envs.iter().any(|e| e.trim().is_empty()) {
            return invalid(format!("agents.{id}.api_key_envs содержит пустое имя"));
        }
        let allow_lan = matches!(agent.kind, AgentType::Hermes | AgentType::Openclaw);
        if !agent.base_url.trim().is_empty() {
            validate_endpoint_url(
                &format!("agents.{id}.base_url"),
                agent.base_url.trim(),
                false,
                allow_lan,
            )?;
        }
        if !agent.ws_url.trim().is_empty() {
            validate_endpoint_url(
                &format!("agents.{id}.ws_url"),
                agent.ws_url.trim(),
                true,
                allow_lan,
            )?;
        }
        if agent.kind == AgentType::GeminiLive && agent.auth != OpenAiLiveAuth::ApiKey {
            return invalid(format!(
                "agents.{id}: gemini_live поддерживает только авторизацию по API-ключу (auth = \"api_key\")"
            ));
        }
        if agent.kind == AgentType::MuseGadget {
            let model_ok = (1..=64).contains(&agent.device_model_id.len())
                && agent
                    .device_model_id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            if !model_ok {
                return invalid(format!(
                    "agents.{id}.device_model_id должен состоять из 1..64 строчных ASCII-символов, цифр и '-'"
                ));
            }
        }
    }

    if mcp.server.enabled && mcp.server.bind.trim().is_empty() {
        return invalid("mcp.server.bind пуст".into());
    }

    for (name, client) in &mcp.clients {
        if !is_valid_id(name) {
            return invalid(format!("mcp.clients.{name}: недопустимое имя сервера"));
        }
        if !client.enabled {
            continue;
        }
        if client.timeout_ms < 500 || client.timeout_ms > 300_000 {
            return invalid(format!(
                "mcp.clients.{name}.timeout_ms должен быть 500..300000"
            ));
        }
        if !client.proxy.trim().is_empty() && !proxy_ok(&client.proxy) {
            return invalid(format!(
                "mcp.clients.{name}.proxy должен быть корректным URL прокси или \"direct\""
            ));
        }
        match client.transport {
            McpClientTransport::Http => {
                if client.url.trim().is_empty() {
                    return invalid(format!(
                        "mcp.clients.{name}.url обязателен для transport=http"
                    ));
                }
                validate_endpoint_url(
                    &format!("mcp.clients.{name}.url"),
                    client.url.trim(),
                    false,
                    client.allow_lan_http,
                )?;
            }
            McpClientTransport::Stdio => {
                if client.command.is_empty() || client.command[0].trim().is_empty() {
                    return invalid(format!(
                        "mcp.clients.{name}.command обязателен для transport=stdio"
                    ));
                }
            }
        }
    }

    Ok(())
}

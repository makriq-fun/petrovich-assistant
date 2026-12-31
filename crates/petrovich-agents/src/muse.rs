//! Адаптер Meta Muse через протокол Muse Gadget SDK на Rust (`type = "muse_gadget"`).
//!
//! Опирается на официальную спецификацию `meta/muse-gadget-sdk`:
//! - Device API (`https://api.muse.ai`): `/fetch_vms`, `/device_token/refresh`, `/vm/wake`
//!   с проверкой same-origin для любых перенаправлений и ротацией токена устройства;
//! - Gadget Link API: `/api/gadget/me`, `/chat/stream` (потоковый диалог),
//!   регистрация команд устройства (`link.register`: `station.volume`, `station.music`,
//!   `station.timer`, `station.smart_home`, `station.say` и др.) и обработка входящих
//!   вызовов команд через единый [`AuthorizedToolExecutor`];
//! - помощник первичного сопряжения (SDK-токен / BLE BlueZ GATT проверка).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use petrovich_control::{frame_untrusted, AuthorizedToolExecutor, CallerIdentity};
use petrovich_core::config::{AgentConfig, AgentType};
use petrovich_core::Secrets;
use petrovich_tools::ControlAction;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{Notify, RwLock};
use url::Url;

use crate::muse_ble::{
    is_sdk_token, MuseIdentity, PairingSession, ProvisionCredentials, SERVICE_UUID,
};
use crate::muse_bluez::{run_ble_pairing_server, BlePairingHandle, BlePairingOutcome};
use crate::types::{
    build_http_client, Agent, AgentCapabilities, AgentConnectionState, AgentMessage, AgentResponse,
    AgentRuntimeStatus, AgentTurnContext,
};

pub const DEFAULT_MUSE_API_BASE: &str = "https://api.muse.ai";
pub const MUSE_FETCH_VMS_PATH: &str = "/fetch_vms";
pub const MUSE_REFRESH_TOKEN_PATH: &str = "/device_token/refresh";
pub const MUSE_WAKE_VM_PATH: &str = "/vm/wake";
pub const MUSE_GADGET_ME_PATH: &str = "/api/gadget/me";
pub const MUSE_CHAT_STREAM_PATH: &str = "/chat/stream";

/// Сравнение origin (scheme + host + port) аналогично `muse_api.same_origin`.
pub fn same_origin(a: &str, b: &str) -> bool {
    let Ok(ua) = Url::parse(a) else {
        return false;
    };
    let Ok(ub) = Url::parse(b) else {
        return false;
    };
    ua.scheme().eq_ignore_ascii_case(ub.scheme())
        && ua.host_str().map(str::to_ascii_lowercase) == ub.host_str().map(str::to_ascii_lowercase)
        && ua.port_or_known_default() == ub.port_or_known_default()
}

/// Информация об арендованной VM Муси, полученная из `/fetch_vms`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MuseVmLease {
    pub vm_id: String,
    pub link_url: String,
    #[serde(default)]
    pub status: String,
}

/// Описание команды гаджета в формате Muse Gadget SDK (`link.register`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MuseGadgetCommandSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct MusePersistedState {
    device_token: Option<String>,
    refresh_token: Option<String>,
    muse_name: Option<String>,
    username: Option<String>,
    node_id: Option<String>,
    identity_mac: Option<String>,
    api_url_v2: Option<String>,
    noise_host: Option<String>,
    preferred_vm_id: Option<String>,
    vm: Option<MuseVmLease>,
}

pub struct MuseGadgetAgent {
    id: String,
    cfg: AgentConfig,
    api_base: String,
    sdk_token: Option<String>,
    identity: MuseIdentity,
    http: reqwest::Client,
    state_path: Option<PathBuf>,
    state: Arc<RwLock<MusePersistedState>>,
    ble_handle: Arc<RwLock<Option<BlePairingHandle>>>,
    ble_last_error: Arc<RwLock<Option<String>>>,
    history: RwLock<Vec<AgentMessage>>,
}

impl MuseGadgetAgent {
    pub fn new(
        id: impl Into<String>,
        cfg: AgentConfig,
        default_proxy: &str,
        secrets: &Secrets,
        state_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let id = id.into();
        let api_base = if cfg.base_url.trim().is_empty() {
            DEFAULT_MUSE_API_BASE.to_owned()
        } else {
            cfg.base_url.trim().trim_end_matches('/').to_owned()
        };
        let http = build_http_client(&cfg.proxy, default_proxy, cfg.timeout_ms)?;
        let state_path = state_dir.map(|d| d.join(format!("muse_{id}.json")));

        let mut persisted = state_path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<MusePersistedState>(&s).ok())
            .unwrap_or_default();

        // Отделяем SDK-токен (mgst_...) для BLE-сопряжения от рабочего device_token.
        let mut sdk_token = None;
        for env_name in [cfg.session_token_env.trim(), cfg.api_key_env.trim()] {
            if env_name.is_empty() {
                continue;
            }
            if let Some(tok) = secrets
                .get(env_name)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if is_sdk_token(tok) {
                    if sdk_token.is_none() {
                        sdk_token = Some(tok.to_owned());
                    }
                } else if persisted.device_token.is_none() {
                    persisted.device_token = Some(tok.to_owned());
                }
            }
        }

        let identity = match persisted
            .identity_mac
            .as_deref()
            .filter(|m| MuseIdentity::is_valid_mac(m))
        {
            Some(mac) => MuseIdentity {
                mac: mac.to_owned(),
            },
            None => {
                let gen = MuseIdentity::generate();
                persisted.identity_mac = Some(gen.mac.clone());
                if let Some(path) = &state_path {
                    let _ = petrovich_core::jsonfile::write_atomic(path, &persisted);
                }
                gen
            }
        };

        Ok(Self {
            id,
            cfg,
            api_base,
            sdk_token,
            identity,
            http,
            state_path,
            state: Arc::new(RwLock::new(persisted)),
            ble_handle: Arc::new(RwLock::new(None)),
            ble_last_error: Arc::new(RwLock::new(None)),
            history: RwLock::new(Vec::new()),
        })
    }

    async fn effective_api_base(&self) -> String {
        let st = self.state.read().await;
        st.api_url_v2
            .as_deref()
            .map(str::trim)
            .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
            .map(|s| s.trim_end_matches('/').to_owned())
            .unwrap_or_else(|| self.api_base.clone())
    }

    /// Запускает окно BLE-сопряжения (BlueZ GATT + LE-реклама) в фоне.
    ///
    /// Если устройство уже сопряжено или окно уже открыто, ничего заново не запускает.
    pub async fn start_ble_pairing(&self, timeout: Duration) -> Result<Value> {
        if self.state.read().await.device_token.is_some() {
            return Ok(json!({
                "status": "already_paired",
                "ble_name": self.identity.ble_name(),
                "node_id": self.identity.setup_node_id(),
            }));
        }
        {
            let guard = self.ble_handle.read().await;
            if let Some(h) = guard.as_ref() {
                return Ok(json!({
                    "status": "active",
                    "ble_name": h.ble_name(),
                    "node_id": h.node_id(),
                    "service_uuid": SERVICE_UUID,
                }));
            }
        }
        if !std::path::Path::new("/sys/class/bluetooth/hci0").exists() {
            bail!("Bluetooth-адаптер (hci0) не найден");
        }

        let ble_name = self.identity.ble_name();
        let node_id = self.identity.setup_node_id();
        let stop = Arc::new(Notify::new());
        let handle = BlePairingHandle::new(ble_name.clone(), node_id.clone(), stop.clone());
        *self.ble_handle.write().await = Some(handle);
        *self.ble_last_error.write().await = None;

        let pairing = PairingSession::new(
            &self.identity,
            env!("CARGO_PKG_VERSION"),
            self.sdk_token.clone(),
        );
        let http = self.http.clone();
        let fallback_api = self.api_base.clone();
        let state = self.state.clone();
        let state_path = self.state_path.clone();
        let node_id_saved = node_id.clone();

        let on_provision: crate::muse_bluez::ProvisionCallback =
            Arc::new(move |creds: ProvisionCredentials| {
                let http = http.clone();
                let fallback_api = fallback_api.clone();
                let state = state.clone();
                let state_path = state_path.clone();
                let node_id_saved = node_id_saved.clone();
                Box::pin(async move {
                    let api_root = if creds.api_url_v2.starts_with("https://") {
                        creds.api_url_v2.trim_end_matches('/').to_owned()
                    } else {
                        fallback_api
                    };
                    let url = format!("{api_root}{MUSE_FETCH_VMS_PATH}");
                    let resp = http
                        .get(&url)
                        .bearer_auth(&creds.access_token)
                        .timeout(Duration::from_secs(15))
                        .send()
                        .await
                        .map_err(|e| {
                            tracing::warn!("Muse BLE verify /fetch_vms: {e:#}");
                            "auth_failed"
                        })?;
                    if !resp.status().is_success() {
                        tracing::warn!("Muse BLE verify /fetch_vms: HTTP {}", resp.status());
                        return Err("auth_failed");
                    }
                    let body: Value = resp.json().await.map_err(|_| "auth_failed")?;
                    let lease = parse_vm_lease(&body, &api_root).ok();

                    let snapshot = {
                        let mut st = state.write().await;
                        st.device_token = Some(creds.access_token);
                        st.refresh_token = Some(creds.refresh_token);
                        st.username = if creds.username.is_empty() {
                            None
                        } else {
                            Some(creds.username)
                        };
                        st.node_id = Some(node_id_saved);
                        st.api_url_v2 = if creds.api_url_v2.is_empty() {
                            None
                        } else {
                            Some(creds.api_url_v2)
                        };
                        st.noise_host = if creds.noise_host.is_empty() {
                            None
                        } else {
                            Some(creds.noise_host)
                        };
                        st.preferred_vm_id = if creds.preferred_vm_id.is_empty() {
                            None
                        } else {
                            Some(creds.preferred_vm_id)
                        };
                        st.vm = lease;
                        st.clone()
                    };
                    if let Some(path) = &state_path {
                        petrovich_core::jsonfile::write_atomic(path, &snapshot).map_err(|e| {
                            tracing::warn!("Muse BLE save state {}: {e:#}", path.display());
                            "error_storage"
                        })?;
                    }
                    Ok(())
                })
            });

        let ble_handle_slot = self.ble_handle.clone();
        let ble_err_slot = self.ble_last_error.clone();
        let ble_name_task = ble_name.clone();
        tokio::spawn(async move {
            match run_ble_pairing_server(ble_name_task, pairing, timeout, on_provision, stop).await
            {
                Ok(BlePairingOutcome::Paired) => {
                    tracing::info!("Muse BLE: устройство успешно сопряжено");
                }
                Ok(BlePairingOutcome::WindowClosed) => {
                    tracing::info!("Muse BLE: окно сопряжения закрыто по таймауту");
                }
                Ok(BlePairingOutcome::Cancelled) => {
                    tracing::info!("Muse BLE: сопряжение отменено");
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    tracing::warn!("Muse BLE ошибка: {msg}");
                    *ble_err_slot.write().await = Some(msg);
                }
            }
            *ble_handle_slot.write().await = None;
        });

        Ok(json!({
            "status": "started",
            "ble_name": ble_name,
            "node_id": node_id,
            "service_uuid": SERVICE_UUID,
            "timeout_s": timeout.as_secs(),
        }))
    }

    async fn save_state(&self) {
        let Some(path) = &self.state_path else {
            return;
        };
        let snapshot = self.state.read().await.clone();
        if let Err(e) = petrovich_core::jsonfile::write_atomic(path, &snapshot) {
            tracing::warn!("Muse: сохранение состояния {}: {e:#}", path.display());
        }
    }

    async fn device_token(&self) -> Result<String> {
        self.state
            .read()
            .await
            .device_token
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "Muse '{}': устройство не сопряжено (укажите SDK-токен в session_token_env или выполните petrovichctl agents pair {})",
                    self.display_name(),
                    self.id
                )
            })
    }

    /// Формирует список команд Станции для регистрации на стороне Muse (`link.register`),
    /// строго в пределах разрешений данного агента.
    pub fn gadget_command_specs(
        &self,
        executor: &AuthorizedToolExecutor,
    ) -> Vec<MuseGadgetCommandSpec> {
        let caller = CallerIdentity::Agent(self.id.clone());
        executor
            .definitions_for(&caller)
            .into_iter()
            .map(|def| MuseGadgetCommandSpec {
                name: format!("station.{}", def.function.name),
                description: def.function.description,
                parameters: def.function.parameters,
            })
            .collect()
    }

    /// Формирует кадр регистрации `link.register` по протоколу Muse Gadget SDK.
    pub fn build_register_payload(&self, executor: &AuthorizedToolExecutor) -> Value {
        let commands = self.gadget_command_specs(executor);
        json!({
            "type": "link.register",
            "id": uuid::Uuid::new_v4().to_string(),
            "service": "gadget",
            "app_id": "musegadget",
            "device_id": self.cfg.device_id,
            "model_id": self.cfg.device_model_id,
            "model_name": format!("Yandex Station Mini 2 ({})", self.display_name()),
            "commands": commands,
        })
    }

    /// Выполняет входящую команду от Muse (`station.<tool>`) через общий реестр инструментов.
    pub async fn dispatch_gadget_command(
        &self,
        executor: &AuthorizedToolExecutor,
        command_name: &str,
        args: &Value,
    ) -> Value {
        self.dispatch_gadget_command_inner(executor, command_name, args)
            .await
            .0
    }

    async fn dispatch_gadget_command_inner(
        &self,
        executor: &AuthorizedToolExecutor,
        command_name: &str,
        args: &Value,
    ) -> (Value, bool, Option<ControlAction>) {
        let tool = command_name
            .strip_prefix("station.")
            .unwrap_or(command_name);
        let caller = CallerIdentity::Agent(self.id.clone());
        match executor
            .execute(&caller, tool, &args.to_string(), false)
            .await
        {
            Ok(out) => {
                let output = if out.untrusted {
                    frame_untrusted(out.content)
                } else {
                    out.content
                };
                (
                    json!({
                        "ok": true,
                        "output": output,
                        "untrusted": out.untrusted,
                    }),
                    out.untrusted,
                    out.control,
                )
            }
            Err(e) => (
                json!({
                    "ok": false,
                    "error": format!("{e:#}"),
                }),
                false,
                None,
            ),
        }
    }

    /// Обнаружение VM Муси (`GET /fetch_vms`), при необходимости пробуждение (`POST /vm/wake`).
    pub async fn fetch_or_wake_vm(&self) -> Result<MuseVmLease> {
        self.fetch_or_wake_vm_inner(false).await
    }

    async fn fetch_or_wake_vm_inner(&self, retried: bool) -> Result<MuseVmLease> {
        let api_base = self.effective_api_base().await;
        let token = self.device_token().await?;
        let url = format!("{api_base}{MUSE_FETCH_VMS_PATH}");
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&token)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .context("Muse /fetch_vms")?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED && !retried {
            self.refresh_device_token().await?;
            return Box::pin(self.fetch_or_wake_vm_inner(true)).await;
        }
        if !resp.status().is_success() {
            bail!("Muse /fetch_vms: HTTP {}", resp.status().as_u16());
        }
        let body: Value = resp.json().await.context("разбор ответа /fetch_vms")?;
        let mut lease = parse_vm_lease(&body, &api_base)?;
        if lease.status.eq_ignore_ascii_case("sleeping")
            || lease.status.eq_ignore_ascii_case("stopped")
        {
            let wake_url = format!("{api_base}{MUSE_WAKE_VM_PATH}");
            let _ = self
                .http
                .post(&wake_url)
                .bearer_auth(&token)
                .json(&json!({"vm_id": lease.vm_id}))
                .timeout(Duration::from_secs(10))
                .send()
                .await;
            lease.status = "waking".into();
        }
        self.state.write().await.vm = Some(lease.clone());
        self.save_state().await;
        Ok(lease)
    }

    /// Ротация токена устройства (`POST /device_token/refresh`).
    pub async fn refresh_device_token(&self) -> Result<()> {
        let refresh = self
            .state
            .read()
            .await
            .refresh_token
            .clone()
            .ok_or_else(|| anyhow!("Muse: нет refresh_token для обновления сессии"))?;
        let url = format!("{}{MUSE_REFRESH_TOKEN_PATH}", self.api_base);
        let resp = self
            .http
            .post(&url)
            .json(&json!({"refresh_token": refresh}))
            .send()
            .await
            .context("Muse /device_token/refresh")?;
        if !resp.status().is_success() {
            bail!("Muse refresh token: HTTP {}", resp.status().as_u16());
        }
        let val: Value = resp.json().await?;
        let mut st = self.state.write().await;
        if let Some(t) = val.get("device_token").and_then(Value::as_str) {
            st.device_token = Some(t.to_owned());
        }
        if let Some(r) = val.get("refresh_token").and_then(Value::as_str) {
            st.refresh_token = Some(r.to_owned());
        }
        drop(st);
        self.save_state().await;
        Ok(())
    }

    /// Запрос профиля Муси (`/api/gadget/me`) для отображения имени в панели.
    pub async fn discover_profile(&self) -> Result<Option<String>> {
        let token = self.device_token().await?;
        let link_base = self.resolve_link_base().await?;
        let url = format!("{link_base}{MUSE_GADGET_ME_PATH}");
        let resp = self.http.get(&url).bearer_auth(&token).send().await?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let val: Value = resp.json().await.unwrap_or(Value::Null);
        let name = val
            .get("name")
            .or_else(|| val.pointer("/muse/name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(ref n) = name {
            self.state.write().await.muse_name = Some(n.clone());
            self.save_state().await;
        }
        Ok(name)
    }

    async fn resolve_link_base(&self) -> Result<String> {
        if !self.cfg.ws_url.trim().is_empty() {
            let trimmed = self.cfg.ws_url.trim().trim_end_matches('/');
            if let Some(rest) = trimmed.strip_prefix("wss://") {
                return Ok(format!("https://{rest}"));
            }
            if let Some(rest) = trimmed.strip_prefix("ws://") {
                return Ok(format!("http://{rest}"));
            }
            return Ok(trimmed.to_owned());
        }
        if let Some(vm) = &self.state.read().await.vm {
            if !vm.link_url.is_empty() {
                return Ok(vm.link_url.trim_end_matches('/').to_owned());
            }
        }
        let lease = self.fetch_or_wake_vm().await?;
        Ok(lease.link_url.trim_end_matches('/').to_owned())
    }

    /// Потоковый чат с Мусей (`/chat/stream`) с поддержкой исполнения команд Станции.
    async fn chat_stream(
        &self,
        ctx: &AgentTurnContext,
        text: &str,
    ) -> Result<(String, Option<ControlAction>)> {
        let token = self.device_token().await?;
        let link_base = self.resolve_link_base().await?;
        let url = format!("{link_base}{MUSE_CHAT_STREAM_PATH}");
        let commands = self.gadget_command_specs(&ctx.executor);

        let payload = json!({
            "device_id": self.cfg.device_id,
            "model_id": self.cfg.device_model_id,
            "message": text,
            "commands": commands,
        });

        let resp = self
            .http
            .post(&url)
            .bearer_auth(&token)
            .header("Accept", "text/event-stream, application/json")
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("Muse {MUSE_CHAT_STREAM_PATH}"))?;

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            bail!("Muse вернула HTTP {status}: {}", body.trim());
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let raw = resp.text().await.context("чтение ответа Muse")?;

        let mut control: Option<ControlAction> = None;
        if content_type.contains("text/event-stream")
            || raw.contains("\ndata:")
            || raw.starts_with("data:")
        {
            let mut answer = String::new();
            for line in raw.lines() {
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                if let Ok(ev) = serde_json::from_str::<Value>(data) {
                    if ev.get("type").and_then(Value::as_str) == Some("command.invoke") {
                        if let Some(cmd) = ev.get("command").and_then(Value::as_str) {
                            let args = ev.get("args").cloned().unwrap_or_else(|| json!({}));
                            let (res, _, ctrl) = self
                                .dispatch_gadget_command_inner(&ctx.executor, cmd, &args)
                                .await;
                            if control.is_none() {
                                control = ctrl;
                            }
                            tracing::info!("Muse вызвала команду '{cmd}': {res}");
                        }
                    } else if let Some(delta) = ev
                        .get("delta")
                        .or_else(|| ev.get("text"))
                        .or_else(|| ev.get("content"))
                        .and_then(Value::as_str)
                    {
                        answer.push_str(delta);
                    }
                }
            }
            if !answer.trim().is_empty() {
                return Ok((answer.trim().to_owned(), control));
            }
        }

        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if let Some(cmd) = val
                .pointer("/command_invoke/command")
                .and_then(Value::as_str)
            {
                let args = val
                    .pointer("/command_invoke/args")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let (out, _, ctrl) = self
                    .dispatch_gadget_command_inner(&ctx.executor, cmd, &args)
                    .await;
                if control.is_none() {
                    control = ctrl;
                }
                if let Some(s) = out.get("output").and_then(Value::as_str) {
                    return Ok((s.to_owned(), control));
                }
            }
            for key in ["reply", "text", "content", "message"] {
                if let Some(s) = val.get(key).and_then(Value::as_str) {
                    if !s.trim().is_empty() {
                        return Ok((s.trim().to_owned(), control));
                    }
                }
            }
        }

        Ok((raw.trim().to_owned(), control))
    }
}

fn parse_vm_lease(body: &Value, fallback_base: &str) -> Result<MuseVmLease> {
    let item = body
        .get("vms")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .unwrap_or(body);
    let vm_id = item
        .get("vm_id")
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_owned();
    let link_url = item
        .get("link_url")
        .or_else(|| item.get("url"))
        .or_else(|| item.get("endpoint"))
        .and_then(Value::as_str)
        .unwrap_or(fallback_base)
        .to_owned();
    let status = item
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("running")
        .to_owned();
    Ok(MuseVmLease {
        vm_id,
        link_url,
        status,
    })
}

#[async_trait]
impl Agent for MuseGadgetAgent {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        if self.cfg.name.is_empty() {
            "Муся"
        } else {
            &self.cfg.name
        }
    }

    fn kind(&self) -> AgentType {
        AgentType::MuseGadget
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
        let st = self.state.read().await;
        let ble_active = self.ble_handle.read().await.is_some();
        let state = if st.device_token.is_none() {
            AgentConnectionState::PairingRequired
        } else if st.vm.is_some() {
            AgentConnectionState::Connected
        } else {
            AgentConnectionState::Ready
        };
        let detail = if st.device_token.is_none() {
            if ble_active {
                Some(format!(
                    "идёт BLE-сопряжение: выберите {} в приложении Muse",
                    self.identity.ble_name()
                ))
            } else if self.sdk_token.is_some() {
                Some(format!(
                    "SDK-токен задан; запустите сопряжение: petrovichctl agents pair {}",
                    self.id
                ))
            } else {
                Some("требуется SDK-токен или BLE-сопряжение через приложение Muse".into())
            }
        } else if let Some(name) = &st.muse_name {
            Some(format!("Muse Gadget SDK ({name})"))
        } else if let Some(user) = &st.username {
            Some(format!("Muse Gadget SDK (@{user})"))
        } else {
            Some(format!(
                "Muse Gadget SDK (device_id={})",
                self.cfg.device_id
            ))
        };
        AgentRuntimeStatus {
            id: self.id.clone(),
            name: self.display_name().to_owned(),
            kind: AgentType::MuseGadget,
            active: false,
            enabled: self.cfg.enabled,
            color: self.cfg.color.clone(),
            voice: self.cfg.voice.clone(),
            state,
            capabilities: self.capabilities(),
            detail,
        }
    }

    async fn send_text(&self, ctx: &AgentTurnContext, text: &str) -> Result<AgentResponse> {
        let (answer, control) = self.chat_stream(ctx, text).await?;
        if !answer.is_empty() {
            let mut h = self.history.write().await;
            h.push(AgentMessage::now("user", text));
            h.push(AgentMessage::now("assistant", &answer));
            let limit = self.cfg.history_turns.max(1) * 2;
            if h.len() > limit {
                let drain = h.len() - limit;
                h.drain(..drain);
            }
        }
        Ok(AgentResponse {
            text: answer,
            control,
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

    async fn pair_info(&self) -> Result<Value> {
        let ble_present = std::path::Path::new("/sys/class/bluetooth/hci0").exists();
        let paired = self.state.read().await.device_token.is_some();
        let mut ble_session = Value::Null;
        if !paired && ble_present && self.cfg.ble_pairing {
            match self.start_ble_pairing(Duration::from_secs(600)).await {
                Ok(info) => ble_session = info,
                Err(e) => {
                    *self.ble_last_error.write().await = Some(format!("{e:#}"));
                }
            }
        }
        let ble_active = self.ble_handle.read().await.is_some();
        let ble_last_error = self.ble_last_error.read().await.clone();
        let ble_name = self.identity.ble_name();
        Ok(json!({
            "agent": self.id,
            "kind": "muse_gadget",
            "paired": paired,
            "sdk_token_configured": self.sdk_token.is_some(),
            "device_id": self.cfg.device_id,
            "model_id": self.cfg.device_model_id,
            "node_id": self.identity.setup_node_id(),
            "ble_name": ble_name,
            "service_uuid": SERVICE_UUID,
            "api_base": self.effective_api_base().await,
            "ble_adapter_present": ble_present,
            "ble_pairing_enabled": self.cfg.ble_pairing,
            "ble_pairing_active": ble_active,
            "ble_session": ble_session,
            "ble_last_error": ble_last_error,
            "steps": [
                "1. Включите в приложении Muse: Settings -> Devices -> Allow community devices.",
                "2. Запишите SDK-токен (mgst_...) в secrets.env (переменная из session_token_env).",
                "3. Включите ble_pairing = true в [agents.muse] и выполните: petrovichctl agents pair muse.",
                format!("4. В приложении Muse на телефоне выберите устройство {ble_name} — токены сохранятся автоматически."),
                "5. Выберите Мусю активным агентом через панель или petrovichctl agents use muse."
            ]
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use petrovich_control::{AuthorizedToolExecutor, PermissionEngine};
    use petrovich_core::config::{ControlConfig, PermissionTier, ToolsConfig};
    use petrovich_core::ports::{VolumeControl, VolumeStatus};
    use petrovich_tools::{AlarmManager, TimerManager, ToolContext, Web};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    use super::*;

    struct DummyVol;
    impl VolumeControl for DummyVol {
        fn get(&self) -> petrovich_core::Result<VolumeStatus> {
            Ok(VolumeStatus {
                percent: 50,
                muted: false,
            })
        }
        fn set_percent(&self, percent: i32) -> petrovich_core::Result<VolumeStatus> {
            Ok(VolumeStatus {
                percent,
                muted: false,
            })
        }
        fn step(&self, delta: i32) -> petrovich_core::Result<VolumeStatus> {
            self.set_percent(50 + delta)
        }
    }

    fn make_executor() -> AuthorizedToolExecutor {
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let (a_tx, _a_rx) = mpsc::channel(4);
        let (al_tx, _al_rx) = mpsc::channel(4);
        let tools = ToolContext::new(
            Arc::new(DummyVol),
            None,
            TimerManager::new(ui_tx.clone(), a_tx),
            AlarmManager::new(ui_tx.clone(), al_tx),
            Web::new(5_000, 65_536, false).unwrap(),
            ui_tx,
            ToolsConfig::default(),
            5,
        );
        let perms = PermissionEngine::new(
            ControlConfig::default(),
            BTreeMap::from([(
                "muse".into(),
                petrovich_core::config::PermissionRuleConfig {
                    tier: PermissionTier::StationControl,
                    ..Default::default()
                },
            )]),
            PermissionTier::User,
        );
        AuthorizedToolExecutor::new(tools, perms)
    }

    #[test]
    fn same_origin_enforces_scheme_host_and_port() {
        assert!(same_origin(
            "https://api.muse.ai/fetch_vms",
            "https://api.muse.ai:443/v2"
        ));
        assert!(!same_origin(
            "https://api.muse.ai/fetch_vms",
            "http://api.muse.ai/fetch_vms"
        ));
        assert!(!same_origin(
            "https://api.muse.ai/fetch_vms",
            "https://evil.example/fetch_vms"
        ));
    }

    #[tokio::test]
    async fn muse_fetch_vm_stream_chat_and_command_dispatch() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_for_server = base.clone();
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let resp = if first.starts_with("GET /fetch_vms ") {
                    let body = format!(
                        r#"{{"vms":[{{"vm_id":"vm-1","link_url":"{base_for_server}","status":"running"}}]}}"#
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                } else if first.starts_with("POST /chat/stream ") {
                    let sse = "data: {\"type\":\"command.invoke\",\"command\":\"station.volume\",\"args\":{\"action\":\"set\",\"value\":65}}\n\ndata: {\"delta\":\"Подобрала три варианта \"}\n\ndata: {\"delta\":\"путешествия на январь.\"}\n\ndata: [DONE]\n\n";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{sse}",
                        sse.len()
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into()
                };
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = AgentConfig {
            kind: AgentType::MuseGadget,
            name: "Муся".into(),
            base_url: base,
            session_token_env: "MUSE_TOKEN".into(),
            ..AgentConfig::default()
        };
        let secrets = Secrets::from_map(BTreeMap::from([("MUSE_TOKEN".into(), "tok-123".into())]));
        let muse = MuseGadgetAgent::new("muse", cfg, "", &secrets, Some(dir.path().to_path_buf()))
            .unwrap();
        let executor = make_executor();

        let reg = muse.build_register_payload(&executor);
        assert_eq!(reg["type"], "link.register");
        assert!(reg["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "station.volume"));

        let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
        let ctx = AgentTurnContext {
            executor,
            caller: CallerIdentity::Agent("muse".into()),
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            notifications: notify_tx,
            speak: true,
            audio_tx: None,
        };
        let resp = muse.send_text(&ctx, "Подбери путешествие").await.unwrap();
        assert!(resp.text.contains("три варианта"), "{}", resp.text);
    }

    #[tokio::test]
    async fn sdk_token_does_not_become_device_token() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = AgentConfig {
            kind: AgentType::MuseGadget,
            name: "Муся".into(),
            session_token_env: "MUSE_DEVICE_TOKEN".into(),
            ..AgentConfig::default()
        };
        let secrets = Secrets::from_map(BTreeMap::from([(
            "MUSE_DEVICE_TOKEN".into(),
            "mgst_example_sdk_token".into(),
        )]));
        let muse = MuseGadgetAgent::new("muse", cfg, "", &secrets, Some(dir.path().to_path_buf()))
            .unwrap();
        let st = muse.status().await;
        assert_eq!(st.state, AgentConnectionState::PairingRequired);
        assert!(muse.sdk_token.as_deref() == Some("mgst_example_sdk_token"));
        assert!(muse.device_token().await.is_err());
    }
}

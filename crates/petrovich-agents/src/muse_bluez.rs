//! BlueZ D-Bus GATT-сервер и LE-реклама для сопряжения с приложением Meta Muse.
//!
//! Работает напрямую через системную шину D-Bus (`zbus`), без Python и GLib:
//! - регистрирует GATT-приложение (`7fdd3d1c-38ea-46cf-8b46-314ecf5f240c`)
//!   с характеристиками RX (write) и TX (read, notify);
//! - включает LE-рекламу с именем `MuseGadgetXXXXXX` и флагом `0xFFFF: [0x00]`;
//! - передаёт входящие пакеты в [`SetupController`] и отправляет чанкированные ответы;
//! - при выходе восстанавливает исходные `Alias` и `Pairable` адаптера.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::StreamExt;
use tokio::sync::{mpsc, Mutex, Notify};
use zbus::zvariant::{Array, Dict, ObjectPath, OwnedObjectPath, OwnedValue, Signature, Value};
use zbus::{interface, Connection, MatchRule, MessageStream, MessageType};

use crate::muse_ble::{
    encode_chunks, BleAction, PairingSession, ProvisionCredentials, SetupController, ASSUMED_MTU,
    CHUNK_STAGGER, PAIRED_FLAG_COMPANY_ID, RX_UUID, SERVICE_UUID, TX_UUID,
};

const BLUEZ_SERVICE: &str = "org.bluez";
const DBUS_OM_IFACE: &str = "org.freedesktop.DBus.ObjectManager";
const DBUS_PROP_IFACE: &str = "org.freedesktop.DBus.Properties";
const GATT_MANAGER_IFACE: &str = "org.bluez.GattManager1";
const GATT_SERVICE_IFACE: &str = "org.bluez.GattService1";
const GATT_CHRC_IFACE: &str = "org.bluez.GattCharacteristic1";
const LE_ADV_MANAGER_IFACE: &str = "org.bluez.LEAdvertisingManager1";
const ADAPTER_IFACE: &str = "org.bluez.Adapter1";
const DEVICE_IFACE: &str = "org.bluez.Device1";

const APP_PATH: &str = "/org/petrovich/muse/app0";
const SERVICE_PATH: &str = "/org/petrovich/muse/app0/service0";
const RX_PATH: &str = "/org/petrovich/muse/app0/service0/char0";
const TX_PATH: &str = "/org/petrovich/muse/app0/service0/char1";
const ADV_PATH: &str = "/org/petrovich/muse/advertisement0";

type PropsMap = HashMap<String, OwnedValue>;
type InterfacesMap = HashMap<String, PropsMap>;
type ManagedObjects = HashMap<OwnedObjectPath, InterfacesMap>;

pub type ProvisionFuture =
    Pin<Box<dyn Future<Output = std::result::Result<(), &'static str>> + Send>>;
pub type ProvisionCallback = Arc<dyn Fn(ProvisionCredentials) -> ProvisionFuture + Send + Sync>;

/// Команды от D-Bus интерфейсов к циклу обработки BLE-сессии.
#[derive(Debug)]
enum BleEvent {
    Write {
        value: Vec<u8>,
        mtu: Option<usize>,
        device: Option<String>,
    },
    Disconnected {
        path: String,
    },
    Stop,
}

#[derive(Default)]
struct TxShared {
    notifying: bool,
    value: Vec<u8>,
}

struct GattAppObject;

#[interface(name = "org.freedesktop.DBus.ObjectManager")]
impl GattAppObject {
    fn get_managed_objects(&self) -> zbus::fdo::Result<ManagedObjects> {
        let mut objects: ManagedObjects = HashMap::new();

        // Service
        let service_path = ObjectPath::try_from(SERVICE_PATH)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let rx_path = ObjectPath::try_from(RX_PATH)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let tx_path = ObjectPath::try_from(TX_PATH)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        let mut svc_props: PropsMap = HashMap::new();
        svc_props.insert("UUID".into(), owned_str(SERVICE_UUID));
        svc_props.insert("Primary".into(), owned_bool(true));
        svc_props.insert(
            "Characteristics".into(),
            owned_object_paths(&[rx_path.clone(), tx_path.clone()]),
        );
        let mut svc_ifaces: InterfacesMap = HashMap::new();
        svc_ifaces.insert(GATT_SERVICE_IFACE.into(), svc_props);
        objects.insert(service_path.clone().into(), svc_ifaces);

        // RX characteristic (write, write-without-response)
        let mut rx_props: PropsMap = HashMap::new();
        rx_props.insert("Service".into(), owned_obj_path(service_path.clone()));
        rx_props.insert("UUID".into(), owned_str(RX_UUID));
        rx_props.insert(
            "Flags".into(),
            owned_str_array(&["write", "write-without-response"]),
        );
        rx_props.insert("Descriptors".into(), owned_object_paths(&[]));
        let mut rx_ifaces: InterfacesMap = HashMap::new();
        rx_ifaces.insert(GATT_CHRC_IFACE.into(), rx_props);
        objects.insert(rx_path.into(), rx_ifaces);

        // TX characteristic (read, notify)
        let mut tx_props: PropsMap = HashMap::new();
        tx_props.insert("Service".into(), owned_obj_path(service_path));
        tx_props.insert("UUID".into(), owned_str(TX_UUID));
        tx_props.insert("Flags".into(), owned_str_array(&["read", "notify"]));
        tx_props.insert("Descriptors".into(), owned_object_paths(&[]));
        let mut tx_ifaces: InterfacesMap = HashMap::new();
        tx_ifaces.insert(GATT_CHRC_IFACE.into(), tx_props);
        objects.insert(tx_path.into(), tx_ifaces);

        Ok(objects)
    }
}

struct GattServiceObject;

#[interface(name = "org.bluez.GattService1")]
impl GattServiceObject {
    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        SERVICE_UUID.to_owned()
    }

    #[zbus(property, name = "Primary")]
    fn primary(&self) -> bool {
        true
    }

    #[zbus(property, name = "Characteristics")]
    fn characteristics(&self) -> Vec<OwnedObjectPath> {
        vec![
            ObjectPath::try_from(RX_PATH).unwrap().into(),
            ObjectPath::try_from(TX_PATH).unwrap().into(),
        ]
    }
}

struct RxCharacteristicObject {
    events: mpsc::UnboundedSender<BleEvent>,
}

#[interface(name = "org.bluez.GattCharacteristic1")]
impl RxCharacteristicObject {
    #[zbus(property, name = "Service")]
    fn service(&self) -> OwnedObjectPath {
        ObjectPath::try_from(SERVICE_PATH).unwrap().into()
    }

    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        RX_UUID.to_owned()
    }

    #[zbus(property, name = "Flags")]
    fn flags(&self) -> Vec<String> {
        vec!["write".into(), "write-without-response".into()]
    }

    #[zbus(property, name = "Descriptors")]
    fn descriptors(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }

    fn write_value(&self, value: Vec<u8>, options: HashMap<String, OwnedValue>) {
        let mtu = options.get("mtu").and_then(value_to_usize);
        let device = options.get("device").and_then(|v| match &**v {
            Value::ObjectPath(p) => Some(p.as_str().to_owned()),
            Value::Str(s) => Some(s.as_str().to_owned()),
            _ => None,
        });
        let _ = self.events.send(BleEvent::Write { value, mtu, device });
    }
}

struct TxCharacteristicObject {
    shared: Arc<Mutex<TxShared>>,
}

#[interface(name = "org.bluez.GattCharacteristic1")]
impl TxCharacteristicObject {
    #[zbus(property, name = "Service")]
    fn service(&self) -> OwnedObjectPath {
        ObjectPath::try_from(SERVICE_PATH).unwrap().into()
    }

    #[zbus(property, name = "UUID")]
    fn uuid(&self) -> String {
        TX_UUID.to_owned()
    }

    #[zbus(property, name = "Flags")]
    fn flags(&self) -> Vec<String> {
        vec!["read".into(), "notify".into()]
    }

    #[zbus(property, name = "Descriptors")]
    fn descriptors(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }

    async fn read_value(&self, _options: HashMap<String, OwnedValue>) -> Vec<u8> {
        self.shared.lock().await.value.clone()
    }

    async fn start_notify(&self) {
        tracing::info!("Muse BLE: телефон подписался на TX {TX_UUID}");
        self.shared.lock().await.notifying = true;
    }

    async fn stop_notify(&self) {
        self.shared.lock().await.notifying = false;
    }
}

struct AdvertisementObject {
    local_name: String,
}

#[interface(name = "org.bluez.LEAdvertisement1")]
impl AdvertisementObject {
    #[zbus(property, name = "Type")]
    fn adv_type(&self) -> String {
        "peripheral".to_owned()
    }

    #[zbus(property, name = "LocalName")]
    fn local_name(&self) -> String {
        self.local_name.clone()
    }

    #[zbus(property, name = "ServiceUUIDs")]
    fn service_uuids(&self) -> Vec<String> {
        vec![SERVICE_UUID.to_owned()]
    }

    #[zbus(property, name = "ManufacturerData")]
    fn manufacturer_data(&self) -> HashMap<u16, OwnedValue> {
        let mut map = HashMap::new();
        map.insert(PAIRED_FLAG_COMPANY_ID, owned_bytes(&[0u8]));
        map
    }

    #[zbus(property, name = "Includes")]
    fn includes(&self) -> Vec<String> {
        Vec::new()
    }

    fn release(&self) {
        tracing::info!("Muse BLE: реклама освобождена BlueZ");
    }
}

/// Управляет запущенным окном BLE-сопряжения (позволяет остановить его извне).
#[derive(Clone)]
pub struct BlePairingHandle {
    ble_name: String,
    node_id: String,
    stop: Arc<Notify>,
}

impl BlePairingHandle {
    pub fn new(ble_name: String, node_id: String, stop: Arc<Notify>) -> Self {
        Self {
            ble_name,
            node_id,
            stop,
        }
    }

    pub fn ble_name(&self) -> &str {
        &self.ble_name
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn stop(&self) {
        self.stop.notify_waiters();
    }
}

/// Итог одного окна BLE-сопряжения.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlePairingOutcome {
    Paired,
    WindowClosed,
    Cancelled,
}

/// Запускает GATT-сервер и рекламу BlueZ до завершения сопряжения, отмены или таймаута.
pub async fn run_ble_pairing_server(
    ble_name: String,
    pairing: PairingSession,
    timeout: Duration,
    on_provision: ProvisionCallback,
    stop_notify: Arc<Notify>,
) -> Result<BlePairingOutcome> {
    let conn = Connection::system()
        .await
        .context("подключение к системному D-Bus (BlueZ)")?;
    let adapter_path = find_le_adapter(&conn).await?;
    tracing::info!("Muse BLE: используем адаптер {adapter_path} ({ble_name})");

    // Сохраняем текущие настройки адаптера, чтобы восстановить при выходе.
    let saved_alias: Option<String> = get_adapter_prop(&conn, &adapter_path, "Alias").await.ok();
    let saved_pairable: Option<bool> = get_adapter_prop(&conn, &adapter_path, "Pairable").await.ok();

    set_adapter_prop(&conn, &adapter_path, "Powered", Value::from(true))
        .await
        .context("не удалось включить Bluetooth-адаптер")?;
    set_adapter_prop(
        &conn,
        &adapter_path,
        "Alias",
        Value::from(ble_name.as_str()),
    )
    .await
    .context("не удалось задать Alias адаптера")?;
    let _ = set_adapter_prop(&conn, &adapter_path, "Pairable", Value::from(false)).await;

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<BleEvent>();
    let tx_shared = Arc::new(Mutex::new(TxShared::default()));

    // Регистрация D-Bus объектов.
    let os = conn.object_server();
    os.at(APP_PATH, GattAppObject).await?;
    os.at(SERVICE_PATH, GattServiceObject).await?;
    os.at(
        RX_PATH,
        RxCharacteristicObject {
            events: ev_tx.clone(),
        },
    )
    .await?;
    os.at(
        TX_PATH,
        TxCharacteristicObject {
            shared: tx_shared.clone(),
        },
    )
    .await?;
    os.at(
        ADV_PATH,
        AdvertisementObject {
            local_name: ble_name.clone(),
        },
    )
    .await?;

    // Подписка на PropertiesChanged для Device1 (отслеживание отключения телефона).
    let dev_rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface(DBUS_PROP_IFACE)?
        .member("PropertiesChanged")?
        .arg(0, DEVICE_IFACE)?
        .build();
    let mut dev_stream = MessageStream::for_match_rule(dev_rule, &conn, None).await?;
    let ev_tx_dev = ev_tx.clone();
    let dev_watch = tokio::spawn(async move {
        while let Some(Ok(msg)) = dev_stream.next().await {
            let path = msg
                .header()
                .path()
                .map(|p| p.as_str().to_owned())
                .unwrap_or_default();
            if let Ok((_, changed, _)) =
                msg.body()
                    .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
            {
                if let Some(conn_val) = changed.get("Connected") {
                    if matches!(&**conn_val, Value::Bool(false)) {
                        let _ = ev_tx_dev.send(BleEvent::Disconnected { path });
                    }
                }
            }
        }
    });

    // Регистрируем GATT-приложение и LE-рекламу в BlueZ.
    let app_obj_path = ObjectPath::try_from(APP_PATH)?;
    let adv_obj_path = ObjectPath::try_from(ADV_PATH)?;
    let empty_opts1: HashMap<String, Value<'_>> = HashMap::new();
    let empty_opts2: HashMap<String, Value<'_>> = HashMap::new();

    if let Err(e) = conn
        .call_method(
            Some(BLUEZ_SERVICE),
            adapter_path.as_str(),
            Some(GATT_MANAGER_IFACE),
            "RegisterApplication",
            &(app_obj_path.clone(), empty_opts1),
        )
        .await
    {
        cleanup_bluez(&conn, &adapter_path, saved_alias, saved_pairable).await;
        dev_watch.abort();
        return Err(anyhow::anyhow!("RegisterApplication: {e}"));
    }
    tracing::info!("Muse BLE: GATT-сервис зарегистрирован ({SERVICE_UUID})");

    if let Err(e) = conn
        .call_method(
            Some(BLUEZ_SERVICE),
            adapter_path.as_str(),
            Some(LE_ADV_MANAGER_IFACE),
            "RegisterAdvertisement",
            &(adv_obj_path.clone(), empty_opts2),
        )
        .await
    {
        cleanup_bluez(&conn, &adapter_path, saved_alias, saved_pairable).await;
        dev_watch.abort();
        return Err(anyhow::anyhow!("RegisterAdvertisement: {e}"));
    }
    tracing::info!("Muse BLE: рекламируемся как {ble_name}");

    let controller = Arc::new(Mutex::new(SetupController::new(pairing, true)));
    let mut current_mtu = ASSUMED_MTU;
    let mut active_device: Option<String> = None;
    let mut outcome = BlePairingOutcome::WindowClosed;
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = stop_notify.notified() => {
                outcome = BlePairingOutcome::Cancelled;
                break;
            }
            _ = &mut deadline => {
                tracing::info!("Muse BLE: окно сопряжения истекло");
                outcome = BlePairingOutcome::WindowClosed;
                break;
            }
            maybe_ev = ev_rx.recv() => {
                let Some(ev) = maybe_ev else {
                    break;
                };
                match ev {
                    BleEvent::Stop => {
                        outcome = BlePairingOutcome::Paired;
                        break;
                    }
                    BleEvent::Disconnected { path } => {
                        let ours = active_device
                            .as_deref()
                            .map(|d| d == path)
                            .unwrap_or(true);
                        if ours {
                            tracing::info!("Muse BLE: клиент {path} отключился, сброс сессии");
                            active_device = None;
                            current_mtu = ASSUMED_MTU;
                            controller.lock().await.on_disconnect();
                        }
                    }
                    BleEvent::Write { value, mtu, device } => {
                        if let Some(m) = mtu {
                            if m != current_mtu {
                                current_mtu = m;
                                tracing::info!("Muse BLE: ATT MTU = {current_mtu}");
                            }
                        }
                        if let Some(d) = device {
                            active_device = Some(d);
                        }
                        let actions = controller.lock().await.on_write(&value);
                        for action in actions {
                            match action {
                                BleAction::Send(payload) => {
                                    send_chunked(&conn, &tx_shared, &payload, current_mtu).await;
                                }
                                BleAction::DisconnectAfter(delay) => {
                                    if let Some(dev_path) = active_device.clone() {
                                        let c = conn.clone();
                                        tokio::spawn(async move {
                                            tokio::time::sleep(delay).await;
                                            let _ = c
                                                .call_method(
                                                    Some(BLUEZ_SERVICE),
                                                    dev_path.as_str(),
                                                    Some(DEVICE_IFACE),
                                                    "Disconnect",
                                                    &(),
                                                )
                                                .await;
                                        });
                                    }
                                }
                                BleAction::Provision { generation, credentials } => {
                                    let c = conn.clone();
                                    let tx = tx_shared.clone();
                                    let ctrl = controller.clone();
                                    let cb = on_provision.clone();
                                    let ev_done = ev_tx.clone();
                                    let dev = active_device.clone();
                                    let mtu_now = current_mtu;
                                    tokio::spawn(async move {
                                        if let Some(pkt) = ctrl.lock().await.encode_status("wifi_connecting", generation) {
                                            send_chunked(&c, &tx, &pkt, mtu_now).await;
                                        }
                                        if let Some(pkt) = ctrl.lock().await.encode_status("wifi_connected", generation) {
                                            send_chunked(&c, &tx, &pkt, mtu_now).await;
                                        }
                                        match cb(credentials).await {
                                            Ok(()) => {
                                                if let Some(pkt) = ctrl.lock().await.encode_status("auth_ok", generation) {
                                                    send_chunked(&c, &tx, &pkt, mtu_now).await;
                                                }
                                                tracing::info!("Muse BLE: сопряжение успешно завершено!");
                                                ctrl.lock().await.finish_provisioning();
                                                tokio::time::sleep(Duration::from_millis(1500)).await;
                                                let _ = ev_done.send(BleEvent::Stop);
                                            }
                                            Err(err_status) => {
                                                tracing::warn!("Muse BLE: ошибка provision_v2: {err_status}");
                                                if let Some(pkt) = ctrl.lock().await.encode_status(err_status, generation) {
                                                    send_chunked(&c, &tx, &pkt, mtu_now).await;
                                                }
                                                ctrl.lock().await.finish_provisioning();
                                                if let Some(dev_path) = dev {
                                                    tokio::time::sleep(Duration::from_millis(500)).await;
                                                    let _ = c
                                                        .call_method(
                                                            Some(BLUEZ_SERVICE),
                                                            dev_path.as_str(),
                                                            Some(DEVICE_IFACE),
                                                            "Disconnect",
                                                            &(),
                                                        )
                                                        .await;
                                                }
                                            }
                                        }
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    dev_watch.abort();
    cleanup_bluez(&conn, &adapter_path, saved_alias, saved_pairable).await;
    Ok(outcome)
}

async fn send_chunked(conn: &Connection, shared: &Arc<Mutex<TxShared>>, payload: &[u8], mtu: usize) {
    let packets = match encode_chunks(payload, mtu) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("Muse BLE: не удалось чанкировать ответ: {e}");
            return;
        }
    };
    for (i, packet) in packets.into_iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(CHUNK_STAGGER).await;
        }
        let notify = {
            let mut st = shared.lock().await;
            st.value = packet.clone();
            st.notifying
        };
        if notify {
            let mut changed: HashMap<&str, Value<'_>> = HashMap::new();
            changed.insert("Value", Value::from(packet));
            let invalidated: Vec<&str> = Vec::new();
            let _ = conn
                .emit_signal(
                    Option::<&str>::None,
                    TX_PATH,
                    DBUS_PROP_IFACE,
                    "PropertiesChanged",
                    &(GATT_CHRC_IFACE, changed, invalidated),
                )
                .await;
        }
    }
}

async fn find_le_adapter(conn: &Connection) -> Result<String> {
    let reply = conn
        .call_method(
            Some(BLUEZ_SERVICE),
            "/",
            Some(DBUS_OM_IFACE),
            "GetManagedObjects",
            &(),
        )
        .await
        .context("BlueZ GetManagedObjects (запущен ли bluetoothd?)")?;
    let objects: ManagedObjects = reply.body().deserialize()?;
    let mut fallback: Option<String> = None;
    for (path, ifaces) in objects {
        if !ifaces.contains_key(ADAPTER_IFACE) {
            continue;
        }
        if ifaces.contains_key(GATT_MANAGER_IFACE) && ifaces.contains_key(LE_ADV_MANAGER_IFACE) {
            let slots = ifaces
                .get(LE_ADV_MANAGER_IFACE)
                .and_then(|p| p.get("SupportedInstances"))
                .and_then(value_to_usize);
            if slots.map(|s| s > 0).unwrap_or(true) {
                return Ok(path.as_str().to_owned());
            }
            if fallback.is_none() {
                fallback = Some(path.as_str().to_owned());
            }
        } else if fallback.is_none() {
            fallback = Some(path.as_str().to_owned());
        }
    }
    fallback.ok_or_else(|| {
        anyhow::anyhow!("Bluetooth LE адаптер не найден в BlueZ; для сопряжения нужен BLE")
    })
}

async fn get_adapter_prop<T>(conn: &Connection, adapter: &str, name: &str) -> Result<T>
where
    T: TryFrom<OwnedValue>,
    T::Error: std::fmt::Display,
{
    let reply = conn
        .call_method(
            Some(BLUEZ_SERVICE),
            adapter,
            Some(DBUS_PROP_IFACE),
            "Get",
            &(ADAPTER_IFACE, name),
        )
        .await?;
    let v: OwnedValue = reply.body().deserialize()?;
    T::try_from(v).map_err(|e| anyhow::anyhow!("{e}"))
}

async fn set_adapter_prop(
    conn: &Connection,
    adapter: &str,
    name: &str,
    value: Value<'_>,
) -> Result<()> {
    conn.call_method(
        Some(BLUEZ_SERVICE),
        adapter,
        Some(DBUS_PROP_IFACE),
        "Set",
        &(ADAPTER_IFACE, name, value),
    )
    .await?;
    Ok(())
}

async fn cleanup_bluez(
    conn: &Connection,
    adapter_path: &str,
    saved_alias: Option<String>,
    saved_pairable: Option<bool>,
) {
    if let Ok(p) = ObjectPath::try_from(ADV_PATH) {
        let _ = conn
            .call_method(
                Some(BLUEZ_SERVICE),
                adapter_path,
                Some(LE_ADV_MANAGER_IFACE),
                "UnregisterAdvertisement",
                &(p,),
            )
            .await;
    }
    if let Ok(p) = ObjectPath::try_from(APP_PATH) {
        let _ = conn
            .call_method(
                Some(BLUEZ_SERVICE),
                adapter_path,
                Some(GATT_MANAGER_IFACE),
                "UnregisterApplication",
                &(p,),
            )
            .await;
    }
    if let Some(alias) = saved_alias {
        let _ = set_adapter_prop(conn, adapter_path, "Alias", Value::from(alias.as_str())).await;
    }
    if let Some(pairable) = saved_pairable {
        let _ = set_adapter_prop(conn, adapter_path, "Pairable", Value::from(pairable)).await;
    }
    let os = conn.object_server();
    let _ = os.remove::<AdvertisementObject, _>(ADV_PATH).await;
    let _ = os.remove::<TxCharacteristicObject, _>(TX_PATH).await;
    let _ = os.remove::<RxCharacteristicObject, _>(RX_PATH).await;
    let _ = os.remove::<GattServiceObject, _>(SERVICE_PATH).await;
    let _ = os.remove::<GattAppObject, _>(APP_PATH).await;
}

fn owned_str(s: &str) -> OwnedValue {
    OwnedValue::try_from(Value::from(s)).expect("str OwnedValue")
}

fn owned_bool(b: bool) -> OwnedValue {
    OwnedValue::try_from(Value::from(b)).expect("bool OwnedValue")
}

fn owned_obj_path(p: ObjectPath<'_>) -> OwnedValue {
    OwnedValue::try_from(Value::from(p)).expect("ObjectPath OwnedValue")
}

fn owned_object_paths(paths: &[ObjectPath<'_>]) -> OwnedValue {
    let mut arr = Array::new(Signature::from_static_str("o").expect("valid sig"));
    for p in paths {
        let _ = arr.append(Value::from(p.clone()));
    }
    OwnedValue::try_from(Value::Array(arr)).expect("ao OwnedValue")
}

fn owned_str_array(items: &[&str]) -> OwnedValue {
    let mut arr = Array::new(Signature::from_static_str("s").expect("valid sig"));
    for s in items {
        let _ = arr.append(Value::from(*s));
    }
    OwnedValue::try_from(Value::Array(arr)).expect("as OwnedValue")
}

fn owned_bytes(bytes: &[u8]) -> OwnedValue {
    let mut arr = Array::new(Signature::from_static_str("y").expect("valid sig"));
    for b in bytes {
        let _ = arr.append(Value::U8(*b));
    }
    OwnedValue::try_from(Value::Array(arr)).expect("ay OwnedValue")
}

fn value_to_usize(v: &OwnedValue) -> Option<usize> {
    match &**v {
        Value::U8(n) => Some(*n as usize),
        Value::U16(n) => Some(*n as usize),
        Value::U32(n) => Some(*n as usize),
        Value::U64(n) => Some(*n as usize),
        Value::I16(n) if *n >= 0 => Some(*n as usize),
        Value::I32(n) if *n >= 0 => Some(*n as usize),
        Value::I64(n) if *n >= 0 => Some(*n as usize),
        _ => None,
    }
}

#[allow(dead_code)]
fn _unused_dict_guard(_: Dict<'_, '_>) {}

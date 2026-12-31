//! Протокол BLE-сопряжения Meta Muse Gadget SDK (Community Pairing v5).
//!
//! Полностью повторяет wire-формат эталонной реализации `meta/muse-gadget-sdk`:
//! - чанкированный транспорт с заголовком `[0xFE, index, total, ...]` (`ble_framing`);
//! - стабильная идентификация устройства (`mac`, `gadget-<6hex>`, `hatch-link:<mac>`, `MuseGadget<6HEX>`);
//! - рукопожатие v5: P-256 ECDH → HKDF-SHA256 → AES-256-GCM с directional nonce и AAD;
//! - обработка команд `get_device_info`, `pairing_client_hello`, `pairing_encrypted`,
//!   `pairing_client_finished`, `wifi_scan`, `provision_v2`;
//! - проверка `server_hosts` перед сохранением выданных `access_token` / `refresh_token`.

use std::time::{Duration, Instant};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hkdf::Hkdf;
use p256::ecdh::EphemeralSecret;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::PublicKey;
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

// ---------------------------------------------------------------------------
// Константы протокола
// ---------------------------------------------------------------------------

pub const SERVICE_UUID: &str = "7fdd3d1c-38ea-46cf-8b46-314ecf5f240c";
pub const RX_UUID: &str = "4d593029-28a2-4a6e-a1f0-3c2d5e8f9b01";
pub const TX_UUID: &str = "d75dc4ca-7b2b-4e9c-8f0a-1d2e3f4a5b6c";
pub const PAIRED_FLAG_COMPANY_ID: u16 = 0xFFFF;

pub const CHUNK_MAGIC: u8 = 0xFE;
pub const HEADER_BYTES: usize = 3;
pub const MAX_PACKET_BYTES: usize = 160;
pub const MAX_CHUNKS: usize = 255;
pub const MAX_MESSAGE_BYTES: usize = 8192;
pub const DEFAULT_ATT_MTU: usize = 23;
pub const ASSUMED_MTU: usize = MAX_PACKET_BYTES + 3;
pub const CHUNK_STAGGER: Duration = Duration::from_millis(50);

pub const PAIRING_VERSION: u64 = 5;
pub const PAIRING_MODEL: &str = "hatch_link";
pub const PAIRING_SUITE: &str = "p256-hkdf-sha256-aes-gcm-v1";
pub const POLICY_APP: &str = "confirm_app";
pub const AUTH_COMMUNITY: &str = "none";

pub const RECORD_LABEL: &str = "hatch-link ble setup v1";
pub const SESSION_ID_LABEL: &[u8] = b"hatch-link session id v1";

pub const CLIENT_FINISHED_TIMEOUT: Duration = Duration::from_secs(60);
pub const CONFIRMED_TIMEOUT: Duration = Duration::from_secs(120);
pub const PROVISIONING_TIMEOUT: Duration = Duration::from_secs(120);

pub const ERROR_INVALID_HELLO: &str = "error_pairing_invalid_hello";
pub const ERROR_DECRYPT: &str = "error_pairing_decrypt";

pub const ALLOWED_API_URLS: &[&str] = &["https://api.muse.ai", "https://hatch-api.meta.ai"];
pub const ALLOWED_NOISE_HOSTS: &[&str] = &["hatch.metaaivm.com"];

const P256_POINT_BYTES: usize = 65;
const NONCE_BYTES: usize = 16;
const SESSION_ID_BYTES: usize = 16;
const TAG_BYTES: usize = 16;
const MAX_B64_CHARS: usize = 4096;
const MAX_CIPHERTEXT_B64_CHARS: usize = 16384;
const TO_DEVICE: u8 = 0;
const FROM_DEVICE: u8 = 1;
const VM_ID_MAX: usize = 64;

/// Возвращает `true`, если токен похож на личный SDK-токен (`mgst_...`),
/// который используется только при BLE-сопряжении, а не как Bearer для `/fetch_vms`.
pub fn is_sdk_token(token: &str) -> bool {
    token.trim().starts_with("mgst_")
}

// ---------------------------------------------------------------------------
// Чанкированный фрейминг BLE
// ---------------------------------------------------------------------------

/// Разбивает сообщение на BLE-пакеты с заголовком `[0xFE, index, total]`.
pub fn encode_chunks(data: &[u8], mtu: usize) -> Result<Vec<Vec<u8>>, &'static str> {
    let att_payload = if mtu > 3 { mtu - 3 } else { 20 };
    let notify_max = att_payload.min(MAX_PACKET_BYTES);
    let usable = notify_max.saturating_sub(HEADER_BYTES);
    if usable == 0 {
        return Err("MTU слишком мал для заголовка BLE");
    }
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[]]
    } else {
        data.chunks(usable).collect()
    };
    if chunks.len() > MAX_CHUNKS {
        return Err("сообщение превышает лимит 255 BLE-чанков");
    }
    let total = chunks.len() as u8;
    Ok(chunks
        .into_iter()
        .enumerate()
        .map(|(i, frag)| {
            let mut pkt = Vec::with_capacity(HEADER_BYTES + frag.len());
            pkt.push(CHUNK_MAGIC);
            pkt.push(i as u8);
            pkt.push(total);
            pkt.extend_from_slice(frag);
            pkt
        })
        .collect())
}

/// Сборщик входящих BLE-записей, поддерживающий нечанкированные и `0xFE`-пакеты.
#[derive(Debug)]
pub struct ChunkAssembler {
    max_bytes: usize,
    buf: Vec<u8>,
    total: u8,
    next: u8,
}

impl Default for ChunkAssembler {
    fn default() -> Self {
        Self::new(MAX_MESSAGE_BYTES)
    }
}

impl ChunkAssembler {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            buf: Vec::new(),
            total: 0,
            next: 0,
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.total = 0;
        self.next = 0;
    }

    pub fn feed(&mut self, packet: &[u8]) -> Option<Vec<u8>> {
        if packet.len() < HEADER_BYTES || packet[0] != CHUNK_MAGIC {
            return Some(packet.to_vec());
        }
        let index = packet[1];
        let total = packet[2];
        let fragment = &packet[HEADER_BYTES..];
        if total == 0 {
            self.reset();
            return None;
        }
        if index == 0 || total != self.total {
            self.reset();
            self.total = total;
        }
        if index != self.next || index >= self.total {
            self.reset();
            return None;
        }
        if self.buf.len() + fragment.len() > self.max_bytes {
            self.reset();
            return None;
        }
        self.buf.extend_from_slice(fragment);
        self.next += 1;
        if self.next < self.total {
            return None;
        }
        let msg = std::mem::take(&mut self.buf);
        self.reset();
        Some(msg)
    }
}

// ---------------------------------------------------------------------------
// Стабильная идентичность устройства
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuseIdentity {
    pub mac: String,
}

impl MuseIdentity {
    pub fn generate() -> Self {
        let mut octets = [0u8; 6];
        OsRng.fill_bytes(&mut octets);
        octets[0] = (octets[0] & 0xFC) | 0x02; // unicast, locally administered
        Self::from_octets(octets)
    }

    pub fn from_octets(octets: [u8; 6]) -> Self {
        let mac = format!(
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            octets[0], octets[1], octets[2], octets[3], octets[4], octets[5]
        );
        Self { mac }
    }

    pub fn is_valid_mac(mac: &str) -> bool {
        let parts: Vec<&str> = mac.split(':').collect();
        parts.len() == 6
            && parts.iter().all(|p| {
                p.len() == 2
                    && p.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
    }

    pub fn suffix(&self) -> String {
        let clean: String = self.mac.chars().filter(|&c| c != ':').collect();
        clean[clean.len().saturating_sub(6)..].to_owned()
    }

    pub fn setup_node_id(&self) -> String {
        format!("gadget-{}", self.suffix())
    }

    pub fn device_id(&self) -> String {
        format!("hatch-link:{}", self.mac)
    }

    pub fn ble_name(&self) -> String {
        format!("MuseGadget{}", self.suffix().to_ascii_uppercase())
    }
}

// ---------------------------------------------------------------------------
// Проверка разрешённых хостов (server_hosts.py)
// ---------------------------------------------------------------------------

fn custom_server_hosts_allowed() -> bool {
    std::env::var("MUSEGADGET_CUSTOM_SERVER_HOSTS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

pub fn api_host_allowed(url: &str) -> bool {
    if url.is_empty() {
        return true;
    }
    custom_server_hosts_allowed() || ALLOWED_API_URLS.contains(&url)
}

pub fn noise_host_allowed(host: &str) -> bool {
    if host.is_empty() {
        return true;
    }
    custom_server_hosts_allowed() || ALLOWED_NOISE_HOSTS.contains(&host)
}

pub fn sanitize_preferred_vm(value: Option<&Value>) -> String {
    let Some(s) = value.and_then(Value::as_str) else {
        return String::new();
    };
    if s.is_empty() || s.len() > VM_ID_MAX {
        return String::new();
    }
    if s.bytes().all(|b| (b'!'..=b'~').contains(&b)) {
        s.to_owned()
    } else {
        String::new()
    }
}

// ---------------------------------------------------------------------------
// Криптография и конечный автомат Pairing v5
// ---------------------------------------------------------------------------

fn b64url_encode(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

fn b64url_decode(text: &str, max_chars: usize) -> Result<Vec<u8>, ()> {
    if text.is_empty() || text.len() > max_chars || text.len() % 4 == 1 {
        return Err(());
    }
    if !text
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(());
    }
    URL_SAFE_NO_PAD.decode(text).map_err(|_| ())
}

fn parse_counter(text: &str) -> Result<u64, ()> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    text.parse::<u64>().map_err(|_| ())
}

#[allow(clippy::too_many_arguments)]
pub fn build_transcript(
    device_id: &str,
    node_id: &str,
    mac: &str,
    firmware_version: &str,
    mobile_pub: &str,
    device_pub: &str,
    mobile_nonce: &str,
    device_nonce: &str,
) -> String {
    [
        format!("hatch-link-pairing-v{PAIRING_VERSION}"),
        format!("version={PAIRING_VERSION}"),
        "initiator_role=mobile".to_owned(),
        "responder_role=link".to_owned(),
        format!("device_id={device_id}"),
        format!("node_id={node_id}"),
        format!("mac={mac}"),
        format!("model={PAIRING_MODEL}"),
        format!("firmware_version={firmware_version}"),
        format!("selected_cipher_suite={PAIRING_SUITE}"),
        format!("pairing_auth={AUTH_COMMUNITY}"),
        "pairing_auth_epoch=0".to_owned(),
        format!("pairing_policy={POLICY_APP}"),
        "confirm_timeout_seconds=0".to_owned(),
        format!("mobile_pub={mobile_pub}"),
        format!("device_pub={device_pub}"),
        format!("mobile_nonce={mobile_nonce}"),
        format!("device_nonce={device_nonce}"),
    ]
    .join("\n")
}

/// Возвращает `(mobile_tx_key, mobile_rx_key, session_id)`.
///
/// `mobile_tx_key` расшифровывает записи от телефона к колонке;
/// `mobile_rx_key` шифрует записи от колонки к телефону.
pub fn derive_session_keys(
    ecdh_secret: &[u8],
    mobile_nonce: &[u8],
    device_nonce: &[u8],
    transcript_hash: &[u8],
) -> ([u8; 32], [u8; 32], [u8; SESSION_ID_BYTES]) {
    let mut salt_hasher = Sha256::new();
    salt_hasher.update(mobile_nonce);
    salt_hasher.update(device_nonce);
    salt_hasher.update(transcript_hash);
    let salt = salt_hasher.finalize();

    let hk = Hkdf::<Sha256>::new(Some(&salt), ecdh_secret);
    let mut session_secret = [0u8; 32];
    hk.expand(RECORD_LABEL.as_bytes(), &mut session_secret)
        .expect("32 bytes is valid HKDF-SHA256 output");

    let expand = Hkdf::<Sha256>::from_prk(&session_secret).expect("valid 32-byte PRK");
    let mut mobile_tx = [0u8; 32];
    let mut mobile_rx = [0u8; 32];
    expand
        .expand(b"mobile->device", &mut mobile_tx)
        .expect("32 bytes");
    expand
        .expand(b"device->mobile", &mut mobile_rx)
        .expect("32 bytes");

    let mut sid_hasher = Sha256::new();
    sid_hasher.update(SESSION_ID_LABEL);
    sid_hasher.update(transcript_hash);
    sid_hasher.update(ecdh_secret);
    let sid_full = sid_hasher.finalize();
    let mut session_id = [0u8; SESSION_ID_BYTES];
    session_id.copy_from_slice(&sid_full[..SESSION_ID_BYTES]);

    (mobile_tx, mobile_rx, session_id)
}

fn record_nonce(direction: u8, counter: u64) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[0] = direction;
    out[4..12].copy_from_slice(&counter.to_be_bytes());
    out
}

fn record_aad(session_id_b64: &str, direction: u8, counter: u64) -> Vec<u8> {
    let arrow = if direction == TO_DEVICE { "m2d" } else { "d2m" };
    format!("{RECORD_LABEL}|{session_id_b64}|{arrow}|{counter}").into_bytes()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairingState {
    Idle,
    WaitClientFinished,
    Ready,
    Provisioning,
}

#[derive(Clone, Debug)]
pub struct ProvisionCredentials {
    pub access_token: String,
    pub refresh_token: String,
    pub username: String,
    pub api_url: String,
    pub api_url_v2: String,
    pub noise_host: String,
    pub preferred_vm_id: String,
}

pub struct PairingSession {
    node_id: String,
    device_id: String,
    mac: String,
    firmware_version: String,
    sdk_token: Option<String>,
    generation: u64,
    state: PairingState,
    deadline: Option<Instant>,
    rx: Option<Aes256Gcm>,
    tx: Option<Aes256Gcm>,
    session_id_b64: String,
    rx_counter: u64,
    tx_counter: u64,
}

impl PairingSession {
    pub fn new(
        identity: &MuseIdentity,
        firmware_version: impl Into<String>,
        sdk_token: Option<String>,
    ) -> Self {
        let fw = firmware_version.into();
        Self {
            node_id: identity.setup_node_id(),
            device_id: identity.device_id(),
            mac: identity.mac.clone(),
            firmware_version: if fw.is_empty() { "unknown".into() } else { fw },
            sdk_token: sdk_token.filter(|s| !s.trim().is_empty()),
            generation: 1,
            state: PairingState::Idle,
            deadline: None,
            rx: None,
            tx: None,
            session_id_b64: String::new(),
            rx_counter: 0,
            tx_counter: 0,
        }
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn sdk_token(&self) -> Option<&str> {
        self.sdk_token.as_deref()
    }

    pub fn device_info_fields(&self, network_ready: bool) -> Value {
        json!({
            "type": "device_info",
            "node_id": self.node_id,
            "version": self.firmware_version,
            "device_id": self.device_id,
            "mac": self.mac,
            "model": PAIRING_MODEL,
            "pairing_protocol": PAIRING_VERSION,
            "pairing_auth": AUTH_COMMUNITY,
            "pairing_auth_epoch": 0,
            "pairing_policy": POLICY_APP,
            "build_sha": petrovich_core::GIT_SHA,
            "network_ready": network_ready,
        })
    }

    pub fn state(&mut self) -> PairingState {
        self.expire();
        self.state
    }

    pub fn confirmed(&mut self) -> bool {
        matches!(
            self.state(),
            PairingState::Ready | PairingState::Provisioning
        )
    }

    pub fn reset(&mut self) {
        self.generation += 1;
        self.clear();
    }

    fn clear(&mut self) {
        self.state = PairingState::Idle;
        self.deadline = None;
        self.rx = None;
        self.tx = None;
        self.session_id_b64.clear();
        self.rx_counter = 0;
        self.tx_counter = 0;
    }

    fn expire(&mut self) -> bool {
        if self.state == PairingState::Idle {
            return false;
        }
        if let Some(deadline) = self.deadline {
            if Instant::now() > deadline {
                self.clear();
                return true;
            }
        }
        false
    }

    pub fn handle_hello(&mut self, msg: &Value) -> Result<Value, &'static str> {
        let version_ok = msg
            .get("version")
            .and_then(Value::as_u64)
            .map(|v| v == PAIRING_VERSION)
            .unwrap_or(false);
        let auth_ok = msg.get("pairing_auth").and_then(Value::as_str) == Some(AUTH_COMMUNITY);
        let policy_ok = msg.get("pairing_policy").and_then(Value::as_str) == Some(POLICY_APP);
        if !version_ok || !auth_ok || !policy_ok {
            return Err(ERROR_INVALID_HELLO);
        }

        self.reset();

        let mobile_pub_b64 = msg
            .get("mobile_pub")
            .and_then(Value::as_str)
            .ok_or(ERROR_INVALID_HELLO)?;
        let mobile_nonce_b64 = msg
            .get("mobile_nonce")
            .and_then(Value::as_str)
            .ok_or(ERROR_INVALID_HELLO)?;
        let mobile_pub =
            b64url_decode(mobile_pub_b64, MAX_B64_CHARS).map_err(|_| ERROR_INVALID_HELLO)?;
        let mobile_nonce =
            b64url_decode(mobile_nonce_b64, MAX_B64_CHARS).map_err(|_| ERROR_INVALID_HELLO)?;
        if mobile_pub.len() != P256_POINT_BYTES
            || mobile_pub[0] != 0x04
            || mobile_nonce.len() != NONCE_BYTES
        {
            self.reset();
            return Err(ERROR_INVALID_HELLO);
        }
        let peer = PublicKey::from_sec1_bytes(&mobile_pub).map_err(|_| {
            self.reset();
            ERROR_INVALID_HELLO
        })?;

        let device_secret = EphemeralSecret::random(&mut OsRng);
        let device_pub_bytes = device_secret.public_key().to_encoded_point(false);
        let device_pub = device_pub_bytes.as_bytes();
        let mut device_nonce = [0u8; NONCE_BYTES];
        OsRng.fill_bytes(&mut device_nonce);

        let mobile_pub_enc = b64url_encode(&mobile_pub);
        let device_pub_enc = b64url_encode(device_pub);
        let mobile_nonce_enc = b64url_encode(&mobile_nonce);
        let device_nonce_enc = b64url_encode(&device_nonce);

        let transcript = build_transcript(
            &self.device_id,
            &self.node_id,
            &self.mac,
            &self.firmware_version,
            &mobile_pub_enc,
            &device_pub_enc,
            &mobile_nonce_enc,
            &device_nonce_enc,
        );
        let transcript_hash = Sha256::digest(transcript.as_bytes());
        let shared = device_secret.diffie_hellman(&peer);
        let (rx_key, tx_key, session_id) = derive_session_keys(
            shared.raw_secret_bytes().as_slice(),
            &mobile_nonce,
            &device_nonce,
            transcript_hash.as_slice(),
        );

        self.rx = Some(Aes256Gcm::new_from_slice(&rx_key).expect("32-byte key"));
        self.tx = Some(Aes256Gcm::new_from_slice(&tx_key).expect("32-byte key"));
        self.session_id_b64 = b64url_encode(&session_id);
        self.rx_counter = 0;
        self.tx_counter = 0;
        self.state = PairingState::WaitClientFinished;
        self.deadline = Some(Instant::now() + CLIENT_FINISHED_TIMEOUT);

        Ok(json!({
            "type": "pairing_ready",
            "version": PAIRING_VERSION,
            "device_id": self.device_id,
            "node_id": self.node_id,
            "mac": self.mac,
            "model": PAIRING_MODEL,
            "firmware_version": self.firmware_version,
            "pairing_auth": AUTH_COMMUNITY,
            "pairing_auth_epoch": 0,
            "pairing_policy": POLICY_APP,
            "device_pub": device_pub_enc,
            "device_nonce": device_nonce_enc,
            "transcript_hash": b64url_encode(transcript_hash.as_slice()),
            "session_id": self.session_id_b64,
        }))
    }

    pub fn decrypt(&mut self, envelope: &Value) -> Result<String, &'static str> {
        if self.expire() || self.state == PairingState::Idle {
            self.reset();
            return Err(ERROR_DECRYPT);
        }
        let sid_ok = envelope.get("session_id").and_then(Value::as_str)
            == Some(self.session_id_b64.as_str());
        if !sid_ok {
            self.reset();
            return Err(ERROR_DECRYPT);
        }
        let counter_str = envelope
            .get("counter")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                self.reset();
                ERROR_DECRYPT
            })?;
        let counter = parse_counter(counter_str).map_err(|_| {
            self.reset();
            ERROR_DECRYPT
        })?;
        if counter != self.rx_counter {
            self.reset();
            return Err(ERROR_DECRYPT);
        }
        let ct_b64 = envelope
            .get("ciphertext")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                self.reset();
                ERROR_DECRYPT
            })?;
        let tag_b64 = envelope.get("tag").and_then(Value::as_str).ok_or_else(|| {
            self.reset();
            ERROR_DECRYPT
        })?;
        let ciphertext = b64url_decode(ct_b64, MAX_CIPHERTEXT_B64_CHARS).map_err(|_| {
            self.reset();
            ERROR_DECRYPT
        })?;
        let tag = b64url_decode(tag_b64, MAX_B64_CHARS).map_err(|_| {
            self.reset();
            ERROR_DECRYPT
        })?;
        if tag.len() != TAG_BYTES {
            self.reset();
            return Err(ERROR_DECRYPT);
        }
        let mut combined = Vec::with_capacity(ciphertext.len() + tag.len());
        combined.extend_from_slice(&ciphertext);
        combined.extend_from_slice(&tag);
        let nonce_bytes = record_nonce(TO_DEVICE, counter);
        let aad = record_aad(&self.session_id_b64, TO_DEVICE, counter);
        let Some(cipher) = self.rx.as_ref() else {
            self.reset();
            return Err(ERROR_DECRYPT);
        };
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &combined,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                self.reset();
                ERROR_DECRYPT
            })?;
        let text = String::from_utf8(plaintext).map_err(|_| {
            self.reset();
            ERROR_DECRYPT
        })?;
        self.rx_counter += 1;
        Ok(text)
    }

    pub fn handle_client_finished(&mut self, cmd: &Value) -> u64 {
        let exact = cmd
            .as_object()
            .map(|o| {
                o.len() == 1
                    && o.get("action").and_then(Value::as_str) == Some("pairing_client_finished")
            })
            .unwrap_or(false);
        let ok = exact
            && !self.expire()
            && self.state == PairingState::WaitClientFinished
            && self.rx_counter == 1;
        if !ok {
            self.reset();
            return 0;
        }
        self.generation += 1;
        self.state = PairingState::Ready;
        self.deadline = Some(Instant::now() + CONFIRMED_TIMEOUT);
        self.generation
    }

    pub fn mark_provisioning(&mut self) -> u64 {
        if !self.expire() && self.state == PairingState::Ready {
            self.generation += 1;
            self.state = PairingState::Provisioning;
            self.deadline = Some(Instant::now() + PROVISIONING_TIMEOUT);
        }
        if self.state == PairingState::Provisioning {
            self.generation
        } else {
            0
        }
    }

    pub fn is_provisioning(&mut self, generation: u64) -> bool {
        generation != 0
            && generation == self.generation
            && !self.expire()
            && self.state == PairingState::Provisioning
    }

    pub fn extend_provisioning(&mut self, generation: u64) -> bool {
        let valid = self.is_provisioning(generation);
        if valid {
            self.deadline = Some(Instant::now() + PROVISIONING_TIMEOUT);
        }
        valid
    }

    pub fn encrypt_json(&mut self, plaintext: &str, generation: u64) -> Option<Value> {
        if (generation != 0 && generation != self.generation)
            || self.expire()
            || self.state == PairingState::Idle
        {
            return None;
        }
        let cipher = self.tx.as_ref()?;
        let counter = self.tx_counter;
        let nonce_bytes = record_nonce(FROM_DEVICE, counter);
        let aad = record_aad(&self.session_id_b64, FROM_DEVICE, counter);
        let sealed = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext.as_bytes(),
                    aad: &aad,
                },
            )
            .ok()?;
        if sealed.len() < TAG_BYTES {
            return None;
        }
        let split = sealed.len() - TAG_BYTES;
        self.tx_counter += 1;
        Some(json!({
            "type": "pairing_encrypted",
            "session_id": self.session_id_b64,
            "counter": counter.to_string(),
            "ciphertext": b64url_encode(&sealed[..split]),
            "tag": b64url_encode(&sealed[split..]),
        }))
    }

    pub fn encrypt_status(&mut self, status: &str, generation: u64) -> Option<Value> {
        let mut message = json!({
            "type": "status",
            "status": status,
        });
        if status == "pairing_confirmed" {
            if let Some(tok) = &self.sdk_token {
                message["sdk_token"] = Value::String(tok.clone());
            }
        }
        let plaintext = serde_json::to_string(&message).ok()?;
        self.encrypt_json(&plaintext, generation)
    }
}

/// Проверяет и разбирает зашифрованную команду `provision_v2`.
pub fn parse_provision_v2(cmd: &Value) -> Result<ProvisionCredentials, &'static str> {
    let text = |k: &str| cmd.get(k).and_then(Value::as_str).unwrap_or("");
    if !cmd.get("ssid").map(Value::is_string).unwrap_or(false)
        || !cmd.get("password").map(Value::is_string).unwrap_or(false)
        || text("access_token").is_empty()
        || text("refresh_token").is_empty()
        || text("token_type") != "device"
    {
        return Err("error_missing_credentials");
    }
    let api_url = text("api_url");
    let api_url_v2 = text("api_url_v2");
    let noise_host = text("noise_host");
    if !api_host_allowed(api_url)
        || !api_host_allowed(api_url_v2)
        || !noise_host_allowed(noise_host)
    {
        return Err("error_invalid_host");
    }
    Ok(ProvisionCredentials {
        access_token: text("access_token").to_owned(),
        refresh_token: text("refresh_token").to_owned(),
        username: text("username").to_owned(),
        api_url: if api_url.starts_with("https://") {
            api_url.to_owned()
        } else {
            String::new()
        },
        api_url_v2: if api_url_v2.starts_with("https://") {
            api_url_v2.to_owned()
        } else {
            String::new()
        },
        noise_host: noise_host.to_owned(),
        preferred_vm_id: sanitize_preferred_vm(cmd.get("preferred_vm_id")),
    })
}

/// Исходящее действие контроллера BLE-настройки к транспорту.
#[derive(Debug)]
pub enum BleAction {
    /// Отправить JSON/текстовый ответ в TX-характеристику (чанкируется по MTU).
    Send(Vec<u8>),
    /// Разорвать BLE-соединение после задержки (после ошибки расшифровки).
    DisconnectAfter(Duration),
    /// Завершить сопряжение с выданными учётными данными от телефона.
    Provision {
        generation: u64,
        credentials: ProvisionCredentials,
    },
}

const SENSITIVE_ACTIONS: &[&str] = &[
    "provision",
    "provision_v2",
    "wifi_scan",
    "ota",
    "device.ota",
    "unpair",
    "set_wifi",
    "set_auth",
];

const PLAINTEXT_STATUSES: &[&str] = &[
    "error_encryption_required",
    "error_pairing_invalid_hello",
    "error_pairing_unavailable",
    "error_pairing_decrypt",
];

/// Независимый от BlueZ контроллер BLE-команд сопряжения Muse.
pub struct SetupController {
    pub pairing: PairingSession,
    assembler: ChunkAssembler,
    plaintext_blocked: bool,
    provisioning: bool,
    network_ready: bool,
}

impl SetupController {
    pub fn new(pairing: PairingSession, network_ready: bool) -> Self {
        Self {
            pairing,
            assembler: ChunkAssembler::default(),
            plaintext_blocked: false,
            provisioning: false,
            network_ready,
        }
    }

    pub fn set_network_ready(&mut self, ready: bool) {
        self.network_ready = ready;
    }

    pub fn on_disconnect(&mut self) {
        self.assembler.reset();
        self.plaintext_blocked = false;
        self.provisioning = false;
        self.pairing.reset();
    }

    pub fn finish_provisioning(&mut self) {
        self.provisioning = false;
    }

    /// Обрабатывает один входящий BLE-пакет (write).
    pub fn on_write(&mut self, packet: &[u8]) -> Vec<BleAction> {
        let Some(msg) = self.assembler.feed(packet) else {
            return Vec::new();
        };
        self.handle_message(&msg, false)
    }

    pub fn handle_message(&mut self, raw: &[u8], decrypted: bool) -> Vec<BleAction> {
        let mut out = Vec::new();
        let Ok(text) = std::str::from_utf8(raw) else {
            self.push_status(&mut out, "error_invalid_command", 0);
            return out;
        };
        let Ok(cmd) = serde_json::from_str::<Value>(text) else {
            self.push_status(&mut out, "error_invalid_command", 0);
            return out;
        };
        if !cmd.is_object() {
            self.push_status(&mut out, "error_invalid_command", 0);
            return out;
        }
        let action = cmd.get("action").and_then(Value::as_str).unwrap_or("");
        tracing::info!(
            "Muse BLE RX action: {}{}",
            if action.is_empty() { "?" } else { action },
            if decrypted { " (encrypted)" } else { "" }
        );

        if !decrypted && action == "pairing_client_hello" {
            match self.pairing.handle_hello(&cmd) {
                Ok(ready) => {
                    self.plaintext_blocked = true;
                    out.push(BleAction::Send(
                        serde_json::to_vec(&ready).unwrap_or_default(),
                    ));
                }
                Err(status) => self.push_status(&mut out, status, 0),
            }
        } else if !decrypted && action == "pairing_encrypted" {
            match self.pairing.decrypt(&cmd) {
                Ok(plain) => return self.handle_message(plain.as_bytes(), true),
                Err(status) => {
                    self.push_status(&mut out, status, 0);
                    out.push(BleAction::DisconnectAfter(Duration::from_millis(300)));
                }
            }
        } else if action == "get_device_info" {
            let info = self.pairing.device_info_fields(self.network_ready);
            out.push(BleAction::Send(
                serde_json::to_vec(&info).unwrap_or_default(),
            ));
        } else if !decrypted && self.plaintext_blocked {
            tracing::warn!("Muse BLE: plaintext '{action}' проигнорирован после hello");
        } else if !decrypted && SENSITIVE_ACTIONS.contains(&action) {
            self.push_status(&mut out, "error_encryption_required", 0);
        } else if decrypted && action == "pairing_client_finished" {
            let gen = self.pairing.handle_client_finished(&cmd);
            if gen == 0 {
                self.push_status(&mut out, "error_pairing_decrypt", 0);
                out.push(BleAction::DisconnectAfter(Duration::from_millis(300)));
            } else {
                tracing::info!("Muse BLE: сопряжение подтверждено (confirm_app)");
                self.push_status(&mut out, "pairing_confirmed", gen);
            }
        } else if decrypted && SENSITIVE_ACTIONS.contains(&action) && !self.pairing.confirmed() {
            self.push_status(&mut out, "error_pairing_confirm_required", 0);
        } else if decrypted && action == "wifi_scan" {
            let networks = if self.network_ready {
                json!([{"ssid": "Station-Online", "rssi": -40, "security": "wpa2"}])
            } else {
                json!([])
            };
            self.push_encrypted_json(
                &mut out,
                &json!({"type": "wifi_scan_result", "networks": networks}),
                0,
            );
        } else if decrypted && action == "provision_v2" {
            let creds = match parse_provision_v2(&cmd) {
                Ok(c) => c,
                Err(status) => {
                    self.push_status(&mut out, status, 0);
                    return out;
                }
            };
            if self.provisioning {
                self.push_status(&mut out, "error_operation_in_progress", 0);
                return out;
            }
            let gen = self.pairing.mark_provisioning();
            if gen == 0 {
                self.push_status(&mut out, "error_pairing_confirm_required", 0);
                return out;
            }
            self.provisioning = true;
            out.push(BleAction::Provision {
                generation: gen,
                credentials: creds,
            });
        } else {
            self.push_status(&mut out, "error_unknown_action", 0);
        }
        out
    }

    pub fn encode_status(&mut self, status: &str, generation: u64) -> Option<Vec<u8>> {
        if let Some(env) = self.pairing.encrypt_status(status, generation) {
            return serde_json::to_vec(&env).ok();
        }
        if generation != 0 || self.plaintext_blocked || !PLAINTEXT_STATUSES.contains(&status) {
            return None;
        }
        Some(status.as_bytes().to_vec())
    }

    fn push_status(&mut self, out: &mut Vec<BleAction>, status: &str, generation: u64) {
        if let Some(bytes) = self.encode_status(status, generation) {
            out.push(BleAction::Send(bytes));
        }
    }

    fn push_encrypted_json(&mut self, out: &mut Vec<BleAction>, obj: &Value, generation: u64) {
        if let Ok(plain) = serde_json::to_string(obj) {
            if let Some(env) = self.pairing.encrypt_json(&plain, generation) {
                if let Ok(bytes) = serde_json::to_vec(&env) {
                    out.push(BleAction::Send(bytes));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mobile_encrypt(tx_key: &[u8; 32], session_id_b64: &str, counter: u64, plain: &str) -> Value {
        let cipher = Aes256Gcm::new_from_slice(tx_key).unwrap();
        let nonce = record_nonce(TO_DEVICE, counter);
        let aad = record_aad(session_id_b64, TO_DEVICE, counter);
        let sealed = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: plain.as_bytes(),
                    aad: &aad,
                },
            )
            .unwrap();
        let split = sealed.len() - TAG_BYTES;
        json!({
            "action": "pairing_encrypted",
            "session_id": session_id_b64,
            "counter": counter.to_string(),
            "ciphertext": b64url_encode(&sealed[..split]),
            "tag": b64url_encode(&sealed[split..]),
        })
    }

    fn mobile_decrypt(rx_key: &[u8; 32], env: &Value) -> Value {
        let sid = env["session_id"].as_str().unwrap();
        let counter: u64 = env["counter"].as_str().unwrap().parse().unwrap();
        let ct = b64url_decode(
            env["ciphertext"].as_str().unwrap(),
            MAX_CIPHERTEXT_B64_CHARS,
        )
        .unwrap();
        let tag = b64url_decode(env["tag"].as_str().unwrap(), MAX_B64_CHARS).unwrap();
        let mut combined = ct;
        combined.extend_from_slice(&tag);
        let cipher = Aes256Gcm::new_from_slice(rx_key).unwrap();
        let nonce = record_nonce(FROM_DEVICE, counter);
        let aad = record_aad(sid, FROM_DEVICE, counter);
        let pt = cipher
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &combined,
                    aad: &aad,
                },
            )
            .unwrap();
        serde_json::from_slice(&pt).unwrap()
    }

    #[test]
    fn chunk_roundtrip_and_unchunked() {
        let mut asm = ChunkAssembler::default();
        assert_eq!(
            asm.feed(br#"{"action":"get_device_info"}"#).unwrap(),
            br#"{"action":"get_device_info"}"#
        );

        let payload = vec![b'a'; 500];
        let packets = encode_chunks(&payload, 23).unwrap();
        assert!(packets.len() > 20);
        let mut got = None;
        for p in packets {
            got = asm.feed(&p);
        }
        assert_eq!(got.unwrap(), payload);
    }

    #[test]
    fn identity_format_matches_sdk() {
        let id = MuseIdentity::from_octets([0x02, 0x11, 0x22, 0x33, 0xab, 0xcd]);
        assert!(MuseIdentity::is_valid_mac(&id.mac));
        assert_eq!(id.suffix(), "33abcd");
        assert_eq!(id.setup_node_id(), "gadget-33abcd");
        assert_eq!(id.device_id(), "hatch-link:02:11:22:33:ab:cd");
        assert_eq!(id.ble_name(), "MuseGadget33ABCD");
    }

    #[test]
    fn full_v5_pairing_and_provision_handshake() {
        let id = MuseIdentity::from_octets([0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee]);
        let session = PairingSession::new(&id, "0.4.5", Some("mgst_test_token".into()));
        let mut ctrl = SetupController::new(session, true);

        // 1. get_device_info in plaintext
        let actions = ctrl.on_write(br#"{"action":"get_device_info"}"#);
        let BleAction::Send(bytes) = &actions[0] else {
            panic!("expected Send");
        };
        let info: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(info["type"], "device_info");
        assert_eq!(info["node_id"], "gadget-ccddee");
        assert_eq!(info["pairing_protocol"], 5);
        assert_eq!(info["network_ready"], true);

        // 2. pairing_client_hello
        let mobile_secret = EphemeralSecret::random(&mut OsRng);
        let mobile_pub_pt = mobile_secret.public_key().to_encoded_point(false);
        let mobile_nonce = [7u8; NONCE_BYTES];
        let hello = json!({
            "action": "pairing_client_hello",
            "version": 5,
            "pairing_auth": "none",
            "pairing_policy": "confirm_app",
            "mobile_pub": b64url_encode(mobile_pub_pt.as_bytes()),
            "mobile_nonce": b64url_encode(&mobile_nonce),
        });
        let actions = ctrl.on_write(hello.to_string().as_bytes());
        let BleAction::Send(ready_bytes) = &actions[0] else {
            panic!("expected pairing_ready");
        };
        let ready: Value = serde_json::from_slice(ready_bytes).unwrap();
        assert_eq!(ready["type"], "pairing_ready");

        let device_pub_bytes =
            b64url_decode(ready["device_pub"].as_str().unwrap(), MAX_B64_CHARS).unwrap();
        let device_nonce =
            b64url_decode(ready["device_nonce"].as_str().unwrap(), MAX_B64_CHARS).unwrap();
        let transcript_hash =
            b64url_decode(ready["transcript_hash"].as_str().unwrap(), MAX_B64_CHARS).unwrap();
        let session_id_b64 = ready["session_id"].as_str().unwrap().to_owned();

        let device_pub = PublicKey::from_sec1_bytes(&device_pub_bytes).unwrap();
        let shared = mobile_secret.diffie_hellman(&device_pub);
        let (m_tx, m_rx, sid) = derive_session_keys(
            shared.raw_secret_bytes().as_slice(),
            &mobile_nonce,
            &device_nonce,
            &transcript_hash,
        );
        assert_eq!(b64url_encode(&sid), session_id_b64);

        // 3. encrypted pairing_client_finished
        let fin_env = mobile_encrypt(
            &m_tx,
            &session_id_b64,
            0,
            r#"{"action":"pairing_client_finished"}"#,
        );
        let actions = ctrl.on_write(fin_env.to_string().as_bytes());
        let BleAction::Send(conf_bytes) = &actions[0] else {
            panic!("expected pairing_confirmed");
        };
        let conf_env: Value = serde_json::from_slice(conf_bytes).unwrap();
        let conf = mobile_decrypt(&m_rx, &conf_env);
        assert_eq!(conf["status"], "pairing_confirmed");
        assert_eq!(conf["sdk_token"], "mgst_test_token");

        // 4. encrypted provision_v2
        let prov_plain = json!({
            "action": "provision_v2",
            "ssid": "",
            "password": "",
            "token_type": "device",
            "access_token": "dev_tok_123",
            "refresh_token": "ref_tok_456",
            "username": "max",
            "api_url_v2": "https://api.muse.ai",
            "noise_host": "hatch.metaaivm.com",
            "preferred_vm_id": "vm-42",
        });
        let prov_env = mobile_encrypt(&m_tx, &session_id_b64, 1, &prov_plain.to_string());
        let actions = ctrl.on_write(prov_env.to_string().as_bytes());
        match &actions[0] {
            BleAction::Provision { credentials, .. } => {
                assert_eq!(credentials.access_token, "dev_tok_123");
                assert_eq!(credentials.refresh_token, "ref_tok_456");
                assert_eq!(credentials.preferred_vm_id, "vm-42");
                assert_eq!(credentials.api_url_v2, "https://api.muse.ai");
            }
            other => panic!("expected Provision, got {other:?}"),
        }
    }

    #[test]
    fn sdk_token_prefix_detected() {
        assert!(is_sdk_token(
            "mgst_Rg_cTkPlmJ0Ngb_S6PsyBGJoeqVRGL05O5oDdWinkXs"
        ));
        assert!(!is_sdk_token("dev_tok_123"));
        assert!(!is_sdk_token(""));
    }

    #[test]
    fn server_hosts_allowlist_rejects_evil_host() {
        assert!(api_host_allowed(""));
        assert!(api_host_allowed("https://api.muse.ai"));
        assert!(!api_host_allowed("https://evil.example"));
        assert!(noise_host_allowed("hatch.metaaivm.com"));
        assert!(!noise_host_allowed("evil.example"));
    }
}

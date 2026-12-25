//! Применение пользовательских имён устройства: hostname (ядро и DHCP) и BlueZ alias.
//!
//! Пустые значения означают «не трогать системные настройки». Ошибки логируются
//! как предупреждения и не мешают запуску демона.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use petrovich_core::config::{validate_bluetooth_name, validate_hostname};
use petrovich_tools::bluetooth::Bluetooth;

const DHCPCD_BIN: &str = "/sbin/dhcpcd";
const DHCPCD_CONF: &str = "/etc/dhcpcd.conf";
const DHCPCD_PID: &str = "/var/run/dhcpcd/pid";
const DHCPCD_RUN_CONF: &str = "/run/petrovich-dhcpcd.conf";
const DHCPCD_MARKER: &str = "/run/petrovich-dhcpcd.hostname";

/// Возвращает текущий системный hostname ядра.
pub fn current_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: указатель и размер соответствуют локальному буферу.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = std::str::from_utf8(&buf[..end]).ok()?.trim().to_owned();
    (!name.is_empty()).then_some(name)
}

/// Меняет hostname ядра через `sethostname(2)`.
/// Возвращает `true`, если имя было изменено.
pub fn apply_kernel_hostname(name: &str) -> Result<bool> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(false);
    }
    validate_hostname(name).map_err(|e| anyhow::anyhow!("hostname: {e}"))?;
    if current_hostname().as_deref() == Some(name) {
        return Ok(false);
    }
    // SAFETY: передаём валидный ASCII-слайс и его точную длину.
    let rc = unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("sethostname");
    }
    Ok(true)
}

/// Формирует копию `dhcpcd.conf` с активной директивой `hostname <name>`.
pub fn build_dhcpcd_conf(base: &str, hostname: &str) -> String {
    let mut replaced = false;
    let mut out = String::with_capacity(base.len() + hostname.len() + 32);
    for line in base.lines() {
        let trimmed = line.trim();
        let is_hostname_directive = trimmed == "hostname"
            || trimmed.starts_with("hostname ")
            || trimmed.starts_with("hostname\t")
            || trimmed == "#hostname"
            || trimmed.starts_with("#hostname ")
            || trimmed.starts_with("#hostname\t")
            || trimmed == "# hostname"
            || trimmed.starts_with("# hostname ");
        if is_hostname_directive {
            if !replaced {
                out.push_str("hostname ");
                out.push_str(hostname);
                out.push('\n');
                replaced = true;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !replaced {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("hostname ");
        out.push_str(hostname);
        out.push('\n');
    }
    out
}

/// Обновляет hostname в работающем `dhcpcd` (для передачи Option 12 роутеру)
/// через временный конфиг в `/run`, не затрагивая read-only `/etc/dhcpcd.conf`.
pub fn apply_dhcpcd_hostname(hostname: &str) -> Result<bool> {
    let hostname = hostname.trim();
    if hostname.is_empty() {
        return Ok(false);
    }
    validate_hostname(hostname).map_err(|e| anyhow::anyhow!("hostname: {e}"))?;
    if !Path::new(DHCPCD_BIN).exists()
        || !Path::new(DHCPCD_CONF).exists()
        || !Path::new(DHCPCD_PID).exists()
    {
        return Ok(false);
    }
    if std::fs::read_to_string(DHCPCD_MARKER)
        .map(|s| s.trim() == hostname)
        .unwrap_or(false)
    {
        return Ok(false);
    }
    let base =
        std::fs::read_to_string(DHCPCD_CONF).with_context(|| format!("чтение {DHCPCD_CONF}"))?;
    let conf = build_dhcpcd_conf(&base, hostname);
    std::fs::write(DHCPCD_RUN_CONF, conf).with_context(|| format!("запись {DHCPCD_RUN_CONF}"))?;

    // В штатном /etc/dhcpcd.conf включён `persistent`, поэтому остановка
    // менеджера сохраняет IP-адрес и текущие соединения.
    let stop_status = Command::new(DHCPCD_BIN)
        .arg("-x")
        .status()
        .context("запуск dhcpcd -x")?;
    if !stop_status.success() {
        bail!("dhcpcd -x завершился с кодом {:?}", stop_status.code());
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Path::new(DHCPCD_PID).exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }

    let start_status = Command::new(DHCPCD_BIN)
        .args(["-f", DHCPCD_RUN_CONF])
        .status()
        .context("запуск dhcpcd с новым конфигом")?;
    if !start_status.success() {
        tracing::warn!(
            "dhcpcd -f {DHCPCD_RUN_CONF} завершился с кодом {:?}; возвращаю {DHCPCD_CONF}",
            start_status.code()
        );
        let _ = Command::new(DHCPCD_BIN).args(["-f", DHCPCD_CONF]).status();
        bail!("dhcpcd -f {DHCPCD_RUN_CONF}: код {:?}", start_status.code());
    }
    let _ = std::fs::write(DHCPCD_MARKER, hostname);
    Ok(true)
}

/// Применяет имя Bluetooth-адаптера через BlueZ (`bluetoothctl system-alias`).
pub async fn apply_bluetooth_name(name: &str) -> Result<bool> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(false);
    }
    validate_bluetooth_name(name).map_err(|e| anyhow::anyhow!("bluetooth_name: {e}"))?;
    Bluetooth::default().set_alias(name).await
}

/// Применяет сетевое имя (в ядре сразу, DHCP — в фоне) и имя Bluetooth в фоне.
pub fn spawn_apply_device_names(hostname: String, bluetooth_name: String) {
    let hostname = hostname.trim().to_owned();
    let bluetooth_name = bluetooth_name.trim().to_owned();
    if !hostname.is_empty() {
        match apply_kernel_hostname(&hostname) {
            Ok(true) => tracing::info!("имя устройства (hostname): «{hostname}»"),
            Ok(false) => {}
            Err(e) => tracing::warn!("не удалось задать hostname «{hostname}»: {e:#}"),
        }
        tokio::task::spawn_blocking(move || match apply_dhcpcd_hostname(&hostname) {
            Ok(true) => tracing::info!("dhcpcd обновлён с hostname «{hostname}»"),
            Ok(false) => {}
            Err(e) => tracing::warn!("не удалось передать hostname в dhcpcd: {e:#}"),
        });
    }
    if !bluetooth_name.is_empty() {
        tokio::spawn(async move {
            match apply_bluetooth_name(&bluetooth_name).await {
                Ok(true) => tracing::info!("имя Bluetooth: «{bluetooth_name}»"),
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!("не удалось задать имя Bluetooth «{bluetooth_name}»: {e:#}")
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dhcpcd_conf_uncomments_hostname_directive() {
        let base = "# Inform the DHCP server\n#hostname\nduid\npersistent\n";
        let out = build_dhcpcd_conf(base, "Petrovich");
        assert!(out.contains("hostname Petrovich\n"), "{out}");
        assert!(!out.contains("#hostname"), "{out}");
        assert!(out.contains("duid\n"));
        assert!(out.contains("persistent\n"));
    }

    #[test]
    fn dhcpcd_conf_appends_when_missing_and_deduplicates() {
        let no_dir = "duid\npersistent\n";
        assert_eq!(
            build_dhcpcd_conf(no_dir, "Petrovich"),
            "duid\npersistent\nhostname Petrovich\n"
        );
        let dup = "hostname Old\n#hostname\nduid\n";
        let out = build_dhcpcd_conf(dup, "Petrovich");
        assert_eq!(out, "hostname Petrovich\nduid\n");
    }

    #[test]
    fn current_hostname_returns_non_empty_string() {
        let h = current_hostname().expect("hostname");
        assert!(!h.is_empty());
    }
}

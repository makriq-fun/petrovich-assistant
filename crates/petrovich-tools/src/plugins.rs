//! Один каталог — один доверенный инструмент. Оболочка и аргументы командной
//! строки в протоколе не участвуют. Манифест задаёт и схему LLM, и проверки.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use petrovich_core::chat::ToolDefinition;
use petrovich_core::config::PluginsConfig;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::registry::ToolContext;

const MAX_MANIFEST: u64 = 16 * 1024;
const MAX_INPUT: usize = 16 * 1024;
const MAX_OUTPUT: u64 = 8_000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    protocol: u32,
    name: String,
    description: String,
    executable: PathBuf,
    timeout_ms: u64,
    #[serde(default)]
    parameters: BTreeMap<String, Parameter>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    String,
    Integer,
    Boolean,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Parameter {
    #[serde(rename = "type")]
    kind: Kind,
    #[serde(default, skip_serializing)]
    required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(rename = "enum", skip_serializing_if = "Option::is_none")]
    choices: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minimum: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    maximum: Option<i64>,
}

fn valid_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

impl Parameter {
    fn check(&self, key: &str) -> Result<()> {
        ensure!(valid_name(key), "недопустимое имя параметра {key}");
        if let Some(items) = &self.choices {
            ensure!(
                matches!(self.kind, Kind::String)
                    && !items.is_empty()
                    && items.iter().collect::<BTreeSet<_>>().len() == items.len(),
                "{key}: enum требует непустого списка уникальных строк и типа string"
            );
        }
        if self.minimum.is_some() || self.maximum.is_some() {
            ensure!(
                matches!(self.kind, Kind::Integer)
                    && self.minimum.unwrap_or(i64::MIN) <= self.maximum.unwrap_or(i64::MAX),
                "{key}: неверный диапазон integer"
            );
        }
        Ok(())
    }

    fn accepts(&self, value: &Value) -> bool {
        match self.kind {
            Kind::Boolean => value.is_boolean(),
            Kind::String => value.as_str().is_some_and(|s| {
                self.choices
                    .as_ref()
                    .is_none_or(|items| items.iter().any(|item| item == s))
            }),
            Kind::Integer => value.as_i64().is_some_and(|n| {
                self.minimum.is_none_or(|min| n >= min) && self.maximum.is_none_or(|max| n <= max)
            }),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    success: bool,
    message: String,
}

#[derive(Debug)]
pub struct Plugin {
    manifest: Manifest,
    dir: PathBuf,
}

fn metadata(path: &Path) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path).with_context(|| path.display().to_string())?;
    // SAFETY: geteuid не принимает указателей.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        meta.uid() == 0 || meta.uid() == uid,
        "{}: недоверенный владелец",
        path.display()
    );
    ensure!(
        !meta.is_symlink() && meta.permissions().mode() & 0o022 == 0,
        "{}: запрещены симлинки и запись для группы или остальных",
        path.display()
    );
    Ok(meta)
}

impl Plugin {
    /// Чтение для диагностики не даёт разрешения на запуск.
    pub fn inspect(root: &Path, name: &str) -> Result<Self> {
        ensure!(valid_name(name), "недопустимое имя плагина");
        ensure!(
            !ToolContext::BUILTINS.contains(&name) && name != "not_for_me",
            "имя занято встроенным инструментом"
        );
        let dir = root.join(name);
        ensure!(
            root.is_absolute() && metadata(root)?.is_dir() && metadata(&dir)?.is_dir(),
            "ожидался абсолютный путь к каталогу плагина"
        );
        let file = dir.join("plugin.toml");
        ensure!(
            metadata(&file)?.is_file(),
            "ожидался обычный файл plugin.toml"
        );
        let mut text = String::new();
        fs::File::open(file)?
            .take(MAX_MANIFEST + 1)
            .read_to_string(&mut text)?;
        ensure!(
            text.len() as u64 <= MAX_MANIFEST,
            "plugin.toml больше {MAX_MANIFEST} байт"
        );
        let m: Manifest = toml::from_str(&text).context("ошибка в plugin.toml")?;
        ensure!(m.protocol == 1, "поддерживается только protocol = 1");
        ensure!(m.name == name, "name должен совпадать с именем каталога");
        ensure!(!m.description.trim().is_empty(), "отсутствует описание");
        ensure!(
            (1..=60_000).contains(&m.timeout_ms),
            "timeout_ms вне 1..60000"
        );
        for (key, p) in &m.parameters {
            p.check(key)?;
        }
        let mut parts = m
            .executable
            .components()
            .filter(|c| *c != Component::CurDir);
        ensure!(
            matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none(),
            "executable должен указывать на файл в каталоге плагина"
        );
        let plugin = Self { manifest: m, dir };
        plugin.executable()?;
        Ok(plugin)
    }

    fn executable(&self) -> Result<PathBuf> {
        let path = self.dir.join(&self.manifest.executable);
        let meta = metadata(&path)?;
        ensure!(
            meta.is_file() && meta.permissions().mode() & 0o111 != 0,
            "{}: нужен обычный исполняемый файл",
            path.display()
        );
        Ok(path)
    }

    pub fn definition(&self) -> ToolDefinition {
        let m = &self.manifest;
        let required: Vec<_> = m
            .parameters
            .iter()
            .filter_map(|(key, p)| p.required.then_some(key))
            .collect();
        ToolDefinition::new(
            &m.name,
            &m.description,
            json!({
                "type":"object", "properties":m.parameters, "required":required, "additionalProperties":false
            }),
        )
    }

    fn validate(&self, args: &str) -> Result<Vec<u8>> {
        ensure!(args.len() <= MAX_INPUT, "аргументы больше {MAX_INPUT} байт");
        let args: BTreeMap<String, Value> =
            serde_json::from_str(args).context("аргументы должны быть JSON-объектом")?;
        let params = &self.manifest.parameters;
        for key in args.keys() {
            ensure!(params.contains_key(key), "неизвестный параметр {key}");
        }
        for (key, p) in params {
            match args.get(key) {
                None if p.required => bail!("нет обязательного параметра {key}"),
                Some(value) if !p.accepts(value) => bail!("недопустимое значение {key}"),
                _ => {}
            }
        }
        let mut input = serde_json::to_vec(&args)?;
        input.push(b'\n');
        Ok(input)
    }

    async fn run(&self, args: &str) -> Result<String> {
        let input = self.validate(args)?;
        let ms = self.manifest.timeout_ms;
        tokio::time::timeout(Duration::from_millis(ms), self.exchange(input))
            .await
            .with_context(|| format!("тайм-аут плагина {ms} мс"))?
    }

    async fn exchange(&self, input: Vec<u8>) -> Result<String> {
        // Каталог мог измениться между загрузкой схемы и вызовом.
        ensure!(
            metadata(self.dir.parent().context("нет корня плагинов")?)?.is_dir()
                && metadata(&self.dir)?.is_dir(),
            "каталог плагина недоступен"
        );
        let mut child = Command::new(self.executable()?)
            .current_dir(&self.dir)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .context("запуск плагина")?;
        let mut group = ProcessGroup(child.id());
        let mut stdin = child.stdin.take().context("stdin плагина")?;
        let mut stdout = child
            .stdout
            .take()
            .context("stdout плагина")?
            .take(MAX_OUTPUT + 1);
        let mut buf = Vec::new();
        // Читать и писать параллельно, чтобы не зависнуть на заполненной трубе.
        tokio::try_join!(
            async move { stdin.write_all(&input).await },
            stdout.read_to_end(&mut buf)
        )?;
        ensure!(
            buf.len() as u64 <= MAX_OUTPUT,
            "ответ больше {MAX_OUTPUT} байт"
        );
        let status = child.wait().await?;
        group.0 = None;
        ensure!(status.success(), "плагин завершился с ошибкой ({status})");
        let reply: Reply = serde_json::from_slice(&buf).context("неверный ответ плагина")?;
        ensure!(!reply.message.trim().is_empty(), "пустой ответ плагина");
        ensure!(reply.success, "ошибка плагина: {}", reply.message);
        Ok(reply.message)
    }
}

// При отмене хода, тайм-ауте или переполнении stdout завершаем также
// дочерние процессы, которые могут удерживать трубу открытой.
struct ProcessGroup(Option<u32>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: до wait PID принадлежит запущенному нами лидеру новой группы.
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct Plugins(BTreeMap<String, Plugin>);

impl Plugins {
    /// Ошибка одного плагина не должна лишать пользователя остальных.
    pub fn load(config: &PluginsConfig) -> (Self, Vec<String>) {
        let mut plugins = Self::default();
        let mut errors = Vec::new();
        for name in &config.enabled {
            match Plugin::inspect(&config.dir, name) {
                Ok(plugin) => {
                    plugins.0.insert(name.clone(), plugin);
                }
                Err(e) => errors.push(format!("{name}: {e:#}")),
            }
        }
        (plugins, errors)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    pub(crate) fn definitions(&self) -> impl Iterator<Item = ToolDefinition> + '_ {
        self.0.values().map(Plugin::definition)
    }

    pub async fn run(&self, name: &str, args: &str) -> Result<String> {
        let plugin = self
            .0
            .get(name)
            .context("плагин не разрешён или не загружен")?;
        plugin.run(args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::{tempdir, TempDir};

    const MANIFEST: &str = r#"
protocol = 1
name = "demo"
description = "Демо"
executable = "./run"
timeout_ms = 2000

[parameters.mode]
type = "string"
enum = ["on", "off"]
required = true

[parameters.level]
type = "integer"
minimum = 0
maximum = 100

[parameters.silent]
type = "boolean"
"#;

    fn fixture(script: &str) -> TempDir {
        let root = tempdir().unwrap();
        let dir = root.path().join("demo");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("plugin.toml"), MANIFEST).unwrap();
        fs::write(dir.join("run"), format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(dir.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    #[test]
    fn rejects_bad_manifests_and_reserved_names() {
        let root = fixture("exit 0");
        for name in ["time", "not_for_me", "../demo", "/tmp"] {
            assert!(Plugin::inspect(root.path(), name).is_err());
        }
        for (from, to) in [
            ("protocol = 1", "protocol = 2"),
            ("demo", "other"),
            ("./run", "../run"),
            ("./run", "/bin/sh"),
            ("2000", "0"),
            ("2000", "60001"),
            ("maximum", "max"),
            ("minimum = 0", "minimum = 101"),
            ("string", "boolean"),
            ("boolean", "unknown"),
        ] {
            fs::write(
                root.path().join("demo/plugin.toml"),
                MANIFEST.replace(from, to),
            )
            .unwrap();
            assert!(Plugin::inspect(root.path(), "demo").is_err(), "{to}");
        }
    }

    #[test]
    fn refuses_writable_or_linked_files() {
        let root = fixture("exit 0");
        let run = root.path().join("demo/run");
        for mode in [0o600, 0o777] {
            fs::set_permissions(&run, fs::Permissions::from_mode(mode)).unwrap();
            assert!(Plugin::inspect(root.path(), "demo").is_err());
        }
        fs::remove_file(&run).unwrap();
        symlink("/bin/sh", &run).unwrap();
        assert!(Plugin::inspect(root.path(), "demo").is_err());
    }

    #[tokio::test]
    async fn schema_and_checks_agree_before_running() {
        let root = fixture(
            r#"
test -z "$HOME" || exit 1
IFS= read -r request || exit 2
test "$request" = '{"level":100,"mode":"on","silent":true}' || exit 3
echo '{"success":true,"message":"ОК"}'
"#,
        );
        let plugin = Plugin::inspect(root.path(), "demo").unwrap();
        let schema = plugin.definition().function.parameters;
        assert_eq!(schema["required"], json!(["mode"]));
        assert_eq!(schema["properties"]["mode"]["enum"], json!(["on", "off"]));
        assert_eq!(schema["properties"]["level"]["maximum"], 100);
        assert_eq!(schema["additionalProperties"], false);
        for bad in [
            "[]",
            "{}",
            "bad",
            r#"{"mode":"ok"}"#,
            r#"{"mode":"on","level":101}"#,
            r#"{"mode":"on","level":-1}"#,
            r#"{"mode":"on","level":0.1}"#,
            r#"{"mode":"on","silent":1}"#,
            r#"{"mode":"off","cmd":"x"}"#,
        ] {
            assert!(plugin.validate(bad).is_err(), "{bad}");
        }
        assert!(plugin.validate(&" ".repeat(MAX_INPUT + 1)).is_err());
        assert_eq!(
            plugin
                .run(r#"{"mode": "on","silent":true,"level":100}"#)
                .await
                .unwrap(),
            "ОК"
        );
    }

    #[tokio::test]
    async fn rejects_failed_malformed_and_oversize_responses() {
        for (script, reason) in [
            ("exit 7", "завершился"),
            ("echo oops", "неверный ответ"),
            (r#"echo '{"success":false,"message":"сбой"}'"#, "сбой"),
            (r#"printf '%09000d' 1"#, "больше"),
        ] {
            let root = fixture(&format!("read -r request\n{script}"));
            let plugin = Plugin::inspect(root.path(), "demo").unwrap();
            let e = plugin.run(r#"{"mode":"on"}"#).await.unwrap_err();
            assert!(e.to_string().contains(reason), "{e:#}");
        }
    }

    #[tokio::test]
    async fn timeout_stops_the_process_group() {
        let root = fixture("(sleep 0.4; touch leaked) & wait");
        let mut plugin = Plugin::inspect(root.path(), "demo").unwrap();
        plugin.manifest.timeout_ms = 100;
        let err = plugin.run(r#"{"mode":"on"}"#).await.unwrap_err();
        assert!(err.to_string().contains("тайм-аут"));
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert!(!root.path().join("demo/leaked").exists());
    }
}

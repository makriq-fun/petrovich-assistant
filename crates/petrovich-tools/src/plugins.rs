//! Внешние плагины: один каталог — один доверенный плагин с одним или
//! несколькими инструментами для LLM. Оболочка не используется; манифест
//! задаёт JSON-схему, проверки аргументов, секреты и подсказки для модели.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use petrovich_core::chat::ToolDefinition;
use petrovich_core::config::{PluginsConfig, Secrets};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::registry::ToolContext;

const MAX_MANIFEST: u64 = 64 * 1024;
const MAX_INPUT: usize = 64 * 1024;
const MAX_OUTPUT: u64 = 32_000;
const MAX_STDERR: u64 = 4_096;
const MAX_SCHEMA_DEPTH: usize = 6;
const MAX_TOOLS_PER_PLUGIN: usize = 32;
const MAX_PROMPT_CHARS: usize = 4_000;
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const MAX_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/system/bin";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    protocol: u32,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    executable: Option<PathBuf>,
    #[serde(default)]
    command: Vec<String>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
    #[serde(default)]
    parameters: BTreeMap<String, Parameter>,
    /// Несколько инструментов в одном плагине. Если задано, `description` и
    /// `parameters` на верхнем уровне необязательны.
    #[serde(default)]
    tools: Vec<ToolManifest>,
    /// Дополнительная подсказка для системного промпта (устройства, режимы,
    /// правила использования плагина).
    #[serde(default)]
    prompt: Option<String>,
    /// Имена переменных из `secrets.env`, которые разрешено передать плагину.
    #[serde(default)]
    secrets: Vec<String>,
    /// Помечать ли вывод плагина как недоверенные внешние данные (по умолчанию
    /// `false` — локальные плагины доверенные).
    #[serde(default)]
    untrusted: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolManifest {
    name: String,
    description: String,
    #[serde(default)]
    executable: Option<PathBuf>,
    #[serde(default)]
    command: Vec<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    parameters: BTreeMap<String, Parameter>,
    #[serde(default)]
    untrusted: Option<bool>,
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    String,
    Integer,
    Number,
    Boolean,
    Array,
    Object,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Parameter {
    #[serde(rename = "type")]
    kind: Kind,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    description: Option<String>,
    #[serde(rename = "enum", default)]
    choices: Option<Vec<String>>,
    #[serde(default)]
    min_length: Option<usize>,
    #[serde(default)]
    max_length: Option<usize>,
    #[serde(default)]
    minimum: Option<f64>,
    #[serde(default)]
    maximum: Option<f64>,
    #[serde(default)]
    items: Option<Box<Parameter>>,
    #[serde(default)]
    min_items: Option<usize>,
    #[serde(default)]
    max_items: Option<usize>,
    #[serde(default)]
    properties: BTreeMap<String, Parameter>,
    #[serde(default)]
    additional_properties: Option<bool>,
}

fn valid_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn valid_env_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

impl Parameter {
    fn check(&self, key: &str, depth: usize) -> Result<()> {
        ensure!(
            depth <= MAX_SCHEMA_DEPTH,
            "{key}: слишком глубокая вложенность схемы"
        );
        if let Some(items) = &self.choices {
            ensure!(
                matches!(self.kind, Kind::String)
                    && !items.is_empty()
                    && items.iter().collect::<BTreeSet<_>>().len() == items.len(),
                "{key}: enum требует непустого списка уникальных строк и типа string"
            );
        }
        if self.min_length.is_some() || self.max_length.is_some() {
            ensure!(
                matches!(self.kind, Kind::String)
                    && self.min_length.unwrap_or(0) <= self.max_length.unwrap_or(usize::MAX),
                "{key}: min_length/max_length допустимы только для string"
            );
        }
        if self.minimum.is_some() || self.maximum.is_some() {
            let min = self.minimum.unwrap_or(f64::NEG_INFINITY);
            let max = self.maximum.unwrap_or(f64::INFINITY);
            ensure!(
                matches!(self.kind, Kind::Integer | Kind::Number)
                    && !min.is_nan()
                    && !max.is_nan()
                    && min <= max,
                "{key}: неверный диапазон числа"
            );
            if matches!(self.kind, Kind::Integer) {
                if let Some(m) = self.minimum {
                    ensure!(
                        m.fract() == 0.0,
                        "{key}: minimum для integer должен быть целым"
                    );
                }
                if let Some(m) = self.maximum {
                    ensure!(
                        m.fract() == 0.0,
                        "{key}: maximum для integer должен быть целым"
                    );
                }
            }
        }
        if let Some(item) = &self.items {
            ensure!(
                matches!(self.kind, Kind::Array),
                "{key}: items допустим только для array"
            );
            item.check(&format!("{key}[]"), depth + 1)?;
        }
        if self.min_items.is_some() || self.max_items.is_some() {
            ensure!(
                matches!(self.kind, Kind::Array)
                    && self.min_items.unwrap_or(0) <= self.max_items.unwrap_or(usize::MAX),
                "{key}: min_items/max_items допустимы только для array"
            );
        }
        if !self.properties.is_empty() || self.additional_properties.is_some() {
            ensure!(
                matches!(self.kind, Kind::Object),
                "{key}: properties/additional_properties допустимы только для object"
            );
            for (sub, p) in &self.properties {
                ensure!(valid_name(sub), "{key}.{sub}: недопустимое имя поля");
                p.check(&format!("{key}.{sub}"), depth + 1)?;
            }
        }
        Ok(())
    }

    fn to_schema(&self) -> Value {
        let mut obj = Map::new();
        let kind = match self.kind {
            Kind::String => "string",
            Kind::Integer => "integer",
            Kind::Number => "number",
            Kind::Boolean => "boolean",
            Kind::Array => "array",
            Kind::Object => "object",
        };
        obj.insert("type".into(), json!(kind));
        if let Some(desc) = &self.description {
            obj.insert("description".into(), json!(desc));
        }
        if let Some(choices) = &self.choices {
            obj.insert("enum".into(), json!(choices));
        }
        if let Some(n) = self.min_length {
            obj.insert("minLength".into(), json!(n));
        }
        if let Some(n) = self.max_length {
            obj.insert("maxLength".into(), json!(n));
        }
        if let Some(n) = self.minimum {
            if matches!(self.kind, Kind::Integer) {
                obj.insert("minimum".into(), json!(n as i64));
            } else {
                obj.insert("minimum".into(), json!(n));
            }
        }
        if let Some(n) = self.maximum {
            if matches!(self.kind, Kind::Integer) {
                obj.insert("maximum".into(), json!(n as i64));
            } else {
                obj.insert("maximum".into(), json!(n));
            }
        }
        if matches!(self.kind, Kind::Array) {
            if let Some(item) = &self.items {
                obj.insert("items".into(), item.to_schema());
            }
            if let Some(n) = self.min_items {
                obj.insert("minItems".into(), json!(n));
            }
            if let Some(n) = self.max_items {
                obj.insert("maxItems".into(), json!(n));
            }
        }
        if matches!(self.kind, Kind::Object) {
            if !self.properties.is_empty() {
                let mut props = Map::new();
                let mut req = Vec::new();
                for (k, p) in &self.properties {
                    props.insert(k.clone(), p.to_schema());
                    if p.required {
                        req.push(k.clone());
                    }
                }
                obj.insert("properties".into(), Value::Object(props));
                if !req.is_empty() {
                    obj.insert("required".into(), json!(req));
                }
            }
            let add = self
                .additional_properties
                .unwrap_or(self.properties.is_empty());
            obj.insert("additionalProperties".into(), json!(add));
        }
        Value::Object(obj)
    }

    fn accepts(&self, value: &Value) -> bool {
        match self.kind {
            Kind::Boolean => value.is_boolean(),
            Kind::String => value.as_str().is_some_and(|s| {
                let len = s.chars().count();
                self.min_length.is_none_or(|m| len >= m)
                    && self.max_length.is_none_or(|m| len <= m)
                    && self
                        .choices
                        .as_ref()
                        .is_none_or(|items| items.iter().any(|item| item == s))
            }),
            Kind::Integer => value.as_i64().is_some_and(|n| {
                let f = n as f64;
                self.minimum.is_none_or(|min| f >= min) && self.maximum.is_none_or(|max| f <= max)
            }),
            Kind::Number => value.as_f64().is_some_and(|n| {
                n.is_finite()
                    && self.minimum.is_none_or(|min| n >= min)
                    && self.maximum.is_none_or(|max| n <= max)
            }),
            Kind::Array => value.as_array().is_some_and(|arr| {
                self.min_items.is_none_or(|m| arr.len() >= m)
                    && self.max_items.is_none_or(|m| arr.len() <= m)
                    && self
                        .items
                        .as_ref()
                        .is_none_or(|schema| arr.iter().all(|el| schema.accepts(el)))
            }),
            Kind::Object => value.as_object().is_some_and(|map| {
                let allow_extra = self
                    .additional_properties
                    .unwrap_or(self.properties.is_empty());
                if !allow_extra && map.keys().any(|k| !self.properties.contains_key(k)) {
                    return false;
                }
                for (key, p) in &self.properties {
                    match map.get(key) {
                        None if p.required => return false,
                        Some(v) if !p.accepts(v) => return false,
                        _ => {}
                    }
                }
                true
            }),
        }
    }
}

#[derive(Deserialize)]
struct Reply {
    success: bool,
    message: String,
}

#[derive(Clone, Debug)]
enum Invocation {
    /// Исполняемый файл внутри каталога плагина.
    LocalFile(PathBuf),
    /// Команда (интерпретатор из PATH или локальный файл + аргументы).
    Command(Vec<String>),
}

#[derive(Clone, Debug)]
pub struct PluginTool {
    plugin_name: String,
    tool_name: String,
    description: String,
    invocation: Invocation,
    timeout_ms: u64,
    parameters: BTreeMap<String, Parameter>,
    untrusted: bool,
    secrets: Vec<String>,
    dir: PathBuf,
}

#[derive(Debug)]
pub struct Plugin {
    pub name: String,
    pub prompt: Option<String>,
    pub tools: Vec<PluginTool>,
}

/// Окружение, которое демон передаёт плагинам при выполнении.
#[derive(Clone, Debug, Default)]
pub struct PluginRuntime {
    pub state_dir: Option<PathBuf>,
    pub secrets: Secrets,
    pub proxy: String,
    pub configs: BTreeMap<String, String>,
}

impl PluginRuntime {
    pub fn from_config(
        state_dir: PathBuf,
        secrets: Secrets,
        proxy: String,
        cfg: &PluginsConfig,
    ) -> Self {
        let configs = cfg
            .config
            .iter()
            .filter_map(|(name, value)| {
                serde_json::to_string(value)
                    .ok()
                    .map(|json| (name.clone(), json))
            })
            .collect();
        Self {
            state_dir: Some(state_dir),
            secrets,
            proxy,
            configs,
        }
    }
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

fn resolve_local_rel(path: &Path) -> Result<PathBuf> {
    let mut parts = Vec::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg),
            _ => bail!(
                "путь {} выходит за пределы каталога плагина",
                path.display()
            ),
        }
    }
    ensure!(!parts.is_empty(), "пустой путь к файлу в каталоге плагина");
    let mut out = PathBuf::new();
    for seg in parts {
        out.push(seg);
    }
    Ok(out)
}

fn validate_invocation(
    dir: &Path,
    executable: Option<&PathBuf>,
    command: &[String],
) -> Result<Invocation> {
    if !command.is_empty() {
        ensure!(
            executable.is_none(),
            "укажите либо executable, либо command, не оба сразу"
        );
        let prog = command[0].trim();
        ensure!(!prog.is_empty(), "command[0] пуст");
        if prog.contains('/') {
            let rel = resolve_local_rel(Path::new(prog))?;
            let full = dir.join(&rel);
            let meta = metadata(&full)?;
            ensure!(
                meta.is_file() && meta.permissions().mode() & 0o111 != 0,
                "{}: нужен обычный исполняемый файл",
                full.display()
            );
        } else {
            ensure!(
                prog.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')),
                "недопустимое имя программы в command[0]: {prog}"
            );
            // Если второй аргумент указывает на локальный скрипт в каталоге плагина,
            // проверяем его владельца и права, чтобы скрипт не подменили.
            if let Some(arg1) = command.get(1) {
                if !arg1.starts_with('-') && !arg1.starts_with('/') {
                    let candidate = dir.join(arg1);
                    if candidate.exists() {
                        let rel = resolve_local_rel(Path::new(arg1))?;
                        let meta = metadata(&dir.join(rel))?;
                        ensure!(
                            meta.is_file(),
                            "{}: ожидался обычный файл",
                            candidate.display()
                        );
                    }
                }
            }
        }
        return Ok(Invocation::Command(command.to_vec()));
    }
    let exec = executable.context("укажите executable или command")?;
    let rel = resolve_local_rel(exec)?;
    let full = dir.join(&rel);
    let meta = metadata(&full)?;
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        "{}: нужен обычный исполняемый файл",
        full.display()
    );
    Ok(Invocation::LocalFile(rel))
}

fn check_tool_name(name: &str) -> Result<()> {
    ensure!(valid_name(name), "недопустимое имя инструмента {name}");
    ensure!(
        !ToolContext::BUILTINS.contains(&name) && !matches!(name, "not_for_me" | "subagent"),
        "имя {name} занято встроенным инструментом"
    );
    Ok(())
}

impl Plugin {
    /// Чтение и проверка манифеста без запуска плагина.
    pub fn inspect(root: &Path, name: &str) -> Result<Self> {
        ensure!(valid_name(name), "недопустимое имя плагина");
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
        ensure!(
            (1..=MAX_TIMEOUT_MS).contains(&m.timeout_ms),
            "timeout_ms вне 1..{MAX_TIMEOUT_MS}"
        );
        for env in &m.secrets {
            ensure!(valid_env_name(env), "недопустимое имя секрета {env}");
        }
        let prompt = m
            .prompt
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty());
        if let Some(p) = &prompt {
            ensure!(
                p.chars().count() <= MAX_PROMPT_CHARS,
                "prompt длиннее {MAX_PROMPT_CHARS} символов"
            );
        }

        let mut tools = Vec::new();
        if m.tools.is_empty() {
            check_tool_name(&m.name)?;
            ensure!(!m.description.trim().is_empty(), "отсутствует описание");
            for (key, p) in &m.parameters {
                ensure!(valid_name(key), "недопустимое имя параметра {key}");
                p.check(key, 0)?;
            }
            let invocation = validate_invocation(&dir, m.executable.as_ref(), &m.command)?;
            tools.push(PluginTool {
                plugin_name: m.name.clone(),
                tool_name: m.name.clone(),
                description: m.description,
                invocation,
                timeout_ms: m.timeout_ms,
                parameters: m.parameters,
                untrusted: m.untrusted,
                secrets: m.secrets,
                dir,
            });
        } else {
            ensure!(
                m.tools.len() <= MAX_TOOLS_PER_PLUGIN,
                "не более {MAX_TOOLS_PER_PLUGIN} инструментов в одном плагине"
            );
            let mut seen = BTreeSet::new();
            for t in m.tools {
                check_tool_name(&t.name)?;
                ensure!(
                    seen.insert(t.name.clone()),
                    "дублируется имя инструмента {}",
                    t.name
                );
                ensure!(
                    !t.description.trim().is_empty(),
                    "{}: отсутствует описание",
                    t.name
                );
                for (key, p) in &t.parameters {
                    ensure!(
                        valid_name(key),
                        "{}: недопустимое имя параметра {key}",
                        t.name
                    );
                    p.check(key, 0)?;
                }
                let timeout_ms = t.timeout_ms.unwrap_or(m.timeout_ms);
                ensure!(
                    (1..=MAX_TIMEOUT_MS).contains(&timeout_ms),
                    "{}: timeout_ms вне 1..{MAX_TIMEOUT_MS}",
                    t.name
                );
                let invocation = if t.executable.is_some() || !t.command.is_empty() {
                    validate_invocation(&dir, t.executable.as_ref(), &t.command)?
                } else {
                    validate_invocation(&dir, m.executable.as_ref(), &m.command)?
                };
                tools.push(PluginTool {
                    plugin_name: m.name.clone(),
                    tool_name: t.name,
                    description: t.description,
                    invocation,
                    timeout_ms,
                    parameters: t.parameters,
                    untrusted: t.untrusted.unwrap_or(m.untrusted),
                    secrets: m.secrets.clone(),
                    dir: dir.clone(),
                });
            }
        }
        Ok(Self {
            name: m.name,
            prompt,
            tools,
        })
    }

    /// Первое определение инструмента (для совместимости с простыми тестами).
    pub fn definition(&self) -> ToolDefinition {
        self.tools[0].definition()
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools.iter().map(PluginTool::definition).collect()
    }
}

impl PluginTool {
    pub fn name(&self) -> &str {
        &self.tool_name
    }

    pub fn plugin_name(&self) -> &str {
        &self.plugin_name
    }

    pub fn is_untrusted(&self) -> bool {
        self.untrusted
    }

    pub fn definition(&self) -> ToolDefinition {
        let mut props = Map::new();
        let mut required = Vec::new();
        for (key, p) in &self.parameters {
            props.insert(key.clone(), p.to_schema());
            if p.required {
                required.push(key.clone());
            }
        }
        ToolDefinition::new(
            &self.tool_name,
            &self.description,
            json!({
                "type": "object",
                "properties": props,
                "required": required,
                "additionalProperties": false
            }),
        )
    }

    pub fn validate(&self, args: &str) -> Result<Vec<u8>> {
        ensure!(args.len() <= MAX_INPUT, "аргументы больше {MAX_INPUT} байт");
        let args_str = if args.trim().is_empty() { "{}" } else { args };
        let args: BTreeMap<String, Value> =
            serde_json::from_str(args_str).context("аргументы должны быть JSON-объектом")?;
        for key in args.keys() {
            ensure!(
                self.parameters.contains_key(key),
                "неизвестный параметр {key}"
            );
        }
        for (key, p) in &self.parameters {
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

    pub async fn run(&self, args: &str, runtime: &PluginRuntime) -> Result<String> {
        let input = self.validate(args)?;
        let ms = self.timeout_ms;
        tokio::time::timeout(Duration::from_millis(ms), self.exchange(input, runtime))
            .await
            .with_context(|| format!("тайм-аут плагина {} ({ms} мс)", self.tool_name))?
    }

    async fn exchange(&self, input: Vec<u8>, runtime: &PluginRuntime) -> Result<String> {
        // Каталог мог измениться между загрузкой схемы и вызовом.
        ensure!(
            metadata(self.dir.parent().context("нет корня плагинов")?)?.is_dir()
                && metadata(&self.dir)?.is_dir(),
            "каталог плагина недоступен"
        );
        let mut cmd = match &self.invocation {
            Invocation::LocalFile(rel) => {
                let full = self.dir.join(rel);
                let meta = metadata(&full)?;
                ensure!(
                    meta.is_file() && meta.permissions().mode() & 0o111 != 0,
                    "{}: нужен обычный исполняемый файл",
                    full.display()
                );
                Command::new(full)
            }
            Invocation::Command(argv) => {
                let prog = &argv[0];
                let mut c = if prog.contains('/') {
                    let rel = resolve_local_rel(Path::new(prog))?;
                    let full = self.dir.join(rel);
                    let meta = metadata(&full)?;
                    ensure!(
                        meta.is_file() && meta.permissions().mode() & 0o111 != 0,
                        "{}: нужен обычный исполняемый файл",
                        full.display()
                    );
                    Command::new(full)
                } else {
                    Command::new(prog)
                };
                c.args(&argv[1..]);
                c
            }
        };

        cmd.current_dir(&self.dir)
            .env_clear()
            .env("PATH", DEFAULT_PATH)
            .env("PETROVICH_PLUGIN_NAME", &self.plugin_name)
            .env("PETROVICH_TOOL_NAME", &self.tool_name)
            .env("PETROVICH_PLUGIN_DIR", &self.dir);

        if let Some(base_state) = &runtime.state_dir {
            let state = base_state.join(&self.plugin_name);
            if let Err(e) = fs::create_dir_all(&state) {
                tracing::warn!(
                    "плагин {}: создать {}: {e}",
                    self.plugin_name,
                    state.display()
                );
            } else {
                let _ = fs::set_permissions(&state, fs::Permissions::from_mode(0o700));
                cmd.env("PETROVICH_STATE_DIR", &state);
            }
        }
        let cfg_json = runtime
            .configs
            .get(&self.plugin_name)
            .map(String::as_str)
            .unwrap_or("{}");
        cmd.env("PETROVICH_CONFIG", cfg_json);
        if !runtime.proxy.trim().is_empty() {
            cmd.env("PETROVICH_PROXY", runtime.proxy.trim());
        }
        for env in &self.secrets {
            if let Some(val) = runtime.secrets.get(env) {
                cmd.env(env, val);
            }
        }

        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("запуск плагина {}", self.tool_name))?;
        let mut group = ProcessGroup(child.id());
        let mut stdin = child.stdin.take().context("stdin плагина")?;
        let mut stdout = child
            .stdout
            .take()
            .context("stdout плагина")?
            .take(MAX_OUTPUT + 1);
        let mut stderr = child
            .stderr
            .take()
            .context("stderr плагина")?
            .take(MAX_STDERR);
        let mut out_buf = Vec::new();
        let mut err_buf = Vec::new();
        // Читать stdout/stderr и писать stdin параллельно, чтобы не зависнуть.
        tokio::try_join!(
            async move {
                // Плагин может закрыть stdin, не дочитав (например, без параметров).
                let _ = stdin.write_all(&input).await;
                let _ = stdin.shutdown().await;
                Ok::<(), std::io::Error>(())
            },
            stdout.read_to_end(&mut out_buf),
            stderr.read_to_end(&mut err_buf),
        )?;
        let err_text = String::from_utf8_lossy(&err_buf).trim().to_owned();
        if !err_text.is_empty() {
            tracing::warn!("плагин {}: stderr: {err_text}", self.tool_name);
        }
        ensure!(
            out_buf.len() as u64 <= MAX_OUTPUT,
            "ответ больше {MAX_OUTPUT} байт"
        );
        let status = child.wait().await?;
        group.0 = None;
        if !status.success() {
            if err_text.is_empty() {
                bail!("плагин {} завершился с ошибкой ({status})", self.tool_name);
            } else {
                let snippet: String = err_text.chars().take(300).collect();
                bail!(
                    "плагин {} завершился с ошибкой ({status}): {snippet}",
                    self.tool_name
                );
            }
        }
        let reply: Reply = serde_json::from_slice(&out_buf).with_context(|| {
            if err_text.is_empty() {
                format!("неверный ответ плагина {}", self.tool_name)
            } else {
                let snippet: String = err_text.chars().take(200).collect();
                format!(
                    "неверный ответ плагина {} (stderr: {snippet})",
                    self.tool_name
                )
            }
        })?;
        ensure!(!reply.message.trim().is_empty(), "пустой ответ плагина");
        ensure!(reply.success, "ошибка плагина: {}", reply.message);
        Ok(reply.message)
    }
}

// При отмене хода, тайм-ауте или переполнении stdout завершаем всю группу процессов.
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
pub struct Plugins {
    tools: BTreeMap<String, PluginTool>,
    prompts: Vec<(String, String)>,
    runtime: PluginRuntime,
}

impl Plugins {
    /// Загружает плагины с пустым рантаймом (для CLI-диагностики и простых тестов).
    pub fn load(config: &PluginsConfig) -> (Self, Vec<String>) {
        Self::load_with_runtime(config, PluginRuntime::default())
    }

    /// Ошибка одного плагина не должна лишать пользователя остальных.
    pub fn load_with_runtime(
        config: &PluginsConfig,
        runtime: PluginRuntime,
    ) -> (Self, Vec<String>) {
        let mut plugins = Self {
            tools: BTreeMap::new(),
            prompts: Vec::new(),
            runtime,
        };
        let mut errors = Vec::new();
        for name in &config.enabled {
            match Plugin::inspect(&config.dir, name) {
                Ok(plugin) => {
                    let collision = plugin
                        .tools
                        .iter()
                        .find(|t| plugins.tools.contains_key(&t.tool_name));
                    if let Some(dup) = collision {
                        errors.push(format!(
                            "{name}: имя инструмента {} уже занято другим плагином",
                            dup.tool_name
                        ));
                        continue;
                    }
                    if let Some(prompt) = plugin.prompt {
                        plugins.prompts.push((plugin.name, prompt));
                    }
                    for tool in plugin.tools {
                        plugins.tools.insert(tool.tool_name.clone(), tool);
                    }
                }
                Err(e) => errors.push(format!("{name}: {e:#}")),
            }
        }
        (plugins, errors)
    }

    pub fn contains(&self, tool_name: &str) -> bool {
        self.tools.contains_key(tool_name)
    }

    pub fn is_untrusted(&self, tool_name: &str) -> bool {
        self.tools
            .get(tool_name)
            .is_some_and(PluginTool::is_untrusted)
    }

    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }

    pub(crate) fn definitions(&self) -> impl Iterator<Item = ToolDefinition> + '_ {
        self.tools.values().map(PluginTool::definition)
    }

    /// Фрагмент подсказок установленных плагинов для системного промпта.
    pub fn prompt_fragment(&self) -> Option<String> {
        if self.prompts.is_empty() {
            return None;
        }
        let mut out = String::from("Установленные плагины (инструкции):\n");
        for (name, prompt) in &self.prompts {
            out.push_str(&format!("- [{name}] {prompt}\n"));
        }
        Some(out.trim_end().to_owned())
    }

    pub async fn run(&self, tool_name: &str, args: &str) -> Result<String> {
        let tool = self
            .tools
            .get(tool_name)
            .context("плагин не разрешён или не загружен")?;
        tool.run(args, &self.runtime).await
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
        for name in ["time", "not_for_me", "wait", "schedule", "../demo", "/tmp"] {
            assert!(Plugin::inspect(root.path(), name).is_err(), "{name}");
        }
        for (from, to) in [
            ("protocol = 1", "protocol = 2"),
            ("demo", "other"),
            ("./run", "../run"),
            ("./run", "/bin/sh"),
            ("2000", "0"),
            ("2000", "300001"),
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
        let tool = &plugin.tools[0];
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
            assert!(tool.validate(bad).is_err(), "{bad}");
        }
        assert!(tool.validate(&" ".repeat(MAX_INPUT + 1)).is_err());
        assert_eq!(
            tool.run(
                r#"{"mode": "on","silent":true,"level":100}"#,
                &PluginRuntime::default()
            )
            .await
            .unwrap(),
            "ОК"
        );
    }

    #[tokio::test]
    async fn supports_multi_tool_rich_schemas_config_state_and_secrets() {
        let root = tempdir().unwrap();
        let dir = root.path().join("lights");
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("plugin.toml"),
            r#"
protocol = 1
name = "lights"
command = ["sh", "lights.sh"]
timeout_ms = 5000
prompt = "У пользователя есть лампа и лента."
secrets = ["LIGHTS_TOKEN"]

[[tools]]
name = "lamp"
description = "Управление лампой"
[tools.parameters.brightness]
type = "number"
minimum = 0.0
maximum = 1.0
required = true

[[tools]]
name = "strip"
description = "Управление лентой"
[tools.parameters.colors]
type = "array"
min_items = 1
max_items = 5
[tools.parameters.colors.items]
type = "string"
[tools.parameters.effect]
type = "object"
[tools.parameters.effect.properties.name]
type = "string"
required = true
[tools.parameters.effect.properties.speed]
type = "integer"
minimum = 1
maximum = 10
"#,
        )
        .unwrap();
        fs::write(
            dir.join("lights.sh"),
            r#"
IFS= read -r req
cfg_esc=$(printf '%s' "$PETROVICH_CONFIG" | tr '"' "'")
req_esc=$(printf '%s' "$req" | tr '"' "'")
st=$(test -d "$PETROVICH_STATE_DIR" && echo ok || echo bad)
echo "{\"success\":true,\"message\":\"tool=$PETROVICH_TOOL_NAME tok=$LIGHTS_TOKEN cfg=$cfg_esc state=$st req=$req_esc\",\"extra\":1}"
"#,
        )
        .unwrap();
        fs::set_permissions(dir.join("lights.sh"), fs::Permissions::from_mode(0o644)).unwrap();

        let state_root = tempdir().unwrap();
        let secrets_path = state_root.path().join("secrets.env");
        fs::write(&secrets_path, "LIGHTS_TOKEN=secret123\nOTHER=nope\n").unwrap();
        fs::set_permissions(&secrets_path, fs::Permissions::from_mode(0o600)).unwrap();
        let secrets = Secrets::load(&secrets_path).unwrap();

        let mut cfg = PluginsConfig {
            dir: root.path().to_path_buf(),
            enabled: vec!["lights".into()],
            config: BTreeMap::new(),
        };
        cfg.config.insert(
            "lights".into(),
            toml::Value::Table(toml::toml! { ip = "192.168.1.50" }),
        );
        let runtime = PluginRuntime::from_config(
            state_root.path().join("state"),
            secrets,
            String::new(),
            &cfg,
        );
        let (plugins, errors) = Plugins::load_with_runtime(&cfg, runtime);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(plugins.tool_count(), 2);
        assert!(plugins.contains("lamp"));
        assert!(plugins.contains("strip"));
        assert!(!plugins.is_untrusted("lamp"));
        assert!(plugins
            .prompt_fragment()
            .unwrap()
            .contains("У пользователя есть лампа и лента."));

        let out = plugins.run("lamp", r#"{"brightness":0.75}"#).await.unwrap();
        assert!(out.contains("tool=lamp"), "{out}");
        assert!(out.contains("tok=secret123"), "{out}");
        assert!(out.contains("192.168.1.50"), "{out}");
        assert!(out.contains("state=ok"), "{out}");

        let out = plugins
            .run(
                "strip",
                r##"{"colors":["#FF0000","#00FF00"],"effect":{"name":"rainbow","speed":5}}"##,
            )
            .await
            .unwrap();
        assert!(out.contains("tool=strip"), "{out}");
        assert!(out.contains("rainbow"), "{out}");

        // Ошибки валидации вложенных объектов и массивов.
        assert!(plugins.run("strip", r#"{"colors":[]}"#).await.is_err());
        assert!(plugins
            .run("strip", r#"{"effect":{"speed":5}}"#)
            .await
            .is_err());
        assert!(plugins
            .run("strip", r#"{"effect":{"name":"fire","speed":99}}"#)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn rejects_failed_malformed_and_oversize_responses_and_captures_stderr() {
        for (script, reason) in [
            ("echo 'boom detail' >&2; exit 7", "boom detail"),
            ("echo oops", "неверный ответ"),
            (r#"echo '{"success":false,"message":"сбой"}'"#, "сбой"),
            (r#"printf '%033000d' 1"#, "больше"),
        ] {
            let root = fixture(&format!("read -r request\n{script}"));
            let plugin = Plugin::inspect(root.path(), "demo").unwrap();
            let e = plugin.tools[0]
                .run(r#"{"mode":"on"}"#, &PluginRuntime::default())
                .await
                .unwrap_err();
            assert!(e.to_string().contains(reason), "{e:#}");
        }
    }

    #[tokio::test]
    async fn timeout_stops_the_process_group() {
        let root = fixture("(sleep 0.4; touch leaked) & wait");
        let mut plugin = Plugin::inspect(root.path(), "demo").unwrap();
        plugin.tools[0].timeout_ms = 100;
        let err = plugin.tools[0]
            .run(r#"{"mode":"on"}"#, &PluginRuntime::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("тайм-аут"));
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert!(!root.path().join("demo/leaked").exists());
    }
}

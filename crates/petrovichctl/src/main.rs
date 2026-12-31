//! Диагностика установки без запуска демона.

use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use petrovich_core::config::{Config, DEFAULT_CONFIG};
use petrovich_core::memory::Memory;
use petrovich_core::profile;
use petrovich_core::text::SentenceChunker;
use petrovich_tools::bluetooth::{Bluetooth, BluetoothAction};
use petrovich_tools::smart_home::SmartHome;

#[derive(Parser, Debug)]
#[command(version = petrovich_core::BUILD_VERSION, about = "Диагностика petrovichd")]
struct Cli {
    #[arg(short, long, env = "PETROVICH_CONFIG", default_value = DEFAULT_CONFIG)]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Состояние процесса и краткая сводка
    Status,
    /// Полная проверка окружения; код 1 при проблемах
    Doctor,
    /// Последние строки журнала
    Logs {
        #[arg(default_value_t = 50)]
        lines: usize,
    },
    /// Прогнать модель активации по WAV (16 кГц моно)
    WakeTest { wav: PathBuf },
    /// Прогнать штатный command spotter по WAV
    CommandsTest { wav: PathBuf },
    /// Записать несколько секунд с микрофонов и показать уровни каналов
    AudioTest {
        #[arg(default_value_t = 5)]
        seconds: u32,
    },
    /// Записать аудио после штатной обработки (VQE/DSP, 16 кГц моно) в WAV
    AudioRecord {
        #[arg(default_value_t = 10)]
        seconds: u32,
        #[arg(default_value = "/tmp/petrovich-vqe.wav")]
        out: PathBuf,
        /// Применить штатный RNNoise-шумодав и ФВЧ 100 Гц (как в STT)
        #[arg(long)]
        denoise: bool,
    },
    /// Синтезировать текст текущим TTS в файл
    TtsTest {
        text: String,
        #[arg(default_value = "/tmp/petrovich-tts.pcm")]
        out: PathBuf,
    },
    /// Распознать WAV текущим STT
    SttTest { wav: PathBuf },
    /// Проверить LLM одним запросом
    LlmTest { text: String },
    /// Проверить инструмент погоды
    WeatherTest,
    /// Проверить Bluetooth: on, off или status
    BluetoothTest {
        #[arg(default_value = "status")]
        action: String,
    },
    /// Проверить веб-поиск
    SearchTest { query: String },
    /// Проверить прямой HTTP(S)-доступ без прокси
    FetchTest {
        url: String,
        #[arg(long)]
        proxy: Option<String>,
    },
    /// Прочитать датчик освещённости (5 отсчётов)
    LightTest,
    /// Живое состояние работающего демона, VAD, таймеры и тайминги (через IPC-сокет)
    Live,
    /// Озвучить текст на колонке через работающий демон
    Say { text: String },
    /// Задать текстовый вопрос работающему демону (через активного или указанного агента)
    Ask {
        text: String,
        /// Также озвучить ответ через динамик колонки
        #[arg(long)]
        speak: bool,
        /// Конкретный агент (по ID или имени); по умолчанию активный
        #[arg(long)]
        agent: Option<String>,
    },
    /// Выполнить инструмент Станции через единый реестр с проверкой прав
    Exec {
        tool: String,
        #[arg(default_value = "{}")]
        args: String,
        /// Подтвердить выполнение инструмента, требующего подтверждения
        #[arg(long)]
        confirm: bool,
    },
    /// Управление подключаемыми агентами (Петрович, Муся, Dot, GPT-Live, Gemini Live, Hermes, OpenClaw)
    Agents {
        #[command(subcommand)]
        cmd: AgentsCmd,
    },
    /// Встроенный MCP-сервер и внешние MCP-клиенты
    Mcp {
        #[command(subcommand)]
        cmd: McpCmd,
    },
    /// Горячая перезагрузка config.toml и secrets.env без остановки демона
    Reload,
    /// Управление долговременной памятью (факты и закрепления)
    Memory {
        #[command(subcommand)]
        cmd: MemoryCmd,
    },
    /// Внешние инструменты
    Plugins {
        #[command(subcommand)]
        cmd: PluginsCmd,
    },
    /// Умный дом Tuya: вход по QR, ключи, локальный поиск и проверка
    SmartHome {
        #[command(subcommand)]
        cmd: SmartHomeCmd,
    },
}

#[derive(Subcommand, Debug)]
enum AgentsCmd {
    /// Список настроенных агентов, их возможностей и статуса
    List,
    /// Переключить активного агента Станции по ID или имени
    Use { agent: String },
    /// Подробный статус конкретного агента
    Status { agent: String },
    /// Запустить фоновую задачу у указанного агента
    Task { agent: String, prompt: String },
    /// Список фоновых задач агентов
    Tasks,
    /// История диалога агента (по умолчанию активного)
    History { agent: Option<String> },
    /// Очистить историю диалога агента
    Clear { agent: Option<String> },
    /// Справка и статус сопряжения/авторизации агента (Muse, Dot, GPT-Live)
    Pair { agent: String },
    /// Отправить инициативное голосовое уведомление от имени агента
    Notify {
        text: String,
        #[arg(long)]
        agent: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum McpCmd {
    /// Состояние встроенного MCP-сервера и внешних MCP-клиентов
    Status,
    /// Список доступных инструментов и действующая политика разрешений
    Tools {
        /// Проверить права для субъекта (ipc, web_ui, builtin, agent:<id>, mcp:<id>)
        #[arg(long)]
        caller: Option<String>,
    },
    /// Переподключить внешние MCP-серверы по config.toml
    Reload,
}

#[derive(Subcommand, Debug)]
enum PluginsCmd {
    /// Установленные плагины и их состояние по конфигурации на диске
    List,
    /// Описание инструмента и схема аргументов
    Info { name: String },
    /// Выполнить разрешённый плагин локально без LLM
    Test {
        name: String,
        #[arg(default_value = "{}")]
        args: String,
    },
    /// Перечитать конфигурацию плагинов в работающем демоне
    Reload,
}

#[derive(Subcommand, Debug)]
enum MemoryCmd {
    /// Показать все сохранённые факты (закреплённые и обычные)
    List,
    /// Добавить факт в память
    Add {
        text: String,
        /// Закрепить факт, чтобы он не вытеснялся
        #[arg(long)]
        pin: bool,
    },
    /// Закрепить существующие факты по подстроке
    Pin { needle: String },
    /// Снять закрепление с фактов по подстроке
    Unpin { needle: String },
    /// Удалить факты по подстроке (или --all для полной очистки)
    Forget {
        needle: Option<String>,
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand, Debug)]
enum SmartHomeCmd {
    /// Войти по QR-коду и получить устройства и локальные ключи
    Login {
        /// User Code из приложения Tuya Smart/Smart Life
        #[arg(long)]
        user_code: Option<String>,
        /// smartlife (по умолчанию) или tuyaSmart
        #[arg(long, default_value = "smartlife")]
        scheme: String,
        /// Записать QR-ссылку в файл (0600) для показа с другого устройства
        #[arg(long)]
        qr_file: Option<PathBuf>,
    },
    /// Повторно получить ключи и комнаты по сохранённой сессии
    Refresh,
    /// Показать сохранённые устройства без ключей
    Devices,
    /// Найти устройства в локальной сети
    Discover,
    /// Показать состояние устройств
    Status {
        target: Option<String>,
        #[arg(long)]
        room: Option<String>,
    },
    /// Отправить команду и проверить фактическое состояние
    Set {
        target: String,
        #[arg(long)]
        room: Option<String>,
        #[arg(long)]
        power: Option<bool>,
        #[arg(long)]
        brightness: Option<u8>,
        #[arg(long)]
        color: Option<String>,
        #[arg(long)]
        color_temp: Option<u8>,
        #[arg(long)]
        mode: Option<String>,
        #[arg(long)]
        temperature: Option<f32>,
        #[arg(long)]
        fan_speed: Option<String>,
        #[arg(long)]
        position: Option<u8>,
    },
    /// Назначить псевдоним устройства (например: alias лампа A61)
    Alias { alias: String, target: String },
    /// Назначить устройство по умолчанию (например: default A61)
    Default {
        target: String,
        /// Ограничить категорией (например: light)
        #[arg(long)]
        category: Option<String>,
    },
    /// Показать активные псевдонимы и устройство по умолчанию
    Aliases,
    /// Удалить сессию и локальные ключи
    Logout,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let loaded = Config::load(&cli.config).map_err(|e| anyhow::anyhow!("{e}"))?;
    if matches!(
        &cli.cmd,
        Cmd::LlmTest { .. }
            | Cmd::SttTest { .. }
            | Cmd::TtsTest { .. }
            | Cmd::WeatherTest
            | Cmd::SearchTest { .. }
            | Cmd::FetchTest { .. }
            | Cmd::Plugins {
                cmd: PluginsCmd::Test { .. }
            }
            | Cmd::SmartHome { .. }
    ) {
        enter_network_gid(&loaded.config);
    }
    match cli.cmd {
        Cmd::Status => status(&loaded),
        Cmd::Doctor => doctor(&loaded),
        Cmd::Logs { lines } => logs(&loaded, lines),
        Cmd::WakeTest { wav } => wake_test(&loaded, &wav),
        Cmd::CommandsTest { wav } => commands_test(&loaded, &wav),
        Cmd::AudioTest { seconds } => audio_test(&loaded, seconds),
        Cmd::AudioRecord {
            seconds,
            out,
            denoise,
        } => audio_record(&loaded, seconds, &out, denoise),
        Cmd::TtsTest { text, out } => tts_test(&loaded, &text, &out),
        Cmd::SttTest { wav } => stt_test(&loaded, &wav),
        Cmd::LlmTest { text } => llm_test(&loaded, &text),
        Cmd::WeatherTest => weather_test(&loaded),
        Cmd::BluetoothTest { action } => {
            tokio::runtime::Runtime::new()?.block_on(bluetooth_test(&action))
        }
        Cmd::SearchTest { query } => search_test(&loaded, &query),
        Cmd::FetchTest { url, proxy } => fetch_test(&loaded, &url, proxy.as_deref()),
        Cmd::LightTest => light_test(&loaded),
        Cmd::Live => ipc_live(&loaded),
        Cmd::Say { text } => ipc_say(&loaded, &text),
        Cmd::Ask { text, speak, agent } => ipc_ask(&loaded, &text, speak, agent.as_deref()),
        Cmd::Exec {
            tool,
            args,
            confirm,
        } => ipc_exec(&loaded, &tool, &args, confirm),
        Cmd::Agents { cmd } => agents_cmd(&loaded, cmd),
        Cmd::Mcp { cmd } => mcp_cmd(&loaded, cmd),
        Cmd::Reload => ipc_reload(&loaded),
        Cmd::Plugins { cmd } => plugins_cmd(&loaded, cmd),
        Cmd::Memory { cmd } => memory_cmd(&loaded, cmd),
        Cmd::SmartHome { cmd } => {
            tokio::runtime::Runtime::new()?.block_on(smart_home(&loaded, cmd))
        }
    }
}

async fn bluetooth_test(action: &str) -> Result<()> {
    let action = BluetoothAction::parse(action)
        .ok_or_else(|| anyhow::anyhow!("bluetooth-test: неизвестное действие {action}"))?;
    println!("{}", Bluetooth::default().perform(action).await?);
    Ok(())
}

async fn smart_home(loaded: &petrovich_core::LoadedConfig, cmd: SmartHomeCmd) -> Result<()> {
    let cfg = &loaded.config.tools.smart_home;
    let state_dir = &loaded.config.daemon.state_dir;
    let proxy = loaded.config.proxy_for(&cfg.proxy);
    match cmd {
        SmartHomeCmd::Login {
            user_code,
            scheme,
            qr_file,
        } => {
            if !matches!(scheme.as_str(), "smartlife" | "tuyaSmart") {
                bail!("scheme должен быть smartlife или tuyaSmart");
            }
            let user_code = match user_code {
                Some(code) if !code.trim().is_empty() => code,
                _ => ask_user_code()?,
            };
            println!(
                "Подключение Tuya через QR-код. Ключи будут сохранены в {}",
                state_dir.display()
            );
            let result = SmartHome::login(
                cfg,
                state_dir,
                &user_code,
                &scheme,
                |url| {
                    if let Some(path) = qr_file.as_deref() {
                        if let Err(e) = write_private(path, url) {
                            eprintln!("QR-файл {}: {e}", path.display());
                        }
                    }
                    if let Err(e) = petrovich_tools::smart_home::print_qr(url) {
                        eprintln!("QR: {e}");
                    }
                },
                proxy,
            )
            .await;
            if let Some(path) = qr_file.as_deref() {
                let _ = std::fs::remove_file(path);
            }
            let summary = result?;
            if let Some(warning) = summary.warning {
                eprintln!("{warning}");
            }
            println!(
                "Вход выполнен: устройств {}, разрешено политикой {}.",
                summary.devices, summary.allowed
            );
            println!("Дальше: petrovichctl smart-home discover, затем перезапустите petrovichd.");
        }
        SmartHomeCmd::Refresh => {
            let home = SmartHome::open(cfg.clone(), state_dir, proxy).await?;
            let summary = home.refresh_cloud().await?;
            println!("Обновлено устройств: {}.", summary.devices);
            if !summary.added.is_empty() {
                println!("Новые: {}.", summary.added.join(", "));
            }
        }
        SmartHomeCmd::Devices => {
            let home = SmartHome::open(cfg.clone(), state_dir, proxy).await?;
            println!(
                "{}",
                home.execute(&serde_json::json!({"action":"list"})).await?
            );
        }
        SmartHomeCmd::Discover => {
            let home = SmartHome::open(cfg.clone(), state_dir, proxy).await?;
            let found = home.discover_missing().await;
            println!("Найдено в локальной сети: {found}.");
        }
        SmartHomeCmd::Status { target, room } => {
            let home = SmartHome::open(cfg.clone(), state_dir, proxy).await?;
            let mut args = serde_json::json!({"action":"state"});
            if let Some(target) = target {
                args["target"] = serde_json::json!(target);
            }
            if let Some(room) = room {
                args["room"] = serde_json::json!(room);
            }
            println!("{}", home.execute(&args).await?);
        }
        SmartHomeCmd::Set {
            target,
            room,
            power,
            brightness,
            color,
            color_temp,
            mode,
            temperature,
            fan_speed,
            position,
        } => {
            let mut args = serde_json::json!({"action":"set","target":target});
            if let Some(room) = room {
                args["room"] = serde_json::json!(room);
            }
            for (key, value) in [
                ("power", power.map(serde_json::Value::from)),
                ("brightness", brightness.map(serde_json::Value::from)),
                ("color", color.map(serde_json::Value::from)),
                ("color_temp", color_temp.map(serde_json::Value::from)),
                ("mode", mode.map(serde_json::Value::from)),
                ("temperature", temperature.map(serde_json::Value::from)),
                ("fan_speed", fan_speed.map(serde_json::Value::from)),
                ("position", position.map(serde_json::Value::from)),
            ] {
                if let Some(value) = value {
                    args[key] = value;
                }
            }
            if args.as_object().map(|o| o.len()).unwrap_or(0) <= 2 {
                bail!("укажите хотя бы одно действие: --power, --brightness, --color, --color-temp, --mode, --temperature, --fan-speed или --position");
            }
            let home = SmartHome::open(cfg.clone(), state_dir, proxy).await?;
            println!("{}", home.execute(&args).await?);
        }
        SmartHomeCmd::Alias { alias, target } => {
            let home = SmartHome::open(cfg.clone(), state_dir, proxy).await?;
            if loaded.config.memory.enabled {
                let mem = std::sync::Arc::new(std::sync::RwLock::new(Memory::load(
                    loaded.config.memory_path(),
                    loaded.config.memory.max_entries,
                    loaded.config.memory.max_chars,
                    loaded.config.memory.prompt_chars,
                )));
                home.attach_memory(mem);
            }
            println!("{}", home.set_alias(&alias, &target)?);
        }
        SmartHomeCmd::Default { target, category } => {
            let home = SmartHome::open(cfg.clone(), state_dir, proxy).await?;
            if loaded.config.memory.enabled {
                let mem = std::sync::Arc::new(std::sync::RwLock::new(Memory::load(
                    loaded.config.memory_path(),
                    loaded.config.memory.max_entries,
                    loaded.config.memory.max_chars,
                    loaded.config.memory.prompt_chars,
                )));
                home.attach_memory(mem);
            }
            println!("{}", home.set_default(&target, category.as_deref())?);
        }
        SmartHomeCmd::Aliases => {
            let home = SmartHome::open(cfg.clone(), state_dir, proxy).await?;
            let prefs = home.preferences();
            if let Some(d) = prefs
                .default_device
                .as_ref()
                .or(cfg.default_device.as_ref())
            {
                println!("Основное устройство: {d}");
            }
            for (k, v) in cfg
                .default_by_category
                .iter()
                .chain(&prefs.default_by_category)
            {
                println!("По умолчанию [{k}]: {v}");
            }
            let mut merged = cfg.aliases.clone();
            merged.extend(prefs.aliases);
            if merged.is_empty() {
                println!("Псевдонимы не заданы.");
            } else {
                for (k, v) in merged {
                    println!("  «{k}» → {v}");
                }
            }
        }
        SmartHomeCmd::Logout => {
            SmartHome::logout(state_dir)?;
            println!(
                "Сессия и локальные ключи Tuya удалены. Перезапустите petrovichd, чтобы освободить инструмент."
            );
        }
    }
    Ok(())
}

fn ipc_call(
    loaded: &petrovich_core::LoadedConfig,
    payload: serde_json::Value,
) -> Result<serde_json::Value> {
    let sock = loaded.config.control_socket_path();
    let mut stream = UnixStream::connect(&sock).with_context(|| {
        format!(
            "нет связи с petrovichd через {} (демон запущен?)",
            sock.display()
        )
    })?;
    stream.set_read_timeout(Some(Duration::from_secs(125)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut line = serde_json::to_string(&payload)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line)?;
    let resp: serde_json::Value =
        serde_json::from_str(resp_line.trim()).context("неверный JSON-ответ от petrovichd")?;
    if !resp.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let msg = resp
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("ошибка демона");
        bail!("{msg}");
    }
    Ok(resp)
}

fn plugins_cmd(loaded: &petrovich_core::LoadedConfig, cmd: PluginsCmd) -> Result<()> {
    use petrovich_tools::plugins::{Plugin, Plugins};
    let cfg = &loaded.config.plugins;
    match cmd {
        PluginsCmd::List => {
            let mut names: std::collections::BTreeSet<_> = cfg.enabled.iter().cloned().collect();
            if cfg.dir.try_exists()? {
                for entry in std::fs::read_dir(&cfg.dir)? {
                    let entry = entry?;
                    if entry.file_type()?.is_dir() {
                        names.insert(entry.file_name().to_string_lossy().into_owned());
                    }
                }
            }
            if names.is_empty() {
                println!("Нет плагинов в {}", cfg.dir.display());
            }
            for name in names {
                match Plugin::inspect(&cfg.dir, &name) {
                    Ok(plugin) => {
                        let state = if cfg.enabled.contains(&name) {
                            "разрешён"
                        } else {
                            "выключен"
                        };
                        println!(
                            "{name} [{state}] {}",
                            plugin
                                .definitions()
                                .iter()
                                .map(|d| d.function.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                    }
                    Err(e) => println!("{name} [ошибка] {e:#}"),
                }
            }
        }
        PluginsCmd::Info { name } => {
            let plugin = Plugin::inspect(&cfg.dir, &name)?;
            println!("{}", serde_json::to_string_pretty(&plugin.definitions())?);
        }
        PluginsCmd::Test { name, args } => {
            let runtime = petrovich_tools::plugins::PluginRuntime::from_config(
                loaded.config.plugins_state_dir(),
                loaded.secrets.clone(),
                loaded.config.network.proxy.clone(),
                cfg,
            );
            let (plugins, errors) = Plugins::load_with_runtime(cfg, runtime);
            for error in errors {
                eprintln!("{error}");
            }
            let message = tokio::runtime::Runtime::new()?.block_on(plugins.run(&name, &args))?;
            println!("{message}");
        }
        PluginsCmd::Reload => {
            let resp = ipc_call(loaded, serde_json::json!({"cmd":"plugins_reload"}))?;
            println!("{}", resp["message"].as_str().unwrap_or("OK"));
        }
    }
    Ok(())
}

fn ipc_live(loaded: &petrovich_core::LoadedConfig) -> Result<()> {
    let resp = ipc_call(loaded, serde_json::json!({"cmd": "status"}))?;
    if let Some(data) = resp.get("data") {
        println!("{}", serde_json::to_string_pretty(data)?);
    }
    Ok(())
}

fn ipc_say(loaded: &petrovich_core::LoadedConfig, text: &str) -> Result<()> {
    let resp = ipc_call(loaded, serde_json::json!({"cmd": "say", "text": text}))?;
    println!(
        "{}",
        resp.get("message").and_then(|v| v.as_str()).unwrap_or("OK")
    );
    Ok(())
}

fn ipc_ask(
    loaded: &petrovich_core::LoadedConfig,
    text: &str,
    speak: bool,
    agent: Option<&str>,
) -> Result<()> {
    let resp = ipc_call(
        loaded,
        serde_json::json!({"cmd": "ask", "text": text, "speak": speak, "agent": agent}),
    )?;
    if let Some(ans) = resp
        .get("data")
        .and_then(|d| d.get("answer"))
        .and_then(|a| a.as_str())
    {
        println!("{ans}");
    }
    if let Some(t) = resp.get("data").and_then(|d| d.get("timings")) {
        eprintln!("тайминги: {t}");
    }
    Ok(())
}

fn ipc_exec(
    loaded: &petrovich_core::LoadedConfig,
    tool: &str,
    args_str: &str,
    confirmed: bool,
) -> Result<()> {
    let args: serde_json::Value =
        serde_json::from_str(args_str).context("args должны быть корректным JSON")?;
    let resp = ipc_call(
        loaded,
        serde_json::json!({
            "cmd": "execute",
            "tool": tool,
            "args": args,
            "confirmed": confirmed,
        }),
    )?;
    if let Some(msg) = resp.get("message").and_then(|v| v.as_str()) {
        println!("{msg}");
    } else if let Some(data) = resp.get("data") {
        println!("{}", serde_json::to_string_pretty(data)?);
    }
    Ok(())
}

fn agents_cmd(loaded: &petrovich_core::LoadedConfig, cmd: AgentsCmd) -> Result<()> {
    let payload = match cmd {
        AgentsCmd::List => serde_json::json!({"cmd": "agents_list"}),
        AgentsCmd::Use { agent } => serde_json::json!({"cmd": "agent_switch", "agent": agent}),
        AgentsCmd::Status { agent } => serde_json::json!({"cmd": "agent_status", "agent": agent}),
        AgentsCmd::Task { agent, prompt } => {
            serde_json::json!({"cmd": "agent_task_start", "agent": agent, "task": prompt})
        }
        AgentsCmd::Tasks => serde_json::json!({"cmd": "agent_tasks"}),
        AgentsCmd::History { agent } => serde_json::json!({"cmd": "agent_history", "agent": agent}),
        AgentsCmd::Clear { agent } => {
            serde_json::json!({"cmd": "agent_clear_history", "agent": agent})
        }
        AgentsCmd::Pair { agent } => serde_json::json!({"cmd": "agent_pair", "agent": agent}),
        AgentsCmd::Notify { text, agent } => {
            serde_json::json!({"cmd": "agent_notify", "agent": agent, "text": text})
        }
    };
    let resp = ipc_call(loaded, payload)?;
    if let Some(data) = resp.get("data") {
        println!("{}", serde_json::to_string_pretty(data)?);
    } else if let Some(msg) = resp.get("message").and_then(|v| v.as_str()) {
        println!("{msg}");
    }
    Ok(())
}

fn mcp_cmd(loaded: &petrovich_core::LoadedConfig, cmd: McpCmd) -> Result<()> {
    let payload = match cmd {
        McpCmd::Status => serde_json::json!({"cmd": "mcp_status"}),
        McpCmd::Tools { caller } => serde_json::json!({"cmd": "tools_list", "caller": caller}),
        McpCmd::Reload => serde_json::json!({"cmd": "mcp_reload"}),
    };
    let resp = ipc_call(loaded, payload)?;
    if let Some(data) = resp.get("data") {
        println!("{}", serde_json::to_string_pretty(data)?);
    } else if let Some(msg) = resp.get("message").and_then(|v| v.as_str()) {
        println!("{msg}");
    }
    Ok(())
}

fn ipc_reload(loaded: &petrovich_core::LoadedConfig) -> Result<()> {
    match ipc_call(loaded, serde_json::json!({"cmd": "reload"})) {
        Ok(resp) => {
            println!(
                "{}",
                resp.get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Конфигурация обновлена.")
            );
            Ok(())
        }
        Err(ipc_err) => {
            // Запасной путь: отправить SIGHUP по PID-файлу.
            let pid_str = std::fs::read_to_string(&loaded.config.daemon.pid_file)
                .with_context(|| format!("{ipc_err:#}"))?;
            let pid: i32 = pid_str.trim().parse().context("неверный PID")?;
            // SAFETY: отправка SIGHUP известному PID процесса.
            let rc = unsafe { libc::kill(pid, libc::SIGHUP) };
            if rc != 0 {
                bail!("SIGHUP pid {pid}: {}", std::io::Error::last_os_error());
            }
            println!("Отправлен SIGHUP процессу {pid}.");
            Ok(())
        }
    }
}

fn memory_cmd(loaded: &petrovich_core::LoadedConfig, cmd: MemoryCmd) -> Result<()> {
    let cfg = &loaded.config;
    if !cfg.memory.enabled {
        bail!("[memory] выключена в конфигурации");
    }
    // Если демон запущен, выполняем через IPC, чтобы не разъехаться с кэшем в RAM.
    let sock_available = cfg.control_socket_path().exists();
    if sock_available {
        let payload = match &cmd {
            MemoryCmd::List => Some(serde_json::json!({"cmd": "memory_list"})),
            MemoryCmd::Add { text, pin } => {
                Some(serde_json::json!({"cmd": "memory_add", "text": text, "pinned": pin}))
            }
            MemoryCmd::Pin { needle } => {
                Some(serde_json::json!({"cmd": "memory_pin", "text": needle, "pinned": true}))
            }
            MemoryCmd::Unpin { needle } => {
                Some(serde_json::json!({"cmd": "memory_pin", "text": needle, "pinned": false}))
            }
            MemoryCmd::Forget { needle, all } => {
                let text = if *all {
                    String::new()
                } else {
                    needle.clone().unwrap_or_default()
                };
                if !*all && text.trim().is_empty() {
                    bail!("укажите подстроку или флаг --all");
                }
                Some(serde_json::json!({"cmd": "memory_forget", "text": text}))
            }
        };
        if let Some(payload) = payload {
            if let Ok(resp) = ipc_call(loaded, payload) {
                if matches!(cmd, MemoryCmd::List) {
                    if let Some(data) = resp.get("data") {
                        print_memory_json(data);
                    }
                } else {
                    println!(
                        "{}",
                        resp.get("message").and_then(|v| v.as_str()).unwrap_or("OK")
                    );
                }
                return Ok(());
            }
        }
    }

    let mut mem = Memory::load(
        cfg.memory_path(),
        cfg.memory.max_entries,
        cfg.memory.max_chars,
        cfg.memory.prompt_chars,
    );
    match cmd {
        MemoryCmd::List => {
            if mem.is_empty() {
                println!("Память пуста ({}).", mem.path().display());
            } else {
                for f in mem.pinned() {
                    println!("[pin] {f}");
                }
                for f in mem.facts() {
                    println!("      {f}");
                }
            }
        }
        MemoryCmd::Add { text, pin } => {
            let added = if pin {
                mem.add_pinned(&text, true)?
            } else {
                mem.add(&text)?
            };
            println!(
                "{}",
                if added {
                    "Сохранено."
                } else {
                    "Уже есть."
                }
            );
        }
        MemoryCmd::Pin { needle } => {
            println!("Закреплено записей: {}.", mem.pin(&needle)?);
        }
        MemoryCmd::Unpin { needle } => {
            println!("Снято закрепление с записей: {}.", mem.unpin(&needle)?);
        }
        MemoryCmd::Forget { needle, all } => {
            let key = if all {
                String::new()
            } else {
                needle.unwrap_or_default()
            };
            if !all && key.trim().is_empty() {
                bail!("укажите подстроку или флаг --all");
            }
            println!("Удалено записей: {}.", mem.forget(&key)?);
        }
    }
    Ok(())
}

fn print_memory_json(data: &serde_json::Value) {
    let pinned = data
        .get("pinned")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let facts = data
        .get("facts")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if pinned.is_empty() && facts.is_empty() {
        println!("Память пуста.");
        return;
    }
    for v in pinned {
        if let Some(s) = v.as_str() {
            println!("[pin] {s}");
        }
    }
    for v in facts {
        if let Some(s) = v.as_str() {
            println!("      {s}");
        }
    }
}

fn write_private(path: &Path, value: &str) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| path.display().to_string())?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(value.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn ask_user_code() -> Result<String> {
    eprintln!(
        "Нужен User Code из приложения Tuya Smart или Smart Life:\n         Me → шестерёнка → Account and Security → User Code (внизу).\n         Введите User Code:"
    );
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let code = line.trim().to_owned();
    if code.is_empty() {
        bail!("User Code не указан");
    }
    Ok(code)
}

/// Демон работает с `run_gid` (например, 2200), чтобы его трафик попал в
/// прозрачный прокси. Диагностика должна ходить так же, иначе прямой запрос
/// с root-gid получает 403 от шлюза, хотя сам помощник работает.
fn enter_network_gid(cfg: &petrovich_core::config::Config) {
    let Some(gid) = cfg.daemon.run_gid else {
        return;
    };
    // SAFETY: setgid вызывается до сетевых запросов; UID остаётся root.
    if unsafe { libc::getegid() } == gid || unsafe { libc::setgid(gid) } == 0 {
        return;
    }
    eprintln!(
        "предупреждение: setgid({gid}) не удался: {}",
        std::io::Error::last_os_error()
    );
}

fn status(loaded: &petrovich_core::LoadedConfig) -> Result<()> {
    println!("конфигурация: {}", loaded.path.display());
    let pidfile = &loaded.config.daemon.pid_file;
    match std::fs::read_to_string(pidfile)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    {
        Some(pid) if process_is_daemon(pid) => {
            println!("демон: работает, pid {pid}");
            if let Ok(s) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
                for line in s.lines().filter(|l| {
                    l.starts_with("VmRSS:") || l.starts_with("Threads:") || l.starts_with("VmPeak:")
                }) {
                    println!("  {line}");
                }
            }
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                let f: Vec<&str> = stat.split_whitespace().collect();
                if f.len() > 14 {
                    let ticks: u64 =
                        f[13].parse::<u64>().unwrap_or(0) + f[14].parse::<u64>().unwrap_or(0);
                    println!("  CPU: {:.1} с", ticks as f64 / 100.0);
                }
            }
        }
        Some(pid) => {
            println!("демон: pid {pid} из pid-файла не является petrovichd (устаревший файл?)")
        }
        _ => println!("демон: не запущен ({})", pidfile.display()),
    }
    let cfg = &loaded.config;
    let agents_eff = cfg.agents.effective_entries();
    let enabled_agents: Vec<&str> = agents_eff
        .iter()
        .filter(|(_, a)| a.enabled)
        .map(|(id, _)| id.as_str())
        .collect();
    println!(
        "агенты: по умолчанию={}, включены=[{}]",
        cfg.agents.default,
        enabled_agents.join(", ")
    );
    println!(
        "MCP: сервер={}, клиентов={}",
        if cfg.mcp.server.enabled {
            cfg.mcp.server.bind.as_str()
        } else {
            "выключен"
        },
        cfg.mcp.clients.values().filter(|c| c.enabled).count()
    );
    println!(
        "активация: {}",
        if cfg.wakeword.enabled {
            "включена"
        } else {
            "выключена"
        }
    );
    if cfg.wakeword.enabled {
        println!("  модель: {}", cfg.wakeword.model.display());
        println!("  backbone: {}", cfg.wakeword.assets.display());
    }
    println!("LLM: {} ({})", cfg.llm.model, cfg.llm.base_url);
    println!("STT: {:?}, TTS: {:?}", cfg.stt.provider, cfg.tts.provider);
    println!("отключённые инструменты: {:?}", cfg.tools.disabled);
    Ok(())
}

fn doctor(loaded: &petrovich_core::LoadedConfig) -> Result<()> {
    let mut failures = 0;
    let ok = |m: &str| println!("  ok   {m}");
    let warn = |m: &str| println!("  WARN {m}");
    let mut fail = |m: &str| {
        println!("  FAIL {m}");
        failures += 1;
    };
    let cfg = &loaded.config;
    if cfg.vad.short_silence_ms < 1000 || cfg.vad.resume_pause_ms < 700 {
        warn(&format!(
            "VAD обрывает паузы: short_silence={} мс, resume={} мс (ожидается >=1000/700)",
            cfg.vad.short_silence_ms, cfg.vad.resume_pause_ms
        ));
    } else {
        ok("VAD пережидает естественные паузы");
    }
    if cfg.audio.mic_gain > 0 {
        let out = Command::new("amixer")
            .args(["-c", "0", "sget", "PDM Gain"])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                if text.contains("Playback channels") && text.contains("Mono:") {
                    let level = text
                        .split("Mono:")
                        .nth(1)
                        .and_then(|v| v.split_whitespace().next())
                        .unwrap_or("?");
                    if level.starts_with('0') {
                        fail("PDM Gain = 0: микрофон не слышит");
                    } else {
                        ok(&format!("PDM Gain {level}"));
                    }
                } else {
                    warn("PDM Gain не найден");
                }
            }
            _ => warn("amixer не читает PDM Gain"),
        }
    }
    let daemon_up = std::fs::read_to_string(&cfg.daemon.pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .is_some_and(process_is_daemon);
    for (name, proxy) in [
        ("STT", cfg.proxy_for(&cfg.stt.proxy)),
        ("LLM", cfg.proxy_for(&cfg.llm.proxy)),
        ("TTS", cfg.proxy_for(&cfg.tts.proxy)),
        ("Tavily", cfg.proxy_for(&cfg.tools.web.search_proxy)),
        ("Spotify", cfg.proxy_for(&cfg.tools.spotify.proxy)),
    ] {
        let p = proxy.trim();
        if p.is_empty() {
            continue;
        }
        let shown = petrovich_core::config::redact_proxy(p);
        let Some(rest) = p
            .strip_prefix("socks5h://")
            .or_else(|| p.strip_prefix("socks5://"))
            .or_else(|| p.strip_prefix("http://"))
            .or_else(|| p.strip_prefix("https://"))
        else {
            fail(&format!("{name}: неверный proxy {shown}"));
            continue;
        };
        // Логин и пароль — не часть адреса: проверяется только TCP до хоста.
        let host = rest.rsplit('@').next().unwrap_or(rest);
        let addr = host.split('/').next().unwrap_or(host);
        match addr.to_socket_addrs().ok().and_then(|mut a| a.next()) {
            Some(addr) => {
                let timeout = std::time::Duration::from_millis(700);
                if std::net::TcpStream::connect_timeout(&addr, timeout).is_ok() {
                    ok(&format!("{name}: прокси {addr} доступен"));
                } else if addr.ip().is_loopback() && !daemon_up {
                    // Встроенный ByeDPI поднимает петлевой SOCKS5 только
                    // вместе с petrovichd. Без демона это не ошибка.
                    warn(&format!(
                        "{name}: прокси {addr} не отвечает (petrovichd не запущен)"
                    ));
                } else {
                    fail(&format!("{name}: прокси {addr} не отвечает"));
                }
            }
            None => warn(&format!("{name}: не разобрать proxy {shown}")),
        }
    }
    match profile::resolve(&cfg.hardware.model) {
        Ok(p) => ok(&format!("модель {} ({})", p.model_name, p.codename)),
        Err(e) => fail(&format!("модель: {e}")),
    }
    if cfg.wakeword.enabled {
        if cfg.wakeword.model.exists() {
            ok("модель активации найдена");
        } else {
            fail(&format!(
                "нет модели активации {}",
                cfg.wakeword.model.display()
            ));
        }
        if petrovich_wakeword::micro::is_micro_manifest(&cfg.wakeword.model) {
            ok("движок microWakeWord");
        } else if cfg.wakeword.assets.exists() {
            ok("feature-backbone найден");
        } else {
            fail(&format!("нет backbone {}", cfg.wakeword.assets.display()));
        }
    }
    match petrovich_audio::vqe::available() {
        Ok(()) => ok("VQE прошивки доступен"),
        Err(e) => warn(&format!(
            "VQE недоступен: {e}; используется собственный DSP"
        )),
    }
    if Command::new("amixer")
        .args(["-D", &cfg.audio.playback_pcm, "sget", "Master"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        ok("ALSA Master доступен");
    } else {
        fail("amixer не читает Master");
    }
    if let Ok(p) = profile::resolve(&cfg.hardware.model) {
        if Path::new("/proc/bus/input/devices").exists() {
            let text = std::fs::read_to_string("/proc/bus/input/devices").unwrap_or_default();
            let name = cfg
                .hardware
                .input_device
                .as_deref()
                .unwrap_or(p.input_device);
            if petrovich_hw::buttons::find_event_node(name, &text).is_some() {
                ok("кнопки найдены");
            } else {
                warn(&format!("кнопки {name} не найдены"));
            }
        }
        if Path::new(&p.clock_path("A1")).exists() {
            ok("часы найдены");
        } else {
            warn("часы не найдены (возможна ревизия без панели)");
        }
        match petrovich_hw::light::LightSensor::open(cfg.hardware.light_sensor.as_deref()) {
            Some(mut s) => match s.read() {
                Some(lux) => ok(&format!(
                    "датчик освещённости: {lux:.1} лк ({})",
                    s.path().display()
                )),
                None => warn("датчик освещённости найден, но значение не читается"),
            },
            None => warn("датчик освещённости не найден; яркость фиксированная"),
        }
        let gpio = cfg.hardware.mic_mute_gpio.or(p.mute_gpio);
        if let Some(g) = gpio {
            let path = format!("/sys/class/gpio/gpio{g}/value");
            if Path::new(&path).exists() {
                ok(&format!("GPIO мута {g} доступен"));
            } else {
                warn(&format!("GPIO мута {g} недоступен"));
            }
        }
    }
    if pids("maind").is_empty() && pids("quasar_launcher2").is_empty() {
        ok("Quasar/maind не запущены");
    } else {
        fail("Quasar или maind работают: возможны обращения к Яндексу");
    }
    let ips = resolve_hosts(&default_yandex_hosts());
    if ips.is_empty() {
        ok("домены Яндекса не разрешаются");
    } else {
        warn(&format!(
            "домены Яндекса разрешаются в {} адрес(ов)",
            ips.len()
        ));
        match active_remote_ips() {
            Ok(conns) => {
                let hit: Vec<String> = conns
                    .iter()
                    .filter(|ip| ips.contains(ip))
                    .map(ToString::to_string)
                    .collect();
                if hit.is_empty() {
                    ok("активных TCP-соединений с найденными адресами нет");
                } else {
                    fail(&format!("есть TCP-соединения с Яндексом: {hit:?}"));
                }
            }
            Err(e) => warn(&format!("не удалось прочитать /proc/net/tcp: {e}")),
        }
    }
    // Кэш озвучки (до 8 МБ) установщик очищает сам, когда не хватает места,
    // поэтому он считается свободным: иначе на заполненной Станции проверка
    // проваливалась бы просто от того, что колонкой пользуются.
    let cache_dir = cfg.tts_cache_dir();
    let reclaimable = if cache_dir.starts_with("/data") {
        dir_size_kb(&cache_dir)
    } else {
        0
    };
    match disk_free("/data") {
        Some(kb) => {
            let (good, line) = data_space_verdict(kb, reclaimable);
            if good {
                ok(&line);
            } else {
                fail(&line);
            }
        }
        None => warn("не удалось прочитать /data"),
    }
    if let Ok(mem) = std::fs::read_to_string("/proc/meminfo") {
        if let Some(kb) = mem
            .lines()
            .find(|l| l.starts_with("MemAvailable:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
        {
            if kb < 30 * 1024 {
                warn(&format!("мало памяти: {} МиБ", kb / 1024));
            } else {
                ok(&format!("доступно памяти: {} МиБ", kb / 1024));
            }
        }
    }
    if failures == 0 {
        println!("итог: критических проблем нет");
        Ok(())
    } else {
        bail!("итог: проблем — {failures}")
    }
}

fn read_tail_lines(path: &Path, take: usize, max_bytes: u64) -> std::io::Result<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    if start > 0 {
        let _ = lines.next();
    }
    let all: Vec<String> = lines.map(str::to_owned).collect();
    let skip = all.len().saturating_sub(take);
    Ok(all.into_iter().skip(skip).collect())
}

fn logs(loaded: &petrovich_core::LoadedConfig, lines: usize) -> Result<()> {
    let candidates = [
        loaded.config.daemon.state_dir.join("../log/petrovichd.log"),
        PathBuf::from("/data/petrovich/log/petrovichd.log"),
        PathBuf::from("/tmp/petrovichd.log"),
    ];
    for p in candidates {
        if let Ok(tail) = read_tail_lines(&p, lines.clamp(1, 2000), 64 * 1024) {
            for l in tail {
                println!("{l}");
            }
            return Ok(());
        }
    }
    bail!("журнал не найден")
}

fn wake_test(loaded: &petrovich_core::LoadedConfig, path: &Path) -> Result<()> {
    let cfg = &loaded.config;
    let bytes = std::fs::read(path).with_context(|| path.display().to_string())?;
    let wav = petrovich_core::wav::parse(&bytes)?;
    let mono = wav.to_mono();
    let pcm = if wav.sample_rate != 16_000 {
        petrovich_audio::resample::resample(&mono, wav.sample_rate, 16_000)
    } else {
        mono
    };
    let mut w = petrovich_wakeword::WakeWord::load(
        &cfg.wakeword.model,
        &cfg.wakeword.assets,
        cfg.wakeword.threshold,
        0.0,
        cfg.wakeword.gain,
        cfg.wakeword.refractory_ms,
    )?;
    let mut peak = 0.0f32;
    let mut hits = 0;
    for (i, chunk) in pcm.chunks(1280).enumerate() {
        for d in w.push(chunk, i as u64 * 80) {
            hits += 1;
            println!("срабатывание: {:.1} мс, score {:.4}", d.at_ms, d.score);
        }
        peak = peak.max(w.last_score());
    }
    println!(
        "модель «{}», порог {:.3}, пик {:.4}, срабатываний {hits}, длительность {} мс",
        w.name(),
        w.threshold(),
        peak,
        pcm.len() * 1000 / 16_000
    );
    Ok(())
}

fn commands_test(loaded: &petrovich_core::LoadedConfig, path: &Path) -> Result<()> {
    let cfg = &loaded.config;
    if !cfg.commands.enabled {
        bail!("[commands] выключен в конфигурации");
    }
    let mut spotter = petrovich_audio::spotter::CommandSpotter::open(&cfg.commands.model)
        .map_err(|e| anyhow::anyhow!("command spotter: {e:#}"))?;
    let bytes = std::fs::read(path).with_context(|| path.display().to_string())?;
    let wav = petrovich_core::wav::parse(&bytes)?;
    let mono = wav.to_mono();
    let pcm = if wav.sample_rate != 16_000 {
        petrovich_audio::resample::resample(&mono, wav.sample_rate, 16_000)
    } else {
        mono
    };
    let mut found = 0;
    for chunk in pcm.chunks(320) {
        for command in spotter.feed(chunk) {
            found += 1;
            println!("команда: {command:?}");
        }
    }
    println!(
        "command spotter: {}, команд {found}, длительность {} мс",
        cfg.commands.model.display(),
        pcm.len() * 1000 / 16_000
    );
    Ok(())
}

fn default_yandex_hosts() -> Vec<String> {
    [
        "yandex.net",
        "yandex.ru",
        "yandex.com",
        "alice.yandex.net",
        "uniproxy.alice.yandex.net",
        "clck.yandex.net",
        "quasar.yandex.net",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn resolve_hosts(hosts: &[String]) -> Vec<IpAddr> {
    let mut out = Vec::new();
    for h in hosts.iter().take(8) {
        if let Ok(addrs) = (h.as_str(), 443).to_socket_addrs() {
            for a in addrs {
                if !out.contains(&a.ip()) {
                    out.push(a.ip());
                }
            }
        }
    }
    out
}

fn active_remote_ips() -> Result<Vec<IpAddr>> {
    let mut out = Vec::new();
    for (path, v6) in [("/proc/net/tcp", false), ("/proc/net/tcp6", true)] {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 4 || f[3] != "01" {
                continue;
            }
            let Some((_, hex)) = f[2].split_once(':') else {
                continue;
            };
            if let Some(ip) = parse_proc_ip(hex, v6) {
                if !out.contains(&ip) {
                    out.push(ip);
                }
            }
        }
    }
    Ok(out)
}

fn parse_proc_ip(hex: &str, v6: bool) -> Option<IpAddr> {
    if v6 {
        if hex.len() != 32 {
            return None;
        }
        let mut bytes = [0u8; 16];
        for word in 0..4 {
            let v = u32::from_str_radix(&hex[word * 8..word * 8 + 8], 16).ok()?;
            bytes[word * 4..word * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        Some(IpAddr::V6(Ipv6Addr::from(bytes)))
    } else {
        if hex.len() != 8 {
            return None;
        }
        let v = u32::from_str_radix(hex, 16).ok()?;
        Some(IpAddr::V4(Ipv4Addr::from(v.swap_bytes())))
    }
}

fn tts_test(loaded: &petrovich_core::LoadedConfig, text: &str, out: &Path) -> Result<()> {
    use futures_util::StreamExt as _;
    let rt = tokio::runtime::Runtime::new()?;
    let mut tts_cfg = loaded.config.tts.clone();
    tts_cfg.proxy = loaded.config.proxy_for(&tts_cfg.proxy).to_owned();
    let tts = petrovich_providers::tts_from_config(&tts_cfg, &loaded.secrets)?;
    let mut audio = rt.block_on(tts.synthesize(text))?;
    let mut bytes = Vec::new();
    rt.block_on(async {
        while let Some(chunk) = audio.stream.next().await {
            bytes.extend_from_slice(&chunk?);
        }
        Ok::<(), anyhow::Error>(())
    })?;
    // TTS отдаёт сырой PCM. Пишем WAV: файл можно подать в stt-test и
    // прослушать, а не гадать по байтам.
    let mut samples: Vec<i16> = bytes
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    let channels = audio.channels.max(1) as usize;
    if channels > 1 {
        samples = samples
            .chunks_exact(channels)
            .map(|f| (f.iter().map(|v| i32::from(*v)).sum::<i32>() / channels as i32) as i16)
            .collect();
    }
    let wav = petrovich_core::wav::encode_mono(audio.sample_rate, &samples);
    std::fs::write(out, &wav)?;
    println!(
        "TTS: {:.2} с при {} Гц, {} канал(ов); файл {}",
        samples.len() as f64 / f64::from(audio.sample_rate),
        audio.sample_rate,
        channels,
        out.display()
    );
    Ok(())
}

fn stt_test(loaded: &petrovich_core::LoadedConfig, wav: &Path) -> Result<()> {
    let bytes = std::fs::read(wav)?;
    petrovich_core::wav::parse(&bytes)?;
    let mut stt_cfg = loaded.config.stt.clone();
    stt_cfg.proxy = loaded.config.proxy_for(&stt_cfg.proxy).to_owned();
    let stt = petrovich_providers::stt_from_config(&stt_cfg, &loaded.secrets)?;
    let rt = tokio::runtime::Runtime::new()?;
    let text = rt.block_on(stt.transcribe(bytes))?;
    println!("STT: {text}");
    Ok(())
}

fn light_test(loaded: &petrovich_core::LoadedConfig) -> Result<()> {
    let mut sensor =
        petrovich_hw::light::LightSensor::open(loaded.config.hardware.light_sensor.as_deref())
            .ok_or_else(|| anyhow::anyhow!("датчик освещённости не найден"))?;
    println!("датчик: {}", sensor.path().display());
    for i in 0..5 {
        match sensor.read() {
            Some(lux) => println!("{i}: {lux:.1} лк"),
            None => println!("{i}: значение не читается"),
        }
        if i < 4 {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    Ok(())
}

fn weather_test(loaded: &petrovich_core::LoadedConfig) -> Result<()> {
    let t = &loaded.config.tools;
    let lat = t
        .weather
        .latitude
        .ok_or_else(|| anyhow::anyhow!("нет weather_latitude"))?;
    let lon = t
        .weather
        .longitude
        .ok_or_else(|| anyhow::anyhow!("нет weather_longitude"))?;
    let w = petrovich_tools::Weather::new(
        t.weather.url.clone(),
        lat,
        lon,
        t.weather.place.clone(),
        t.web.timeout_ms,
        t.web.allow_private,
    )?
    .with_proxy(loaded.config.network.proxy.trim());
    let rt = tokio::runtime::Runtime::new()?;
    println!("{}", rt.block_on(w.current())?);
    Ok(())
}

fn process_is_daemon(pid: u32) -> bool {
    if !Path::new(&format!("/proc/{pid}")).exists() {
        return false;
    }
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| String::from_utf8_lossy(&b).contains("petrovichd"))
        .unwrap_or(false)
}

fn fetch_test(loaded: &petrovich_core::LoadedConfig, url: &str, proxy: Option<&str>) -> Result<()> {
    let t = &loaded.config.tools;
    // Команда называется «проверить прямой доступ»: без --proxy идём
    // напрямую, а не через network.proxy. Явный --proxy задаёт прокси.
    let proxy = proxy.unwrap_or("").trim();
    let web =
        petrovich_tools::Web::with_fetch_proxy(t.web.timeout_ms, t.web.max_bytes, false, proxy)?;
    let rt = tokio::runtime::Runtime::new()?;
    let page = rt.block_on(web.fetch(url))?;
    println!(
        "HTTP OK{}: {} байт, {}",
        if proxy.is_empty() {
            " (напрямую)"
        } else {
            " (через прокси)"
        },
        page.text.len(),
        page.url
    );
    Ok(())
}

fn search_test(loaded: &petrovich_core::LoadedConfig, query: &str) -> Result<()> {
    let t = &loaded.config.tools;
    let search_keys = petrovich_core::ApiKeys::from_secrets(
        &loaded.secrets,
        &t.web.search_api_key_env,
        &t.web.search_api_key_envs,
    );
    if search_keys.is_empty() {
        anyhow::bail!("поиск не настроен: нужен ключ Tavily в secrets.env");
    }
    let web = petrovich_tools::Web::with_search_proxy(
        t.web.timeout_ms,
        t.web.max_bytes,
        t.web.allow_private,
        loaded.config.proxy_for(&t.web.search_proxy),
    )?
    .with_fetch_client_proxy(t.web.timeout_ms, loaded.config.network.proxy.trim())?
    .with_search_api_keys(search_keys);
    let rt = tokio::runtime::Runtime::new()?;
    let hits = rt.block_on(web.search(query))?;
    if hits.is_empty() {
        println!("Ничего не найдено.");
        return Ok(());
    }
    for (i, hit) in hits.iter().enumerate() {
        println!("{}. {}\n{}\n{}", i + 1, hit.title, hit.url, hit.snippet);
    }
    Ok(())
}

fn llm_test(loaded: &petrovich_core::LoadedConfig, text: &str) -> Result<()> {
    let mut llm_cfg = loaded.config.llm.clone();
    llm_cfg.proxy = loaded.config.proxy_for(&llm_cfg.proxy).to_owned();
    let llm = petrovich_providers::OpenAiLlm::new(&llm_cfg, &loaded.secrets)?;
    let rt = tokio::runtime::Runtime::new()?;
    let mut messages = Vec::new();
    if !loaded.config.llm.system_prompt.trim().is_empty() {
        messages.push(petrovich_core::chat::ChatMessage::system(
            &loaded.config.llm.system_prompt,
        ));
    }
    messages.push(petrovich_core::chat::ChatMessage::user(text));
    let mut rx = rt.block_on(llm.chat_stream(messages, Vec::new()))?;
    let mut out = String::new();
    rt.block_on(async {
        while let Some(ev) = rx.recv().await {
            match ev {
                petrovich_core::chat::LlmEvent::TextDelta(t) => out.push_str(&t),
                petrovich_core::chat::LlmEvent::Error(e) => anyhow::bail!(e),
                _ => {}
            }
        }
        Ok::<(), anyhow::Error>(())
    })?;
    let mut chunker = SentenceChunker::default();
    let mut sentences = Vec::new();
    chunker.push(&out, &mut sentences);
    if let Some(s) = chunker.flush() {
        sentences.push(s);
    }
    let mut spoken = sentences.join(" ");
    if chunker.code_seen() && !spoken.contains("Код не пишу.") {
        spoken.push_str(" Код не пишу.");
    }
    println!("LLM: {}", spoken.trim());
    if chunker.code_seen() {
        eprintln!("код вырезан из озвучки");
    }
    Ok(())
}

fn audio_test(loaded: &petrovich_core::LoadedConfig, seconds: u32) -> Result<()> {
    let cfg = &loaded.config;
    let path = std::env::temp_dir().join(format!("petrovich-audio-{}.wav", std::process::id()));
    let result = (|| -> Result<()> {
        let out = Command::new("arecord")
            .args([
                "-D",
                &cfg.audio.capture_pcm,
                "-f",
                "S16_LE",
                "-r",
                &cfg.audio.capture_rate.to_string(),
                "-c",
                &cfg.audio.capture_channels.to_string(),
                "-d",
                &seconds.to_string(),
                path.to_str().unwrap_or("/tmp/petrovich-audio.wav"),
            ])
            .output()
            .context("arecord не запущен")?;
        if !out.status.success() {
            bail!("arecord: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let wav = petrovich_core::wav::parse(&std::fs::read(&path)?)?;
        println!(
            "запись: {} Гц, {} каналов, {} мс",
            wav.sample_rate,
            wav.channels,
            wav.duration_ms()
        );
        for ch in 0..wav.channels as usize {
            let vals: Vec<i16> = wav
                .samples
                .iter()
                .skip(ch)
                .step_by(wav.channels as usize)
                .copied()
                .collect();
            let rms = (vals.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>()
                / vals.len().max(1) as f64)
                .sqrt();
            let db = if rms <= 1.0 {
                -120.0
            } else {
                20.0 * (rms / 32768.0).log10()
            };
            let clip = vals.iter().filter(|v| v.unsigned_abs() >= 32700).count();
            println!("  канал {ch}: RMS {db:.1} dBFS, клипов {clip}");
        }
        println!(
            "VQE: {}",
            if petrovich_audio::vqe::available().is_ok() {
                "доступен"
            } else {
                "нет"
            }
        );
        Ok(())
    })();
    // Запись содержит голос пользователя: удаляем её на любом исходе,
    // включая ошибку разбора WAV.
    let _ = std::fs::remove_file(&path);
    result
}

fn audio_record(
    loaded: &petrovich_core::LoadedConfig,
    seconds: u32,
    out: &Path,
    denoise: bool,
) -> Result<()> {
    let cfg = &loaded.config.audio;
    anyhow::ensure!(seconds > 0, "seconds должно быть > 0");
    if cfg.mic_gain > 0 {
        if let Err(e) = petrovich_audio::volume::set_mic_gain(0, cfg.mic_gain) {
            eprintln!(
                "микрофон: не удалось выставить PDM Gain {}%: {e:#}",
                cfg.mic_gain
            );
        }
    }
    let mut capture = petrovich_audio::alsa::Pcm::open(
        Some(&cfg.alsa_lib),
        &cfg.capture_pcm,
        cfg.capture_rate,
        cfg.capture_channels,
        cfg.period_ms,
        true,
    )
    .with_context(|| format!("захват {} @ {} Гц", cfg.capture_pcm, cfg.capture_rate))?;
    let mut frontend = petrovich_audio::AudioFrontend::new(cfg)?;
    let mut enhancer =
        denoise.then(|| petrovich_audio::rnnoise::SpeechEnhancer::new(cfg.speech_denoise_mix));
    println!(
        "тракт: {} Гц моно, VQE={}, шумодав={}",
        cfg.sample_rate,
        if frontend.uses_vqe() {
            "прошивка"
        } else {
            "собственный DSP"
        },
        if denoise { "rnnoise" } else { "выкл" }
    );
    println!("RECORDING_STARTED ({seconds} с)");
    let _ = std::io::stdout().flush();

    let target_samples = seconds as usize * cfg.sample_rate as usize;
    let capture_channels = cfg.capture_channels as usize;
    let capacity = capture.frames_per_period() * capture_channels;
    let mut block = petrovich_audio::CaptureBlock {
        samples: vec![0i16; capacity],
        frames: 0,
        channels: capture_channels,
        rate: cfg.capture_rate,
    };
    let mut recorded: Vec<i16> = Vec::with_capacity(target_samples + cfg.sample_rate as usize);
    while recorded.len() < target_samples {
        block.samples.resize(capacity, 0);
        match capture.read(&mut block.samples) {
            Ok(0) => std::thread::sleep(Duration::from_millis(10)),
            Ok(n) => {
                block.frames = n;
                block.samples.truncate(n * capture_channels);
                for frame in frontend.push(&block) {
                    let src = frame.speech_samples();
                    if let Some(enh) = enhancer.as_mut() {
                        let (clean, _) = enh.process(src);
                        recorded.extend_from_slice(&clean);
                    } else {
                        recorded.extend_from_slice(src);
                    }
                }
            }
            Err(e) => bail!("захват ALSA: {e:#}"),
        }
    }
    recorded.truncate(target_samples);

    let wav = petrovich_core::wav::encode_mono(cfg.sample_rate, &recorded);
    std::fs::write(out, &wav).with_context(|| format!("запись {}", out.display()))?;

    let rms_db = petrovich_audio::vad::dbfs(&recorded);
    let peak = recorded.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    let peak_db = if peak == 0 {
        -120.0
    } else {
        20.0 * (f64::from(peak) / 32768.0).log10()
    };
    let clips = recorded
        .iter()
        .filter(|s| s.unsigned_abs() >= 32700)
        .count();
    println!(
        "сохранено: {} ({} байт, {} с) — RMS {rms_db:.1} dBFS, пик {peak_db:.1} dBFS (abs {peak}), клипов {clips}",
        out.display(),
        wav.len(),
        seconds
    );
    Ok(())
}

fn pids(name: &str) -> Vec<u32> {
    let mut out = Vec::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for e in dir.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if let Ok(cmd) = std::fs::read(format!("/proc/{pid}/cmdline")) {
                let text = String::from_utf8_lossy(&cmd);
                if text
                    .split('\0')
                    .any(|arg| arg.rsplit('/').next() == Some(name))
                {
                    out.push(pid);
                }
            }
        }
    }
    out
}

fn disk_free(path: &str) -> Option<u64> {
    let out = Command::new("df").args(["-k", path]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()
}

/// Сколько места нужно на /data, чтобы следующее обновление поместилось.
const DATA_MIN_FREE_KB: u64 = 20 * 1024;

/// Итог проверки места: свободное плюс то, что можно освободить без потерь.
fn data_space_verdict(free_kb: u64, reclaimable_kb: u64) -> (bool, String) {
    let extra = if reclaimable_kb >= 1024 {
        format!(" (+{} МиБ кэш озвучки)", reclaimable_kb / 1024)
    } else {
        String::new()
    };
    if free_kb + reclaimable_kb > DATA_MIN_FREE_KB {
        (
            true,
            format!("свободно на /data: {} МиБ{extra}", free_kb / 1024),
        )
    } else {
        (
            false,
            format!("мало места на /data: {} МиБ{extra}", free_kb / 1024),
        )
    }
}

/// Размер файлов каталога (без подкаталогов) в КиБ; нет каталога — 0.
fn dir_size_kb(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let bytes: u64 = entries
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum();
    bytes / 1024
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_ipv4_and_ipv6() {
        assert_eq!(
            parse_proc_ip("0100007F", false),
            Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)))
        );
        assert_eq!(parse_proc_ip("0100007F", true), None);
        let v6 = parse_proc_ip("00000000000000000000000001000000", true);
        assert_eq!(v6, Some(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }

    #[test]
    fn tts_cache_counts_as_free_space() {
        // Станция после обновления 0.3.21: 19 МиБ свободно, кэш пуст.
        let (good, line) = data_space_verdict(20_184, 0);
        assert!(!good);
        assert_eq!(line, "мало места на /data: 19 МиБ");
        // Кэш озвучки установщик очистит сам.
        let (good, line) = data_space_verdict(14_000, 8 * 1024);
        assert!(good);
        assert_eq!(line, "свободно на /data: 13 МиБ (+8 МиБ кэш озвучки)");
        assert!(data_space_verdict(25_000, 0).0);
    }

    #[test]
    fn dir_size_sums_files_only() {
        let dir = std::env::temp_dir().join(format!("petrovichctl-size-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.pcm"), vec![0u8; 3 * 1024]).unwrap();
        std::fs::write(dir.join("sub/b.pcm"), vec![0u8; 5 * 1024]).unwrap();
        assert_eq!(dir_size_kb(&dir), 3);
        assert_eq!(dir_size_kb(&dir.join("missing")), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

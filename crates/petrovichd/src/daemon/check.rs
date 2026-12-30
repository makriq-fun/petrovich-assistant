//! `petrovichd --check-config`: проверка конфигурации и файлов без запуска
//! аудио и сети.

use anyhow::bail;
use petrovich_audio::spotter::CommandSpotter;
use petrovich_core::memory::Memory;
use petrovich_core::profile::HardwareProfile;

use super::settings::load_settings;
use super::*;

/// Проверка конфигурации без запуска аудио и сети.
pub fn check(loaded: &LoadedConfig) -> Result<()> {
    let mut effective = loaded.config.clone();
    load_settings(&mut effective)?;
    crate::routines::Routines::open(effective.daemon.state_dir.join("routines.json"))?;
    let cfg = &effective;
    cfg.validate().map_err(|e| anyhow::anyhow!("{e}"))?;
    let (_, errors) = petrovich_tools::plugins::Plugins::load(&cfg.plugins);
    if !errors.is_empty() {
        bail!("плагины: {}", errors.join(", "));
    }
    let profile: &'static HardwareProfile = petrovich_core::profile::resolve(&cfg.hardware.model)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("модель: {} ({})", profile.model_name, profile.codename);
    if cfg.wakeword.enabled {
        check_file(&cfg.wakeword.model, "модель активации")?;
        if cfg.wakeword.model.extension().and_then(|e| e.to_str()) == Some("tflite") {
            check_file(&cfg.wakeword.assets, "feature-backbone")?;
            petrovich_wakeword::TfliteHead::load(&cfg.wakeword.model)
                .map_err(|e| anyhow::anyhow!("модель активации: {e:#}"))?;
            let assets = std::fs::read(&cfg.wakeword.assets)
                .map_err(|e| anyhow::anyhow!("{}: {e}", cfg.wakeword.assets.display()))?;
            let tensors = petrovich_wakeword::tensors::read(&assets)
                .map_err(|e| anyhow::anyhow!("backbone: {e:#}"))?;
            if !tensors.contains_key("mel.filters") {
                bail!("в backbone нет mel.filters");
            }
            println!(
                "активация: openWakeWord «{}» ({})",
                cfg.wakeword
                    .model
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("wakeword"),
                cfg.wakeword.model.display()
            );
        } else if petrovich_wakeword::micro::is_micro_manifest(&cfg.wakeword.model) {
            let manifest = std::fs::read_to_string(&cfg.wakeword.model)
                .map_err(|e| anyhow::anyhow!("{}: {e}", cfg.wakeword.model.display()))?;
            let v: serde_json::Value = serde_json::from_str(&manifest)
                .map_err(|e| anyhow::anyhow!("манифест microWakeWord: {e}"))?;
            let tflite = v
                .get("model")
                .and_then(|m| m.as_str())
                .ok_or_else(|| anyhow::anyhow!("в манифесте нет model"))?;
            let path = cfg
                .wakeword
                .model
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .join(tflite);
            check_file(&path, "TFLite-модель")?;
            println!(
                "активация: microWakeWord «{}» ({})",
                v.get("wake_word").and_then(|w| w.as_str()).unwrap_or("?"),
                cfg.wakeword.model.display()
            );
        } else {
            check_file(&cfg.wakeword.assets, "feature-backbone")?;
            petrovich_wakeword::WakeModel::load(&cfg.wakeword.model)
                .map_err(|e| anyhow::anyhow!("модель активации: {e:#}"))?;
            let assets = std::fs::read(&cfg.wakeword.assets)
                .map_err(|e| anyhow::anyhow!("{}: {e}", cfg.wakeword.assets.display()))?;
            let tensors = petrovich_wakeword::tensors::read(&assets)
                .map_err(|e| anyhow::anyhow!("backbone: {e:#}"))?;
            if !tensors.contains_key("mel.filters") {
                bail!("в backbone нет mel.filters");
            }
            println!("активация: {}", cfg.wakeword.model.display());
        }
    }
    if cfg.memory.enabled {
        let path = cfg.memory_path();
        let memory = Memory::load(
            &path,
            cfg.memory.max_entries,
            cfg.memory.max_chars,
            cfg.memory.prompt_chars,
        );
        println!("память: {} фактов ({})", memory.len(), path.display());
    } else {
        println!("память: выключена");
    }
    println!(
        "провайдеры: STT {:?}, LLM {}, TTS {:?}",
        cfg.stt.provider, cfg.llm.model, cfg.tts.provider
    );
    let mut key_envs: Vec<&str> = Vec::new();
    for env in std::iter::once(cfg.stt.api_key_env.as_str())
        .chain(cfg.stt.api_key_envs.iter().map(String::as_str))
        .chain(std::iter::once(cfg.llm.api_key_env.as_str()))
        .chain(cfg.llm.api_key_envs.iter().map(String::as_str))
        .chain(cfg.llm.fallbacks.iter().flat_map(|fb| {
            std::iter::once(fb.api_key_env.as_str())
                .chain(fb.api_key_envs.iter().map(String::as_str))
        }))
        .chain(std::iter::once(cfg.tts.api_key_env.as_str()))
        .chain(cfg.tts.api_key_envs.iter().map(String::as_str))
        .chain(cfg.tts.fallback.iter().flat_map(|fb| {
            std::iter::once(fb.api_key_env.as_str())
                .chain(fb.api_key_envs.iter().map(String::as_str))
        }))
        .chain(std::iter::once(cfg.tools.web.search_api_key_env.as_str()))
        .chain(cfg.tools.web.search_api_key_envs.iter().map(String::as_str))
    {
        let env = env.trim();
        if !env.is_empty() && !key_envs.contains(&env) {
            key_envs.push(env);
        }
    }
    for env in key_envs {
        if loaded.secrets.get(env).is_none() {
            println!("секрет {env}: не задан (может быть не нужен локальному сервису)");
        } else {
            println!("секрет {env}: задан");
        }
    }
    if cfg.audio.vqe != petrovich_core::config::VqeMode::Off {
        match petrovich_audio::vqe::available() {
            Ok(()) => println!("VQE прошивки: доступен"),
            Err(e) => println!("VQE прошивки: недоступен ({e}); будет собственный DSP"),
        }
    }
    if cfg.commands.enabled {
        check_file(&cfg.commands.model, "модель быстрых команд")?;
        CommandSpotter::open(&cfg.commands.model)
            .map_err(|e| anyhow::anyhow!("быстрые команды: {e:#}"))?;
        println!("быстрые команды: {}", cfg.commands.model.display());
    }
    println!("отключённые инструменты: {:?}", cfg.tools.disabled);
    let agents_map = cfg.agents.effective_entries();
    let agent_summary: Vec<String> = agents_map
        .iter()
        .filter(|(_, a)| a.enabled)
        .map(|(id, a)| format!("{id} ({})", a.kind.as_str()))
        .collect();
    println!(
        "агенты (по умолчанию {}): {}",
        cfg.agents.default,
        agent_summary.join(", ")
    );
    if cfg.mcp.server.enabled {
        let addr: std::net::SocketAddr = cfg
            .mcp
            .server
            .bind
            .trim()
            .parse()
            .map_err(|e| anyhow::anyhow!("mcp.server.bind='{}': неверный адрес ({e})", cfg.mcp.server.bind))?;
        if !addr.ip().is_loopback() {
            let env_name = cfg.mcp.server.token_env.trim();
            if env_name.is_empty() {
                bail!("mcp.server.bind={addr} слушает внешний интерфейс, но mcp.server.token_env пуст");
            }
            if loaded
                .secrets
                .get(env_name)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .is_none()
            {
                bail!("mcp.server.bind={addr} слушает внешний интерфейс, но секрет {env_name} не задан в secrets.env");
            }
        }
    }
    println!(
        "MCP: сервер={}, клиентов={}",
        if cfg.mcp.server.enabled {
            cfg.mcp.server.bind.as_str()
        } else {
            "выключен"
        },
        cfg.mcp.clients.values().filter(|c| c.enabled).count()
    );
    if cfg.tools.weather.latitude.is_some() && cfg.tools.weather.longitude.is_some() {
        println!("погода: включена");
    }
    println!("конфигурация корректна: {}", loaded.path.display());
    Ok(())
}

fn check_file(path: &std::path::Path, what: &str) -> Result<()> {
    if !path.exists() {
        bail!("{what} не найден: {}", path.display());
    }
    Ok(())
}

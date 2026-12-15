//! Сценарии компилируются при создании. В фоне нет LLM и произвольных команд.
use crate::local_intent::{normalize_phrase, parse_duration, parse_ru_number, parse_simple_power};
use anyhow::{bail, ensure, Context, Result};
use chrono::{Local, Timelike};
use petrovich_tools::ToolContext;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::{mpsc, Mutex};

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
enum Trigger {
    Once(i64),
    Daily(u32),
    Phrase(String),
    Computer,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
enum Step {
    Say(String),
    Weather,
    Power(String, bool),
    Pause,
    Shutdown,
    Tool {
        tool: String,
        #[serde(default = "default_tool_args")]
        args: serde_json::Value,
    },
    Wait {
        seconds: f64,
    },
}

fn default_tool_args() -> serde_json::Value {
    json!({})
}
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Rule {
    pub id: u64,
    pub text: String,
    trigger: Trigger,
    steps: Vec<Step>,
    last_day: Option<String>,
}
fn clock(s: &str) -> Option<(u32, &str)> {
    let (h, rest) = s.split_once(' ')?;
    let mut hour = u32::try_from(parse_ru_number(h)?).ok()?;
    if hour > 23 || h.len() > 12 {
        return None;
    }
    let mut minute = 0;
    let mut tail = rest;
    if let Some((m, next)) = rest.split_once(' ') {
        if m.len() == 2 && m.bytes().all(|b| b.is_ascii_digit()) {
            minute = m.parse().ok()?;
            if minute > 59 {
                return None;
            }
            tail = next;
        } else if m == "вечера" {
            hour = hour % 12 + 12;
            tail = next
        } else if m == "утра" || m == "часов" {
            tail = next
        }
    }
    Some((hour * 60 + minute, tail))
}
fn parse(text: &str, now: i64) -> Result<Rule> {
    ensure!(text.len() <= 1024, "слишком длинный сценарий");
    let norm = normalize_phrase(text);
    let mut rule = Rule {
        id: 0,
        text: text.trim().into(),
        trigger: Trigger::Computer,
        steps: vec![],
        last_day: None,
    };
    if let Some(when) = norm.strip_prefix("напомни через ") {
        let mut words = when.split_whitespace();
        let first = words.next().context("укажите срок")?;
        let (seconds, what) = if first == "неделю" {
            (604800, when.trim_start_matches("неделю ").trim())
        } else if first == "день" {
            (86400, when.trim_start_matches("день ").trim())
        } else {
            when.match_indices(' ')
                .find_map(|(i, _)| {
                    let duration = &when[..i];
                    let secs = parse_duration(duration).or_else(|| {
                        let (n, u) = duration.rsplit_once(' ')?;
                        let days = match u {
                            "дня" | "дней" | "день" => 1,
                            "недели" | "недель" | "неделю" => 7,
                            _ => return None,
                        };
                        Some(parse_ru_number(n)?.min(366) * days * 86400)
                    })?;
                    Some((secs, &when[i + 1..]))
                })
                .context("укажите срок и текст напоминания")?
        };
        ensure!(
            !what.is_empty() && what != when && (1..=365 * 86400).contains(&seconds),
            "укажите срок до года и текст"
        );
        rule.trigger = Trigger::Once(now + seconds as i64);
        rule.steps.push(Step::Say(format!("Напоминаю. {what}.")));
        return Ok(rule);
    }
    let body = if let Some(rest) = norm
        .strip_prefix("каждое утро в ")
        .or_else(|| norm.strip_prefix("каждый день в "))
    {
        let (time, body) = clock(rest).context("укажите время, например 08:30")?;
        rule.trigger = Trigger::Daily(time);
        body
    } else if let Some(body) = norm
        .strip_prefix("когда включу компьютер ")
        .or_else(|| norm.strip_prefix("когда включу пк "))
    {
        body
    } else if let Some(rest) = norm.strip_prefix("когда скажу ") {
        let (i, _) = rest
            .match_indices(' ')
            .find(|(i, _)| {
                ["включи ", "выключи ", "погаси ", "скажи ", "расскажи "]
                    .iter()
                    .any(|p| rest[i + 1..].starts_with(p))
            })
            .context("после фразы укажите действие")?;
        let key = &rest[..i];
        ensure!(
            !["стоп", "отмена", "пауза", "повтори"].contains(&key),
            "зарезервированная фраза"
        );
        rule.trigger = Trigger::Phrase(key.into());
        &rest[i + 1..]
    } else {
        bail!("нужно расписание, условие или напоминание")
    };
    let mut off = false;
    let parts = body.replace("свет музыку", "свет и музыку");
    for part in parts.split(" и ") {
        let cmd = if off && matches!(part, "музыку" | "компьютер" | "свет" | "лампу")
        {
            format!("выключи {part}")
        } else {
            part.into()
        };
        off = cmd.starts_with("выключи ");
        let step = match cmd.as_str() {
            "расскажи погоду" | "рассказывай погоду" | "скажи погоду" | "погода" => {
                Step::Weather
            }
            "выключи музыку" => Step::Pause,
            "выключи компьютер" if matches!(rule.trigger, Trigger::Phrase(_)) => {
                Step::Shutdown
            }
            s if s.starts_with("скажи ") => Step::Say(s.trim_start_matches("скажи ").into()),
            _ => {
                let (power, Some(target)) =
                    parse_simple_power(&cmd).context("неизвестное действие сценария")?
                else {
                    bail!("укажите устройство")
                };
                Step::Power(target, power)
            }
        };
        rule.steps.push(step);
    }
    ensure!(rule.steps.len() <= 8, "не более восьми действий");
    Ok(rule)
}

impl Rule {
    async fn run(&self, tools: &ToolContext) -> String {
        let mut out = vec![];
        for (i, step) in self.steps.iter().enumerate() {
            let (name, args) = match step {
                Step::Say(s) => {
                    out.push(s.clone());
                    continue;
                }
                Step::Wait { seconds } => {
                    let s = seconds.clamp(0.1, 300.0);
                    tokio::time::sleep(Duration::from_secs_f64(s)).await;
                    continue;
                }
                Step::Weather => ("weather", json!({})),
                Step::Power(t, p) => ("smart_home", json!({"action":"set","target":t,"power":p})),
                Step::Pause => ("music", json!({"action":"pause"})),
                Step::Shutdown => ("computer", json!({"action":"power_off"})),
                Step::Tool { tool, args } => (tool.as_str(), args.clone()),
            };
            match tools.execute(name, &args.to_string()).await {
                Ok(r)
                    if name == "weather"
                        || (name == "smart_home"
                            && (!r.content.starts_with("Готово.")
                                || r.content.contains("Не удалось"))) =>
                {
                    out.push(r.content)
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!("сценарий {}: {e}", self.id);
                    out.push(format!("Не удалось выполнить действие номер {}.", i + 1))
                }
            }
        }
        if out.is_empty() {
            "Готово.".into()
        } else {
            out.join(" ")
        }
    }
}

#[derive(Clone, Default)]
pub struct Routines {
    path: Option<PathBuf>,
    rules: Arc<Mutex<Vec<Rule>>>,
}
impl Routines {
    pub fn open(path: PathBuf) -> Result<Self> {
        let rules = match std::fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            path: Some(path),
            rules: Arc::new(Mutex::new(rules)),
        })
    }
    pub async fn list(&self) -> Vec<Rule> {
        self.rules.lock().await.clone()
    }
    fn commit(&self, rules: &mut Vec<Rule>, next: Vec<Rule>) -> Result<()> {
        if let Some(path) = &self.path {
            petrovich_core::jsonfile::write_atomic(path, &next)?;
        }
        *rules = next;
        Ok(())
    }
    pub async fn edit(&self, id: Option<u64>, text: Option<&str>) -> Result<String> {
        let mut rules = self.rules.lock().await;
        let mut next = rules.clone();
        if let Some(id) = id {
            next.retain(|r| r.id != id);
            ensure!(next.len() != rules.len(), "сценарий не найден");
        }
        let message = if let Some(text) = text {
            let mut rule = parse(text, Local::now().timestamp())?;
            if let Some(previous) = rules
                .iter()
                .find(|r| Some(r.id) == id && r.trigger == rule.trigger)
            {
                rule.last_day.clone_from(&previous.last_day);
            }
            ensure!(next.len() < 64, "лимит 64 сценария");
            ensure!(
                !next.iter().any(|r| r.text == rule.text
                    || matches!(rule.trigger, Trigger::Phrase(_)) && r.trigger == rule.trigger),
                "сценарий уже есть"
            );
            rule.id = id.unwrap_or_else(|| rules.iter().map(|r| r.id).max().unwrap_or(0) + 1);
            let message = format!("Сохранил сценарий номер {}.", rule.id);
            next.push(rule);
            message
        } else {
            ensure!(id.is_some(), "укажите номер");
            "Удалил.".into()
        };
        self.commit(&mut rules, next)?;
        Ok(message)
    }
    pub async fn voice(&self, text: &str, tools: &ToolContext) -> Option<String> {
        let n = normalize_phrase(text);
        if [
            "напомни через ",
            "каждый день в ",
            "каждое утро в ",
            "когда включу компьютер ",
            "когда включу пк ",
            "когда скажу ",
        ]
        .iter()
        .any(|p| n.starts_with(p))
        {
            // Простой быстрый разбор работает для базовых команд; сложные
            // сценарии (плагины, цвета, паузы, несколько устройств) отдаём в LLM.
            if tools.has_plugins() {
                let rule = parse(text, Local::now().timestamp()).ok()?;
                if rule.steps.iter().any(|step| matches!(step, Step::Power(target, _) if !tools.smart_home().is_some_and(|home| home.can_resolve_single(target)))) {
                    return None;
                }
            }
            if let Ok(msg) = self.edit(None, Some(text)).await {
                return Some(msg);
            }
            return None;
        }
        if let Some(id) = n.strip_prefix("удали сценарий ").and_then(parse_ru_number) {
            return Some(
                self.edit(Some(id), None)
                    .await
                    .unwrap_or_else(|e| e.to_string()),
            );
        }
        let rule = self
            .rules
            .lock()
            .await
            .iter()
            .find(|r| matches!(&r.trigger, Trigger::Phrase(s) if *s == n))
            .cloned()?;
        Some(rule.run(tools).await)
    }

    pub async fn add_structured(
        &self,
        spec: serde_json::Value,
        tools: &ToolContext,
    ) -> Result<String> {
        let trigger_obj = spec
            .get("trigger")
            .and_then(|v| v.as_object())
            .context("routine: нужен trigger")?;
        let ttype = trigger_obj
            .get("type")
            .and_then(|v| v.as_str())
            .context("routine: нужен trigger.type")?;
        let (trigger, default_label) = match ttype {
            "phrase" => {
                let raw = trigger_obj
                    .get("phrase")
                    .and_then(|v| v.as_str())
                    .context("routine: для trigger=phrase нужна phrase")?;
                let key = normalize_phrase(raw);
                ensure!(
                    !key.is_empty()
                        && !["стоп", "отмена", "пауза", "повтори"].contains(&key.as_str()),
                    "routine: недопустимая фраза активации"
                );
                (Trigger::Phrase(key.clone()), format!("Фраза «{key}»"))
            }
            "daily" => {
                let raw = trigger_obj
                    .get("time")
                    .and_then(|v| v.as_str())
                    .context("routine: для trigger=daily нужно time (HH:MM)")?;
                let t = chrono::NaiveTime::parse_from_str(raw.trim(), "%H:%M")
                    .map_err(|_| anyhow::anyhow!("routine: time должен быть HH:MM"))?;
                let minutes = t.hour() * 60 + t.minute();
                (
                    Trigger::Daily(minutes),
                    format!("Каждый день в {:02}:{:02}", t.hour(), t.minute()),
                )
            }
            "once" => {
                let delay_s = trigger_obj
                    .get("delay_s")
                    .and_then(|v| v.as_u64())
                    .context("routine: для trigger=once нужен delay_s")?;
                ensure!(
                    (1..=365 * 86_400).contains(&delay_s),
                    "routine: delay_s вне 1..31536000"
                );
                (
                    Trigger::Once(Local::now().timestamp() + delay_s as i64),
                    format!("Через {delay_s} с"),
                )
            }
            "computer" => (Trigger::Computer, "При включении ПК".to_owned()),
            other => bail!("routine: неизвестный trigger.type {other}"),
        };

        let raw_steps = spec
            .get("steps")
            .and_then(|v| v.as_array())
            .context("routine: нужен непустой массив steps")?;
        ensure!(
            !raw_steps.is_empty() && raw_steps.len() <= 20,
            "routine: укажите от 1 до 20 шагов"
        );
        let mut steps = Vec::with_capacity(raw_steps.len());
        for (i, item) in raw_steps.iter().enumerate() {
            let obj = item
                .as_object()
                .with_context(|| format!("routine: шаг {} должен быть объектом", i + 1))?;
            ensure!(
                ["tool", "say", "wait_s"]
                    .iter()
                    .filter(|key| obj.contains_key(**key))
                    .count()
                    == 1,
                "routine: шаг {} должен содержать одно действие",
                i + 1
            );
            if let Some(wait_s) = obj.get("wait_s").and_then(|v| v.as_f64()) {
                ensure!(
                    wait_s.is_finite() && (0.1..=300.0).contains(&wait_s),
                    "routine: шаг {}: wait_s вне 0.1..300",
                    i + 1
                );
                steps.push(Step::Wait { seconds: wait_s });
                continue;
            }
            if let Some(say) = obj
                .get("say")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                steps.push(Step::Say(say.chars().take(400).collect()));
                continue;
            }
            let tool = obj
                .get("tool")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .with_context(|| {
                    format!(
                        "routine: шаг {} должен содержать tool, wait_s или say",
                        i + 1
                    )
                })?;
            ensure!(
                !matches!(tool, "routine" | "reset_dialog" | "stop" | "not_for_me"),
                "routine: инструмент {tool} нельзя вызывать из сценария"
            );
            ensure!(
                tools.is_tool_enabled(tool),
                "routine: инструмент {tool} недоступен или отключён"
            );
            let args = obj.get("args").cloned().unwrap_or_else(|| json!({}));
            ensure!(
                args.is_object(),
                "routine: шаг {}: args должен быть JSON-объектом",
                i + 1
            );
            steps.push(Step::Tool {
                tool: tool.to_owned(),
                args,
            });
        }

        let name = spec
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(120).collect::<String>())
            .unwrap_or(default_label);

        let mut rules = self.rules.lock().await;
        let mut next = rules.clone();
        ensure!(next.len() < 64, "лимит 64 сценария");
        if matches!(trigger, Trigger::Phrase(_)) {
            next.retain(|r| r.trigger != trigger);
        }
        let id = rules.iter().map(|r| r.id).max().unwrap_or(0) + 1;
        next.push(Rule {
            id,
            text: name.clone(),
            trigger,
            steps,
            last_day: None,
        });
        self.commit(&mut rules, next)?;
        Ok(format!("Сохранил сценарий «{name}» (id {id})."))
    }

    pub async fn run_by_id(&self, id: u64, tools: &ToolContext) -> Result<String> {
        let rule = self
            .rules
            .lock()
            .await
            .iter()
            .find(|r| r.id == id)
            .cloned()
            .with_context(|| format!("сценарий {id} не найден"))?;
        Ok(rule.run(tools).await)
    }

    pub fn into_tool(self, tools: ToolContext) -> Arc<dyn petrovich_core::ports::RoutineControl> {
        Arc::new(RoutineToolAdapter {
            routines: self,
            tools,
        })
    }
    async fn due(&self, now: chrono::DateTime<Local>, online: bool) -> Result<Vec<Rule>> {
        let mut rules = self.rules.lock().await;
        if rules.is_empty() {
            return Ok(vec![]);
        }
        let day = now.date_naive().to_string();
        let minute = now.hour() * 60 + now.minute();
        if !rules.iter().any(|r| match r.trigger {
            Trigger::Once(at) => now.timestamp() >= at,
            Trigger::Daily(t) => minute == t && r.last_day.as_ref() != Some(&day),
            Trigger::Computer => online,
            Trigger::Phrase(_) => false,
        }) {
            return Ok(vec![]);
        }
        let mut next = rules.clone();
        let mut ready = vec![];
        next.retain_mut(|r| {
            match r.trigger {
                Trigger::Once(at) if now.timestamp() >= at => {
                    ready.push(r.clone());
                    return false;
                }
                Trigger::Daily(t)
                    if now.hour() * 60 + now.minute() == t && r.last_day.as_ref() != Some(&day) =>
                {
                    r.last_day = Some(day.clone());
                    ready.push(r.clone())
                }
                Trigger::Computer if online => ready.push(r.clone()),
                _ => {}
            }
            true
        });
        if ready.iter().any(|r| r.trigger != Trigger::Computer) {
            self.commit(&mut rules, next)?
        }
        Ok(ready)
    }
    pub fn spawn(&self, tools: ToolContext) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel(16);
        let routines = self.clone();
        let (ready_tx, mut ready_rx) = mpsc::channel::<Rule>(64);
        let (online_tx, mut online_rx) = mpsc::channel(1);
        let pc_tools = tools.clone();
        let pc_rules = self.clone();
        // Медленный SSH-запрос не должен задерживать напоминания.
        tokio::spawn(async move {
            let mut offline = 0;
            while !online_tx.is_closed() {
                if pc_tools.is_tool_enabled("computer")
                    && pc_rules
                        .rules
                        .lock()
                        .await
                        .iter()
                        .any(|r| r.trigger == Trigger::Computer)
                {
                    if pc_tools
                        .execute("computer", r#"{"action":"status"}"#)
                        .await
                        .is_ok()
                    {
                        if offline >= 2 {
                            let _ = online_tx.try_send(());
                        }
                        offline = 0;
                    } else {
                        offline = (offline + 1).min(2)
                    }
                } else {
                    offline = 0
                }
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        });
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                let online = tokio::select! {
                    _=tick.tick()=>false,
                    Some(())=online_rx.recv()=>true,
                    _=ready_tx.closed()=>return,
                };
                match routines.due(Local::now(), online).await {
                    Ok(ready) => {
                        for r in ready {
                            if ready_tx.send(r).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(e) => tracing::warn!("расписание: {e}"),
                }
            }
        });
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(r)=ready_rx.recv()=>{
                        let text=r.run(&tools).await;
                        if tx.send(text).await.is_err(){return}
                    }
                    _=tx.closed()=>return,
                }
            }
        });
        rx
    }
}

struct RoutineToolAdapter {
    routines: Routines,
    tools: ToolContext,
}

#[async_trait::async_trait]
impl petrovich_core::ports::RoutineControl for RoutineToolAdapter {
    async fn list(&self) -> petrovich_core::Result<String> {
        let all = self.routines.list().await;
        if all.is_empty() {
            return Ok("Сценариев нет.".into());
        }
        let mut out = String::new();
        for r in all {
            out.push_str(&format!(
                "id {}: {} (шагов: {})\n",
                r.id,
                r.text,
                r.steps.len()
            ));
        }
        Ok(out.trim_end().to_owned())
    }

    async fn add(&self, spec: serde_json::Value) -> petrovich_core::Result<String> {
        self.routines
            .add_structured(spec, &self.tools)
            .await
            .map_err(|e| petrovich_core::Error::External(format!("{e:#}")))
    }

    async fn delete(&self, id: u64) -> petrovich_core::Result<String> {
        self.routines
            .edit(Some(id), None)
            .await
            .map_err(|e| petrovich_core::Error::External(format!("{e:#}")))
    }

    async fn run(&self, id: u64) -> petrovich_core::Result<String> {
        self.routines
            .run_by_id(id, &self.tools)
            .await
            .map_err(|e| petrovich_core::Error::External(format!("{e:#}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn structured_rule_persists_and_checks_plugin_availability() {
        let mut tools = crate::turn::integration_tests::ctx("http://localhost".into()).tools;
        let mut cfg = petrovich_core::config::PluginsConfig {
            dir: std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../docs/examples/plugins"),
            enabled: vec!["hello".into()],
            config: Default::default(),
        };
        tools.reload_plugins(&cfg).unwrap();
        let path = std::env::temp_dir().join(format!(
            "structured-{}-{}.json",
            std::process::id(),
            Local::now().timestamp_micros()
        ));
        let rules = Routines::open(path.clone()).unwrap();
        let spec = json!({"trigger":{"type":"phrase","phrase":"проверка"},"steps":[
            {"tool":"hello","args":{"language":"ru"}},{"wait_s":0.1},{"say":"Конец"}
        ]});
        assert!(rules
            .voice("Когда скажу вечер, включи ленту", &tools)
            .await
            .is_none());
        assert!(rules.list().await.is_empty());
        rules.add_structured(spec.clone(), &tools).await.unwrap();
        let restored = Routines::open(path.clone()).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            restored.voice("Проверка", &tools).await.as_deref(),
            Some("Конец")
        );
        cfg.enabled.clear();
        tools.reload_plugins(&cfg).unwrap();
        assert!(restored.add_structured(spec, &tools).await.is_err());
        assert!(restored
            .run_by_id(1, &tools)
            .await
            .unwrap()
            .contains("Не удалось"));
    }

    #[test]
    fn supported_phrases_and_restrictions() {
        let r = parse("Когда скажу «я спать», выключи свет, музыку и компьютер", 0).unwrap();
        assert_eq!(r.trigger, Trigger::Phrase("я спать".into()));
        assert!(matches!(
            r.steps.as_slice(),
            [Step::Power(_, false), Step::Pause, Step::Shutdown]
        ));
        let r = parse("Когда включу компьютер, включи настольную лампу", 0).unwrap();
        assert_eq!(r.trigger, Trigger::Computer);
        assert!(matches!(r.steps.as_slice(), [Step::Power(_, true)]));
        assert_eq!(
            parse("Каждое утро в восемь рассказывай погоду", 0)
                .unwrap()
                .trigger,
            Trigger::Daily(480)
        );
        assert_eq!(
            parse("Напомни через неделю поменять фильтр", 42)
                .unwrap()
                .trigger,
            Trigger::Once(604842)
        );
        assert_eq!(
            parse("Каждый день в 08:30 скажи доброе утро", 0)
                .unwrap()
                .trigger,
            Trigger::Daily(510)
        );
        for text in [
            "Каждый день в 25:05 скажи привет",
            "Напомни через неделю",
            "Каждый день в 8 выключи компьютер",
            "Когда скажу стоп выключи свет",
            "Когда скажу привет выполни код",
        ] {
            assert!(parse(text, 0).is_err(), "{text}")
        }
    }
    #[tokio::test]
    async fn restore_edit_and_fire_once() {
        let path = std::env::temp_dir().join(format!(
            "routines-{}-{}.json",
            std::process::id(),
            Local::now().timestamp_micros()
        ));
        let rules = Routines::open(path.clone()).unwrap();
        let now = Local::now();
        let daily = format!("Каждый день в {} скажи привет", now.format("%H:%M"));
        rules.edit(None, Some(&daily)).await.unwrap();
        rules
            .edit(None, Some("Напомни через день тест"))
            .await
            .unwrap();
        assert!(rules.edit(Some(2), Some("неизвестно")).await.is_err());
        assert_eq!(rules.due(now, false).await.unwrap().len(), 1);
        let rules = Routines::open(path.clone()).unwrap();
        assert!(rules.due(now, false).await.unwrap().is_empty());
        rules.edit(Some(1), None).await.unwrap();
        let later = now + chrono::Duration::days(2);
        assert_eq!(rules.due(later, false).await.unwrap().len(), 1);
        assert!(Routines::open(path.clone())
            .unwrap()
            .list()
            .await
            .is_empty());
        std::fs::remove_file(path).unwrap();
    }
}

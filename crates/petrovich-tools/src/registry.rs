//! Реестр инструментов: единая точка проверки разрешений, тайм-аутов и
//! выполнения. LLM не получает доступ к оболочке напрямую.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use chrono::{Datelike, Local, NaiveTime, Timelike};
use petrovich_core::chat::ToolDefinition;
use petrovich_core::config::ToolsConfig;
use petrovich_core::events::{Emotion, UiEvent};
use petrovich_core::memory::SharedMemory;
use petrovich_core::ports::{
    Chime, ChimeSound, MusicControl, RoutineControl, VolumeControl, YouTubeControl,
};
use serde_json::{json, Value};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::bluetooth::{Bluetooth, BluetoothAction};
use crate::nightscout::Nightscout;
use crate::plugins::{PluginRuntime, Plugins};
use crate::scheduler::{ScheduledStep, Scheduler};
use crate::smart_home::SmartHome;
use crate::timers::{AlarmManager, TimerManager};
use crate::weather::Weather;
use crate::web::Web;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlAction {
    StopSpeaking,
    /// Естественное завершение разговора (прощание/благодарность): тихо вернуться в Idle.
    EndDialog,
    ResetDialog,
    /// Повторить последний ответ без обращения к LLM.
    RepeatLast,
}

#[derive(Debug)]
pub struct ToolResult {
    pub content: String,
    pub control: Option<ControlAction>,
}

impl ToolResult {
    fn text(s: impl Into<String>) -> Self {
        Self {
            content: s.into(),
            control: None,
        }
    }
}

#[derive(Clone)]
pub struct ToolContext {
    volume: Arc<dyn VolumeControl>,
    music: Option<Arc<dyn MusicControl>>,
    youtube: Option<Arc<dyn YouTubeControl>>,
    routines: Option<Arc<dyn RoutineControl>>,
    timers: TimerManager,
    alarms: AlarmManager,
    scheduler: Scheduler,
    web: Web,
    weather: Option<Weather>,
    nightscout: Option<Nightscout>,
    bluetooth: Bluetooth,
    smart_home: Option<Arc<SmartHome>>,
    memory: Option<SharedMemory>,
    chime: Arc<dyn Chime>,
    ui: mpsc::UnboundedSender<UiEvent>,
    cfg: ToolsConfig,
    turn_plugins: Option<Arc<Plugins>>,
    plugins: tokio::sync::watch::Sender<Arc<Plugins>>,
    volume_step: i32,
    volume_chimes: bool,
}

impl ToolContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        volume: Arc<dyn VolumeControl>,
        music: Option<Arc<dyn MusicControl>>,
        timers: TimerManager,
        alarms: AlarmManager,
        web: Web,
        chime: Arc<dyn Chime>,
        ui: mpsc::UnboundedSender<UiEvent>,
        cfg: ToolsConfig,
        volume_step: i32,
    ) -> Self {
        Self {
            turn_plugins: None,
            plugins: tokio::sync::watch::channel(Arc::default()).0,
            volume,
            music,
            youtube: None,
            routines: None,
            timers,
            alarms,
            scheduler: Scheduler::default(),
            web,
            weather: None,
            nightscout: None,
            bluetooth: Bluetooth::default(),
            smart_home: None,
            memory: None,
            chime,
            ui,
            cfg,
            volume_step: volume_step.clamp(1, 50),
            volume_chimes: true,
        }
    }

    pub fn with_scheduler(mut self, scheduler: Scheduler) -> Self {
        self.scheduler = scheduler;
        self
    }

    pub fn with_routines(mut self, routines: Arc<dyn RoutineControl>) -> Self {
        self.routines = Some(routines);
        self
    }

    pub fn scheduler(&self) -> &Scheduler {
        &self.scheduler
    }

    pub fn with_weather(mut self, weather: Weather) -> Self {
        self.weather = Some(weather);
        self
    }

    pub fn with_nightscout(mut self, nightscout: Nightscout) -> Self {
        self.nightscout = Some(nightscout);
        self
    }

    /// Подменяет программу BlueZ: нужно для тестов и нестандартной прошивки.
    pub fn with_bluetooth(mut self, bluetooth: Bluetooth) -> Self {
        self.bluetooth = bluetooth;
        self
    }

    pub fn with_smart_home(mut self, smart_home: Arc<SmartHome>) -> Self {
        if let Some(memory) = &self.memory {
            smart_home.attach_memory(memory.clone());
        }
        self.smart_home = Some(smart_home);
        self
    }

    pub fn with_youtube(mut self, youtube: Arc<dyn YouTubeControl>) -> Self {
        self.youtube = Some(youtube);
        self
    }

    /// Заменяет музыкальный backend (например, встроенным Spotify).
    pub fn with_music(mut self, music: Arc<dyn MusicControl>) -> Self {
        self.music = Some(music);
        self
    }

    pub fn with_memory(mut self, memory: SharedMemory) -> Self {
        if let Some(smart_home) = &self.smart_home {
            smart_home.attach_memory(memory.clone());
        }
        self.memory = Some(memory);
        self
    }

    pub fn smart_home(&self) -> Option<&Arc<SmartHome>> {
        self.smart_home.as_ref()
    }

    pub fn timer_manager(&self) -> &TimerManager {
        &self.timers
    }

    pub fn alarm_manager(&self) -> &AlarmManager {
        &self.alarms
    }

    pub fn media_active(&self, tool: &str) -> Option<bool> {
        match tool {
            "music" => self.music.as_ref()?.is_playing().ok(),
            "youtube" => Some(self.youtube.as_ref()?.is_playing()),
            _ => None,
        }
    }

    pub fn volume(&self) -> &Arc<dyn VolumeControl> {
        &self.volume
    }

    pub fn memory(&self) -> Option<&SharedMemory> {
        self.memory.as_ref()
    }

    pub fn is_tool_enabled(&self, name: &str) -> bool {
        self.is_plugin(name)
            || (Self::BUILTINS.contains(&name) && self.enabled(name) && self.available(name))
    }

    /// Переключение источника. Spotify и YouTube не должны звучать
    /// одновременно: в микрофон попадают оба, STT слышит кашу, а экран
    /// прыгает между двумя позициями.
    fn switch_to_music(&self) {
        if let Some(yt) = &self.youtube {
            if yt.is_playing() {
                let _ = yt.stop();
            }
        }
    }

    fn switch_to_video(&self) {
        if let Some(music) = &self.music {
            if music.is_playing().unwrap_or(false) {
                let _ = music.pause();
            }
        }
    }

    pub fn with_volume_chimes(mut self, enabled: bool) -> Self {
        self.volume_chimes = enabled;
        self
    }

    pub fn with_chime(mut self, chime: Arc<dyn Chime>) -> Self {
        self.chime = chime;
        self
    }

    fn plugin_set(&self) -> Arc<Plugins> {
        self.turn_plugins
            .clone()
            .unwrap_or_else(|| self.plugins.borrow().clone())
    }

    /// Схемы и обработчики фиксируются на время одного диалога с моделью.
    pub fn for_turn(&self) -> Self {
        Self {
            turn_plugins: Some(self.plugin_set()),
            ..self.clone()
        }
    }

    pub fn for_background(&self) -> Self {
        Self {
            turn_plugins: None,
            ..self.clone()
        }
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        Self::BUILTINS
            .iter()
            .filter_map(|n| self.definition(n))
            .chain(self.plugin_set().definitions())
            .collect()
    }

    pub fn is_plugin(&self, name: &str) -> bool {
        self.plugin_set().contains(name)
    }

    pub fn is_untrusted_plugin(&self, name: &str) -> bool {
        self.plugin_set().is_untrusted(name)
    }

    pub fn has_plugins(&self) -> bool {
        self.plugin_set().tool_count() > 0
    }

    pub fn plugin_prompts(&self) -> Option<String> {
        self.plugin_set().prompt_fragment()
    }

    /// Перезагрузка плагинов без рантайма (для тестов и простой диагностики).
    pub fn reload_plugins(
        &mut self,
        cfg: &petrovich_core::config::PluginsConfig,
    ) -> Result<String> {
        self.reload_plugins_with_runtime(cfg, PluginRuntime::default())
    }

    /// Сценарии и фоновые задачи видят обновления перед следующим шагом.
    pub fn reload_plugins_with_runtime(
        &mut self,
        cfg: &petrovich_core::config::PluginsConfig,
        runtime: PluginRuntime,
    ) -> Result<String> {
        let (plugins, errors) = Plugins::load_with_runtime(cfg, runtime);
        let tools_count = plugins.tool_count();
        self.plugins.send_replace(Arc::new(plugins));
        let count = cfg.enabled.len() - errors.len();
        if !errors.is_empty() {
            bail!(
                "Загружено плагинов: {count} (инструментов: {tools_count}). Пропущены: {}",
                errors.join(", ")
            );
        }
        Ok(format!(
            "Загружено плагинов: {count} (инструментов: {tools_count})"
        ))
    }

    pub(crate) const BUILTINS: &'static [&'static str] = &[
        "time",
        "timer",
        "alarm",
        "wait",
        "schedule",
        "routine",
        "volume",
        "music",
        "youtube",
        "emotion",
        "web_search",
        "web_fetch",
        "weather",
        "sugar",
        "bluetooth",
        "smart_home",
        "remember",
        "forget",
        "run_code",
        "reset_dialog",
        "stop",
    ];

    fn enabled(&self, name: &str) -> bool {
        Self::BUILTINS.contains(&name) && !self.cfg.is_disabled(name)
    }

    fn available(&self, name: &str) -> bool {
        match name {
            "music" => self.music.is_some(),
            "youtube" => self.youtube.is_some(),
            "routine" => self.routines.is_some(),
            "web_search" => self.cfg.web.enabled && self.web.has_search_api(),
            "web_fetch" => self.cfg.web.enabled,
            "weather" => self.weather.is_some(),
            "sugar" => self.nightscout.is_some(),
            "smart_home" => self.smart_home.is_some(),
            "remember" | "forget" => self.memory.is_some(),
            "run_code" => !self.cfg.sandbox.command.is_empty(),
            _ => true,
        }
    }

    fn definition(&self, name: &str) -> Option<ToolDefinition> {
        if !self.enabled(name) || !self.available(name) {
            return None;
        }
        let obj = |props: Value, required: Value| json!({"type":"object","properties":props,"required":required,"additionalProperties":false});
        Some(match name {
            "time" => ToolDefinition::new(
                "time",
                "Текущие дата и время на колонке.",
                obj(json!({}), json!([])),
            ),
            "timer" => ToolDefinition::new(
                "timer",
                "Таймеры со звуковым сигналом: add (seconds 1..86400, label), list, cancel по id. Переживают перезапуск.",
                obj(
                    json!({
                        "action": {"type":"string","enum":["add","list","cancel"]},
                        "seconds": {"type":"integer","minimum":1,"maximum":86400},
                        "label": {"type":"string","maxLength":80},
                        "id": {"type":"integer","minimum":1}
                    }),
                    json!(["action"]),
                ),
            ),
            "alarm" => ToolDefinition::new(
                "alarm",
                "Будильники: set на ближайшее HH:MM (repeat: дни 1..7, пн..вс, daily, будни, выходные), cancel, list, snooze, dismiss.",
                obj(
                    json!({
                        "action": {"type":"string","enum":["set","cancel","list","snooze","dismiss"]},
                        "time": {"type":"string","pattern":"^([01]?[0-9]|2[0-3]):[0-5][0-9]$"},
                        "label": {"type":"string","maxLength":80},
                        "id": {"type":"integer","minimum":1},
                        "repeat": {"type":"array","items":{"type":"string","maxLength":24},"maxItems":7},
                        "minutes": {"type":"integer","minimum":1,"maximum":1440}
                    }),
                    json!(["action"]),
                ),
            ),
            "wait" => ToolDefinition::new(
                "wait",
                "Короткая пауза внутри текущего хода (0.1..60 сек). Удобно, когда нужно подождать и проверить результат (например, разбудить ПК -> wait -> status). Для отложенных или длинных цепочек без блокировки разговора используй schedule.",
                obj(
                    json!({
                        "seconds": {"type":"number","minimum":0.1,"maximum":60.0}
                    }),
                    json!(["seconds"]),
                ),
            ),
            "schedule" => ToolDefinition::new(
                "schedule",
                "Фоновый планировщик отложенных и последовательных действий (работает с любыми инструментами и плагинами, не блокирует диалог). action=run: запустить шаги steps ([{delay_s, tool, args, say}]), опционально repeat (1..100), name и replace=true (остановить прежнюю задачу с тем же именем). Пример: включить режим ленты, через 5 с другой, ещё через 5 с третий; выключить свет через 15 минут; помигать лампой 5 раз. action=list — активные задачи; action=cancel — отменить по id, name или all=true.",
                obj(
                    json!({
                        "action": {"type":"string","enum":["run","list","cancel"]},
                        "name": {"type":"string","maxLength":80},
                        "id": {"type":"integer","minimum":1},
                        "all": {"type":"boolean"},
                        "repeat": {"type":"integer","minimum":1,"maximum":100},
                        "replace": {"type":"boolean"},
                        "steps": {
                            "type":"array",
                            "minItems":1,
                            "maxItems":50,
                            "items": {
                                "type":"object",
                                "properties": {
                                    "delay_s": {"type":"number","minimum":0,"maximum":86400,"description":"Пауза в секундах перед этим шагом"},
                                    "tool": {"type":"string","maxLength":64,"description":"Имя инструмента или плагина"},
                                    "args": {"type":"object","additionalProperties":true,"description":"Аргументы инструмента"},
                                    "say": {"type":"string","maxLength":400,"description":"Фраза, которую озвучить на этом шаге"}
                                },
                                "additionalProperties": false
                            }
                        }
                    }),
                    json!(["action"]),
                ),
            ),
            "routine" => ToolDefinition::new(
                "routine",
                "Постоянные автоматизации (переживают перезапуск). action=add: сохранить сценарий с trigger (type: phrase|daily|once|computer, phrase для фразы, time HH:MM для daily, delay_s для once) и шагами steps ([{tool, args} | {wait_s} | {say}]). Поддерживает любые встроенные инструменты и плагины. action=list — список; action=run — запустить по id; action=delete — удалить по id.",
                obj(
                    json!({
                        "action": {"type":"string","enum":["add","list","delete","run"]},
                        "id": {"type":"integer","minimum":1},
                        "name": {"type":"string","maxLength":120},
                        "trigger": {
                            "type":"object",
                            "properties": {
                                "type": {"type":"string","enum":["phrase","daily","once","computer"]},
                                "phrase": {"type":"string","maxLength":120},
                                "time": {"type":"string","pattern":"^([01]?[0-9]|2[0-3]):[0-5][0-9]$"},
                                "delay_s": {"type":"integer","minimum":1,"maximum":31536000}
                            },
                            "required": ["type"],
                            "additionalProperties": false
                        },
                        "steps": {
                            "type":"array",
                            "minItems":1,
                            "maxItems":20,
                            "items": {
                                "type":"object",
                                "properties": {
                                    "tool": {"type":"string","maxLength":64},
                                    "args": {"type":"object","additionalProperties":true},
                                    "wait_s": {"type":"number","minimum":0.1,"maximum":300},
                                    "say": {"type":"string","maxLength":400}
                                },
                                "additionalProperties": false
                            }
                        }
                    }),
                    json!(["action"]),
                ),
            ),
            "emotion" => ToolDefinition::new(
                "emotion",
                "Показать эмоцию на часах и кольце коротким звуком.",
                obj(
                    json!({"name":{"type":"string","enum":["happy","sad","surprised","angry","calm","greeting","neutral"]}}),
                    json!(["name"]),
                ),
            ),
            "volume" => ToolDefinition::new(
                "volume",
                "Громкость колонки: set (0..100), up, down, get.",
                obj(
                    json!({
                        "action": {"type":"string","enum":["set","up","down","get"]},
                        "value": {"type":"integer","minimum":0,"maximum":100}
                    }),
                    json!(["action"]),
                ),
            ),
            "music" => ToolDefinition::new(
                "music",
                "Spotify: liked — коллекция «Мне нравится» (любимые/залайканные треки); play (поиск трека, альбома, плейлиста, подкаста или продолжение без query); pause, resume, next, previous, status; seek (±секунды), seek_to (секунды), queue, sleep (минуты), save (пауза с сохранением), continue (сохранённая позиция).",
                obj(
                    json!({
                        "action":{"type":"string","enum":["play","liked","pause","resume","next","previous","status","seek","seek_to","queue","sleep","save","continue"]},
                        "query":{"type":"string","minLength":1,"maxLength":200},
                        "seconds":{"type":"integer","minimum":-86400,"maximum":86400},
                        "minutes":{"type":"integer","minimum":1,"maximum":1440}
                    }),
                    json!(["action"]),
                ),
            ),
            "youtube" => ToolDefinition::new(
                "youtube",
                "Звук YouTube: play (ссылка, id или запрос), search (limit 1..50, page — токен следующей страницы), details (описание, субтитры, комментарии по id), pause, resume, stop, status, seek (±секунды), seek_to (секунды), queue, sleep (минуты), continue (сохранённая позиция).",
                obj(
                    json!({
                        "action":{"type":"string","enum":["play","search","details","pause","resume","stop","status","seek","seek_to","queue","sleep","continue"]},
                        "query":{"type":"string","minLength":1,"maxLength":500},
                        "id":{"type":"string","minLength":1,"maxLength":100},
                        "limit":{"type":"integer","minimum":1,"maximum":50},
                        "page":{"type":"string","maxLength":4000},
                        "seconds":{"type":"integer","minimum":-86400,"maximum":86400},
                        "minutes":{"type":"integer","minimum":1,"maximum":1440}
                    }),
                    json!(["action"]),
                ),
            ),
            "web_search" => ToolDefinition::new(
                "web_search",
                "Поиск актуальной информации в интернете. Вызывай проактивно и без спроса, когда нужны свежие данные, факты, цены, новости, характеристики или ответ не на 100% уверен. Можно делать несколько запросов подряд или параллельно; depth=advanced для глубокого поиска, max_results 1..10.",
                obj(
                    json!({
                        "query":{"type":"string","minLength":1,"maxLength":300},
                        "max_results":{"type":"integer","minimum":1,"maximum":10},
                        "depth":{"type":"string","enum":["basic","advanced"]}
                    }),
                    json!(["query"]),
                ),
            ),
            "web_fetch" => ToolDefinition::new(
                "web_fetch",
                "Прочитать текст HTTPS-страницы. Вызывай проактивно после web_search, если в сниппете не хватает подробностей.",
                obj(
                    json!({"url":{"type":"string","minLength":8,"maxLength":2000}}),
                    json!(["url"]),
                ),
            ),
            "weather" => ToolDefinition::new(
                "weather",
                "Текущая погода и прогноз на день. location — город или место; без него берётся настроенное место или город из памяти.",
                obj(
                    json!({"location":{"type":"string","maxLength":120}}),
                    json!([]),
                ),
            ),
            "sugar" => ToolDefinition::new(
                "sugar",
                "Сахар (глюкоза) из Nightscout: текущее значение, тренд, изменение и диапазон. hours — глубина истории 1..24, по умолчанию 3.",
                obj(
                    json!({"hours":{"type":"integer","minimum":1,"maximum":24}}),
                    json!([]),
                ),
            ),
            "bluetooth" => ToolDefinition::new(
                "bluetooth",
                "Bluetooth колонки: on — включить и сделать видимой для сопряжения, off — выключить, status — состояние.",
                obj(
                    json!({
                        "action": {"type":"string","enum":["on","off","status"]}
                    }),
                    json!(["action"]),
                ),
            ),
            "smart_home" => return self.smart_home.as_ref().map(|s| s.definition()),
            "remember" => ToolDefinition::new(
                "remember",
                "Сохранить факт о пользователе в долговременную память (имя, город, привычки, предпочтения, названия и прозвища устройств). Вызывай проактивно, для ключевых постоянных фактов ставь pinned=true. Не сохраняй пароли и ключи.",
                obj(
                    json!({
                        "text":{"type":"string","minLength":1,"maxLength":500},
                        "pinned":{"type":"boolean"}
                    }),
                    json!(["text"]),
                ),
            ),
            "forget" => ToolDefinition::new(
                "forget",
                "Удалить из долговременной памяти факты, содержащие text. Пустой text очищает всю память.",
                obj(
                    json!({"text":{"type":"string","maxLength":200}}),
                    json!([]),
                ),
            ),
            "run_code" => ToolDefinition::new(
                "run_code",
                "Выполнить код в настроенной песочнице.",
                obj(
                    json!({"code":{"type":"string","minLength":1,"maxLength":20000}}),
                    json!(["code"]),
                ),
            ),
            "reset_dialog" => ToolDefinition::new(
                "reset_dialog",
                "Очистить историю текущего диалога (долговременная память сохраняется).",
                obj(json!({}), json!([])),
            ),
            "stop" => ToolDefinition::new(
                "stop",
                "Завершить разговор или остановить текущий ответ и вернуться в режим ожидания.",
                obj(json!({}), json!([])),
            ),
            _ => return None,
        })
    }

    pub async fn execute(&self, name: &str, args: &str) -> Result<ToolResult> {
        let plugins = self.plugin_set();
        if plugins.contains(name) {
            return plugins.run(name, args).await.map(ToolResult::text);
        }
        if !self.enabled(name) {
            bail!("инструмент {name} запрещён конфигурацией");
        }
        if !self.available(name) {
            bail!("инструмент {name} не настроен");
        }
        let args: Value = if args.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(args).with_context(|| format!("{name}: аргументы не JSON"))?
        };
        if !args.is_object() {
            bail!("{name}: аргументы должны быть JSON-объектом");
        }
        let timeout = match name {
            "wait" => {
                let secs = args
                    .get("seconds")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0)
                    .clamp(0.1, 60.0);
                Duration::from_secs_f64(secs) + Duration::from_secs(2)
            }
            "web_fetch" | "web_search" | "weather" | "sugar" => {
                Duration::from_millis(self.cfg.web.timeout_ms)
            }
            "run_code" => Duration::from_millis(self.cfg.sandbox.timeout_ms),
            "smart_home" => Duration::from_millis(
                self.cfg
                    .smart_home
                    .timeout_ms
                    .saturating_mul(4)
                    .clamp(30_000, 120_000),
            ),
            "routine" => Duration::from_millis(self.cfg.timeout_ms.max(60_000)),
            // Разрешение ссылки и проверка первого сегмента ходят в сеть;
            // при заблокированном googlevideo это занимает несколько секунд.
            "youtube" => Duration::from_millis(self.cfg.timeout_ms.max(20_000)),
            _ => Duration::from_millis(self.cfg.timeout_ms),
        };
        let fut = self.dispatch(name, &args);
        let result = match tokio::time::timeout(timeout, fut).await {
            Ok(r) => r,
            Err(_) => bail!("{name}: тайм-аут {} мс", timeout.as_millis()),
        };
        result.map(|mut r| {
            const MAX_CHARS: usize = 12_000;
            if r.content.chars().count() > MAX_CHARS {
                let mut cut: String = r.content.chars().take(MAX_CHARS).collect();
                cut.push_str("\n… (ответ инструмента обрезан)");
                r.content = cut;
            }
            r
        })
    }

    async fn dispatch(&self, name: &str, args: &Value) -> Result<ToolResult> {
        match name {
            "time" => {
                let now = Local::now();
                let weekdays = [
                    "понедельник",
                    "вторник",
                    "среда",
                    "четверг",
                    "пятница",
                    "суббота",
                    "воскресенье",
                ];
                let months = [
                    "января",
                    "февраля",
                    "марта",
                    "апреля",
                    "мая",
                    "июня",
                    "июля",
                    "августа",
                    "сентября",
                    "октября",
                    "ноября",
                    "декабря",
                ];
                Ok(ToolResult::text(format!(
                    "Сейчас {:02}:{:02}, {} {} {} {} года.",
                    now.hour(),
                    now.minute(),
                    weekdays[now.weekday().num_days_from_monday() as usize],
                    now.day(),
                    months[now.month0() as usize],
                    now.year()
                )))
            }
            "timer" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("add");
                match action {
                    "add" => {
                        let seconds = args
                            .get("seconds")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| anyhow::anyhow!("timer: нет seconds"))?;
                        if !(1..=86_400).contains(&seconds) {
                            bail!("timer: seconds={seconds} вне 1..86400");
                        }
                        let label = args
                            .get("label")
                            .and_then(Value::as_str)
                            .unwrap_or("таймер")
                            .chars()
                            .take(80)
                            .collect::<String>();
                        let id = self.timers.add(seconds, label.clone()).await;
                        Ok(ToolResult::text(format!(
                            "Таймер «{label}» на {seconds} с запущен (id {id})."
                        )))
                    }
                    "list" => {
                        let all = self.timers.list().await;
                        if all.is_empty() {
                            return Ok(ToolResult::text("Таймеров нет."));
                        }
                        let total = all.len();
                        let mut out = String::new();
                        for t in all.into_iter().take(20) {
                            out.push_str(&format!(
                                "{}: «{}», осталось {} с (id {})\n",
                                t.id, t.label, t.remaining_s, t.id
                            ));
                        }
                        if total > 20 {
                            out.push_str(&format!("… и ещё {} таймеров\n", total - 20));
                        }
                        Ok(ToolResult::text(out.trim_end().to_owned()))
                    }
                    "cancel" => {
                        let id = args
                            .get("id")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| anyhow::anyhow!("timer: для cancel нужен id"))?;
                        if self.timers.cancel(id).await {
                            Ok(ToolResult::text(format!("Таймер {id} отменён.")))
                        } else {
                            Ok(ToolResult::text(format!("Таймера {id} нет.")))
                        }
                    }
                    _ => bail!("timer: неизвестное действие {action}"),
                }
            }
            "alarm" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("set");
                match action {
                    "cancel" | "snooze" | "dismiss" => {
                        let id = args
                            .get("id")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| anyhow::anyhow!("alarm: для {action} нужен id"))?;
                        match action {
                            "cancel" => {
                                if self.alarms.cancel(id).await {
                                    Ok(ToolResult::text(format!("Будильник {id} отменён.")))
                                } else {
                                    Ok(ToolResult::text(format!("Будильника {id} нет.")))
                                }
                            }
                            "snooze" => {
                                let minutes = args
                                    .get("minutes")
                                    .and_then(Value::as_u64)
                                    .unwrap_or_else(|| self.alarms.snooze_minutes())
                                    .clamp(1, 1440);
                                if self.alarms.snooze(id, minutes).await {
                                    Ok(ToolResult::text(format!(
                                        "Будильник {id} отложен на {minutes} мин."
                                    )))
                                } else {
                                    Ok(ToolResult::text(format!("Будильника {id} нет.")))
                                }
                            }
                            _ => {
                                if self.alarms.dismiss(id).await {
                                    Ok(ToolResult::text(format!("Будильник {id} выключен.")))
                                } else {
                                    Ok(ToolResult::text(format!("Будильника {id} нет.")))
                                }
                            }
                        }
                    }
                    "list" => {
                        let all = self.alarms.list().await;
                        if all.is_empty() {
                            return Ok(ToolResult::text("Будильников нет."));
                        }
                        let total = all.len();
                        let mut out = String::new();
                        for a in all.into_iter().take(20) {
                            out.push_str(&format!(
                                "{:02}:{:02} «{}» (id {}, {}, {})\n",
                                a.hour,
                                a.minute,
                                a.label,
                                a.id,
                                crate::timers::weekdays_label(&a.repeat),
                                if a.ringing {
                                    "звонит"
                                } else {
                                    "ожидает"
                                }
                            ));
                        }
                        if total > 20 {
                            out.push_str(&format!("… и ещё {} будильников\n", total - 20));
                        }
                        Ok(ToolResult::text(out.trim_end().to_owned()))
                    }
                    "set" => {
                        let text = args
                            .get("time")
                            .and_then(Value::as_str)
                            .ok_or_else(|| anyhow::anyhow!("alarm: нет time"))?;
                        let (hour, minute) = parse_hhmm(text)?;
                        let label = args
                            .get("label")
                            .and_then(Value::as_str)
                            .unwrap_or("будильник")
                            .chars()
                            .take(80)
                            .collect::<String>();
                        let repeat_raw: Vec<String> = args
                            .get("repeat")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let repeat = crate::timers::parse_weekdays(&repeat_raw);
                        if !repeat_raw.is_empty() && repeat.is_empty() {
                            bail!(
                                "alarm: repeat должен содержать дни недели (пн, вт, ср, чт, пт, сб, вс)"
                            );
                        }
                        let id = self
                            .alarms
                            .schedule(hour, minute, label.clone(), repeat.clone())
                            .await;
                        let repeat_text = crate::timers::weekdays_label(&repeat);
                        Ok(ToolResult::text(format!(
                            "Будильник «{label}» на {hour:02}:{minute:02} ({repeat_text}) поставлен (id {id})."
                        )))
                    }
                    _ => bail!("alarm: неизвестное действие {action}"),
                }
            }
            "wait" => {
                let seconds = args
                    .get("seconds")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| anyhow::anyhow!("wait: нет seconds"))?;
                if !seconds.is_finite() || !(0.1..=60.0).contains(&seconds) {
                    bail!("wait: seconds={seconds} вне 0.1..60");
                }
                tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
                Ok(ToolResult::text(format!("Подождал {seconds:.1} с.")))
            }
            "schedule" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
                match action {
                    "run" => {
                        let raw_steps = args
                            .get("steps")
                            .ok_or_else(|| anyhow::anyhow!("schedule: нет steps"))?;
                        let steps: Vec<ScheduledStep> =
                            serde_json::from_value(raw_steps.clone())
                                .context("schedule: неверный формат steps")?;
                        let name = args
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("задача")
                            .to_owned();
                        let repeat = args
                            .get("repeat")
                            .map(|v| {
                                v.as_u64()
                                    .and_then(|n| u32::try_from(n).ok())
                                    .context("schedule: repeat должен быть целым числом")
                            })
                            .transpose()?
                            .unwrap_or(1);
                        let replace = args
                            .get("replace")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let step_count = steps.len();
                        let id = self
                            .scheduler
                            .start(self.for_background(), name.clone(), steps, repeat, replace)
                            .await?;
                        if repeat > 1 {
                            Ok(ToolResult::text(format!(
                                "Запустил в фоне «{name}» (id {id}): {step_count} шагов × {repeat} повторов."
                            )))
                        } else {
                            Ok(ToolResult::text(format!(
                                "Запустил в фоне «{name}» (id {id}): шагов {step_count}."
                            )))
                        }
                    }
                    "list" => {
                        let list = self.scheduler.list().await;
                        if list.is_empty() {
                            return Ok(ToolResult::text("Активных фоновых задач нет."));
                        }
                        let mut out = String::new();
                        for t in list {
                            out.push_str(&format!(
                                "id {}: «{}» (шаг {}/{})\n",
                                t.id, t.name, t.current_step, t.total_steps
                            ));
                        }
                        Ok(ToolResult::text(out.trim_end().to_owned()))
                    }
                    "cancel" => {
                        if args.get("all").and_then(Value::as_bool).unwrap_or(false) {
                            let n = self.scheduler.cancel_all().await;
                            return Ok(ToolResult::text(format!("Отменено задач: {n}.")));
                        }
                        if let Some(id) = args.get("id").and_then(Value::as_u64) {
                            if self.scheduler.cancel_id(id).await {
                                return Ok(ToolResult::text(format!("Задача {id} отменена.")));
                            }
                            return Ok(ToolResult::text(format!("Задачи {id} нет.")));
                        }
                        if let Some(name) = args.get("name").and_then(Value::as_str) {
                            let n = self.scheduler.cancel_by_name(name).await;
                            return Ok(ToolResult::text(format!("Отменено задач: {n}.")));
                        }
                        bail!("schedule: для cancel укажите id, name или all=true");
                    }
                    _ => bail!("schedule: неизвестное действие {action}"),
                }
            }
            "routine" => {
                let routines = self
                    .routines
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("routine не настроен"))?;
                let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
                match action {
                    "list" => Ok(ToolResult::text(routines.list().await?)),
                    "add" => Ok(ToolResult::text(routines.add(args.clone()).await?)),
                    "delete" => {
                        let id = args
                            .get("id")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| anyhow::anyhow!("routine: для delete нужен id"))?;
                        Ok(ToolResult::text(routines.delete(id).await?))
                    }
                    "run" => {
                        let id = args
                            .get("id")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| anyhow::anyhow!("routine: для run нужен id"))?;
                        Ok(ToolResult::text(routines.run(id).await?))
                    }
                    _ => bail!("routine: неизвестное действие {action}"),
                }
            }
            "emotion" => {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "emotion: нужен name (happy, sad, surprised, angry, calm, greeting, neutral)"
                        )
                    })?;
                let emotion = Emotion::parse(name)
                    .ok_or_else(|| anyhow::anyhow!("emotion: неизвестная эмоция {name}"))?;
                self.chime.play(ChimeSound::Emotion(emotion))?;
                let _ = self.ui.send(UiEvent::Emotion(emotion));
                Ok(ToolResult::text(format!(
                    "Эмоция «{}» показана.",
                    emotion.as_str()
                )))
            }
            "volume" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("get");
                let mut clamp_note = String::new();
                let before = if action == "get" {
                    None
                } else {
                    Some(self.volume.get()?.percent)
                };
                let status = match action {
                    "set" => {
                        let v = args
                            .get("value")
                            .and_then(Value::as_i64)
                            .ok_or_else(|| anyhow::anyhow!("volume: нет value"))?;
                        let wanted = v.clamp(0, 100);
                        if wanted != v {
                            clamp_note = format!(" Запрошено {v}%, поставил {wanted}%.");
                        }
                        self.volume.set_percent(wanted as i32)?
                    }
                    "up" => self.volume.step(self.volume_step)?,
                    "down" => self.volume.step(-self.volume_step)?,
                    "get" => self.volume.get()?,
                    _ => bail!("volume: неизвестное действие {action}"),
                };
                if let Some(before) = before {
                    let _ = self.ui.send(UiEvent::Volume(status.percent));
                    if self.volume_chimes && status.percent != before {
                        let sound = if status.percent > before {
                            ChimeSound::VolumeUp
                        } else {
                            ChimeSound::VolumeDown
                        };
                        let _ = self.chime.play(sound);
                    }
                }
                Ok(ToolResult::text(format!(
                    "Громкость {}%{}.{clamp_note}",
                    status.percent,
                    if status.muted {
                        ", звук выключен"
                    } else {
                        ""
                    }
                )))
            }
            "music" => {
                let music = self
                    .music
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("music не настроен"))?;
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("status");
                match action {
                    "play" => {
                        self.switch_to_music();
                        match args.get("query").and_then(Value::as_str) {
                            Some(q) if is_liked_query(q) => {
                                let text = music.liked().await?;
                                Ok(ToolResult::text(text))
                            }
                            Some(q) if !q.trim().is_empty() => {
                                let text = music.play_search(q.trim()).await?;
                                Ok(ToolResult::text(text))
                            }
                            _ => {
                                let text = match music.resume_saved().await {
                                    Ok(text) => text,
                                    Err(_) => {
                                        music.resume_checked().await?;
                                        "Продолжаю.".to_owned()
                                    }
                                };
                                Ok(ToolResult::text(text))
                            }
                        }
                    }
                    "liked" => {
                        self.switch_to_music();
                        let text = music.liked().await?;
                        Ok(ToolResult::text(text))
                    }
                    "resume" => {
                        self.switch_to_music();
                        music.resume_checked().await?;
                        Ok(ToolResult::text("Продолжаю."))
                    }
                    "pause" => {
                        music.pause()?;
                        Ok(ToolResult::text("Пауза."))
                    }
                    "next" => {
                        music.next()?;
                        Ok(ToolResult::text("Следующий трек."))
                    }
                    "previous" => {
                        music.previous()?;
                        Ok(ToolResult::text("Предыдущий трек."))
                    }
                    "status" => Ok(ToolResult::text(music.status()?)),
                    "seek" => {
                        let seconds = args
                            .get("seconds")
                            .and_then(Value::as_i64)
                            .ok_or_else(|| anyhow::anyhow!("music: для seek нужны seconds"))?;
                        music.seek_by(seconds.saturating_mul(1000))?;
                        Ok(ToolResult::text(format!("Перемотал на {seconds} с.")))
                    }
                    "seek_to" => {
                        let seconds = args
                            .get("seconds")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| anyhow::anyhow!("music: для seek_to нужны seconds"))?;
                        music.seek_to(seconds.saturating_mul(1000))?;
                        Ok(ToolResult::text(format!("Позиция {seconds} с.")))
                    }
                    "queue" => {
                        let query = args
                            .get("query")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|q| !q.is_empty())
                            .ok_or_else(|| anyhow::anyhow!("music: для queue нужен query"))?;
                        Ok(ToolResult::text(music.queue(query).await?))
                    }
                    "sleep" => {
                        let minutes = args
                            .get("minutes")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| anyhow::anyhow!("music: для sleep нужны minutes"))?;
                        music.sleep_timer(minutes)?;
                        Ok(ToolResult::text(format!(
                            "Таймер сна на {minutes} мин поставлен."
                        )))
                    }
                    "save" => {
                        music.pause()?;
                        Ok(ToolResult::text("Позиция сохранена, пауза."))
                    }
                    "continue" => {
                        self.switch_to_music();
                        let text = music.resume_saved().await?;
                        Ok(ToolResult::text(text))
                    }
                    _ => bail!("music: неизвестное действие {action}"),
                }
            }
            "youtube" => {
                let yt = self
                    .youtube
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("youtube не настроен"))?;
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("status");
                match action {
                    "play" => {
                        let query = args
                            .get("query")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|q| !q.is_empty())
                            .ok_or_else(|| anyhow::anyhow!("youtube: для play нужен query"))?;
                        self.switch_to_video();
                        let text = yt.play(query).await?;
                        Ok(ToolResult::text(text))
                    }
                    "search" => {
                        let query = args
                            .get("query")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|q| !q.is_empty())
                            .ok_or_else(|| anyhow::anyhow!("youtube: для search нужен query"))?;
                        let limit = args
                            .get("limit")
                            .and_then(Value::as_u64)
                            .unwrap_or(20)
                            .clamp(1, 50) as usize;
                        let page = args.get("page").and_then(Value::as_str);
                        let found = yt.search(query, limit, page).await?;
                        if found.hits.is_empty() {
                            return Ok(ToolResult::text("Ничего не найдено."));
                        }
                        let mut out = format!(
                            "Найдено{}:\n",
                            if found.estimated_results > 0 {
                                format!(" примерно {} результатов", found.estimated_results)
                            } else {
                                String::new()
                            }
                        );
                        for (i, h) in found.hits.iter().enumerate() {
                            out.push_str(&format!(
                                "{}. {} [{}] — канал {}, {}, {}; id {}\n",
                                i + 1,
                                h.title,
                                if h.live {
                                    "прямой эфир".to_owned()
                                } else {
                                    format_duration(h.duration_s)
                                },
                                h.channel,
                                if h.published.is_empty() {
                                    "дата неизвестна".to_owned()
                                } else {
                                    h.published.clone()
                                },
                                if h.views.is_empty() {
                                    String::new()
                                } else {
                                    h.views.clone()
                                },
                                h.id
                            ));
                            if !h.description.is_empty() {
                                out.push_str(&format!("   {}\n", h.description));
                            }
                        }
                        if !found.continuation.is_empty() {
                            out.push_str(&format!(
                                "Следующая страница: page=\"{}\"\n",
                                found.continuation
                            ));
                        }
                        Ok(ToolResult::text(out))
                    }
                    "details" => {
                        let id = args
                            .get("id")
                            .or_else(|| args.get("query"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|q| !q.is_empty())
                            .ok_or_else(|| anyhow::anyhow!("youtube: для details нужен id"))?;
                        let d = yt.details(id).await?;
                        let mut out = format!(
                            "{} — {}, канал {}, {}; id {}\n",
                            d.hit.title,
                            format_duration(d.hit.duration_s),
                            d.hit.channel,
                            d.hit.published,
                            d.hit.id
                        );
                        if !d.hit.description.is_empty() {
                            out.push_str(&format!("Описание: {}\n", d.hit.description));
                        }
                        if !d.subtitles.is_empty() {
                            out.push_str(&format!("Субтитры: {}\n", d.subtitles));
                        }
                        if !d.comments.is_empty() {
                            out.push_str(&format!("Комментарии: {}\n", d.comments));
                        }
                        Ok(ToolResult::text(out.trim_end().to_owned()))
                    }
                    "pause" => {
                        yt.pause()?;
                        Ok(ToolResult::text("Пауза."))
                    }
                    "resume" => {
                        self.switch_to_video();
                        yt.resume()?;
                        Ok(ToolResult::text("Продолжаю."))
                    }
                    "stop" => {
                        yt.stop()?;
                        Ok(ToolResult::text("Остановлено."))
                    }
                    "status" => Ok(ToolResult::text(yt.status()?)),
                    "seek" => {
                        let seconds = args
                            .get("seconds")
                            .and_then(Value::as_i64)
                            .ok_or_else(|| anyhow::anyhow!("youtube: для seek нужны seconds"))?;
                        yt.seek_by(seconds.saturating_mul(1000))?;
                        Ok(ToolResult::text(format!("Перемотал на {seconds} с.")))
                    }
                    "seek_to" => {
                        let seconds = args
                            .get("seconds")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| anyhow::anyhow!("youtube: для seek_to нужны seconds"))?;
                        yt.seek_to(seconds.saturating_mul(1000))?;
                        Ok(ToolResult::text(format!("Позиция {seconds} с.")))
                    }
                    "queue" => {
                        let query = args
                            .get("query")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|q| !q.is_empty())
                            .ok_or_else(|| anyhow::anyhow!("youtube: для queue нужен query"))?;
                        Ok(ToolResult::text(yt.queue(query).await?))
                    }
                    "sleep" => {
                        let minutes = args
                            .get("minutes")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| anyhow::anyhow!("youtube: для sleep нужны minutes"))?;
                        yt.sleep_timer(minutes)?;
                        Ok(ToolResult::text(format!(
                            "Таймер сна на {minutes} мин поставлен."
                        )))
                    }
                    "continue" => {
                        self.switch_to_video();
                        let text = yt.resume_saved().await?;
                        Ok(ToolResult::text(text))
                    }
                    _ => bail!("youtube: неизвестное действие {action}"),
                }
            }
            "web_fetch" => {
                let url = args
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("web_fetch: нет url"))?;
                let page = self.web.fetch(url).await?;
                let mut out = String::new();
                if let Some(t) = page.title {
                    out.push_str(&format!("# {t}\n"));
                }
                out.push_str(&format!("{}\n\n{}", page.url, page.text));
                Ok(ToolResult::text(out))
            }
            "web_search" => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("web_search: нет query"))?;
                let max_results = args
                    .get("max_results")
                    .and_then(Value::as_u64)
                    .unwrap_or(5)
                    .clamp(1, 10) as usize;
                let depth = args.get("depth").and_then(Value::as_str).unwrap_or("basic");
                let hits = self
                    .web
                    .search_with_options(query, max_results, depth)
                    .await?;
                if hits.is_empty() {
                    return Ok(ToolResult::text("Ничего не найдено."));
                }
                let mut out = String::new();
                for (i, h) in hits.iter().enumerate() {
                    if h.url.is_empty() {
                        out.push_str(&format!("{}: {}\n\n", h.title, h.snippet));
                    } else {
                        out.push_str(&format!(
                            "{}. {}\n{}\n{}\n\n",
                            i + 1,
                            h.title,
                            h.url,
                            h.snippet
                        ));
                    }
                }
                Ok(ToolResult::text(out))
            }
            "weather" => {
                let w = self
                    .weather
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("погода не настроена"))?;
                let explicit = args
                    .get("location")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !is_generic_place(l));
                let remembered = self
                    .memory
                    .as_ref()
                    .and_then(|m| m.read().unwrap_or_else(|e| e.into_inner()).city());
                let location = explicit.map(str::to_owned).or(remembered);
                if location.is_none() && !w.has_default_location() {
                    return Ok(ToolResult::text(
                        "Я пока не знаю город. Спросите один раз: «В каком городе вы живёте?» \
                         Получив ответ, сохраните его инструментом remember как «Город: …» \
                         и сразу повторите запрос погоды.",
                    ));
                }
                let now = w.current_data_at(location.as_deref()).await?;
                if let Some(city) = explicit {
                    if let Some(memory) = &self.memory {
                        let mut memory = memory.write().unwrap_or_else(|e| e.into_inner());
                        if let Err(e) = memory.set_city(city) {
                            tracing::warn!("погода: запомнить город: {e}");
                        }
                    }
                }
                let _ = self.ui.send(UiEvent::Weather {
                    temp_c: now.temp_c,
                    feels_like: now.feels_like,
                    code: now.code,
                });
                Ok(ToolResult::text(now.summary))
            }
            "sugar" => {
                let ns = self
                    .nightscout
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("Nightscout не настроен"))?;
                let hours = args
                    .get("hours")
                    .and_then(Value::as_u64)
                    .map(|h| h.clamp(1, 24));
                let now = ns.sugar_data(hours).await?;
                let _ = self.ui.send(UiEvent::Glucose {
                    mmol: now.mmol,
                    delta: now.delta,
                    trend: now.trend.clone(),
                });
                Ok(ToolResult::text(now.text))
            }
            "bluetooth" => {
                let name = args
                    .get("action")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("bluetooth: нет action"))?;
                let action = BluetoothAction::parse(name)
                    .ok_or_else(|| anyhow::anyhow!("bluetooth: неизвестное действие {name}"))?;
                Ok(ToolResult::text(self.bluetooth.perform(action).await?))
            }
            "remember" => {
                let memory = self
                    .memory
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("память не настроена"))?;
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                let pinned = args.get("pinned").and_then(Value::as_bool);
                let added = {
                    let mut memory = memory.write().unwrap_or_else(|e| e.into_inner());
                    if let Some(city) = petrovich_core::memory::extract_city(text) {
                        memory.set_city(&city)?
                    } else if let Some(pin) = pinned {
                        memory.add_pinned(text, pin)?
                    } else {
                        memory.add(text)?
                    }
                };
                Ok(ToolResult::text(if added {
                    "Запомнил."
                } else {
                    "Уже помню."
                }))
            }
            "forget" => {
                let memory = self
                    .memory
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("память не настроена"))?;
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                let removed = {
                    let mut memory = memory.write().unwrap_or_else(|e| e.into_inner());
                    memory.forget(text)?
                };
                Ok(ToolResult::text(format!("Удалено записей: {removed}.")))
            }
            "run_code" => {
                if self.cfg.sandbox.command.is_empty() {
                    bail!("run_code: песочница не настроена");
                }
                let code = args
                    .get("code")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("run_code: нет code"))?;
                let argv = &self.cfg.sandbox.command;
                let out = Command::new(&argv[0])
                    .args(&argv[1..])
                    .arg(code)
                    .kill_on_drop(true)
                    .output()
                    .await
                    .with_context(|| format!("run_code: {}", argv[0]))?;
                let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
                let err = String::from_utf8_lossy(&out.stderr);
                if !err.is_empty() {
                    text.push_str("\nstderr: ");
                    text.push_str(&err);
                }
                if text.chars().count() > 16_000 {
                    text = text.chars().take(16_000).collect::<String>() + "…";
                }
                if !out.status.success() {
                    text = format!("Код {}.\n{text}", out.status);
                }
                Ok(ToolResult::text(text.trim().to_owned()))
            }
            "smart_home" => {
                let smart_home = self
                    .smart_home
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("умный дом не подключён"))?;
                Ok(ToolResult::text(smart_home.execute(args).await?))
            }
            "reset_dialog" => Ok(ToolResult {
                content: "История диалога очищена.".into(),
                control: Some(ControlAction::ResetDialog),
            }),
            "stop" => Ok(ToolResult {
                content: "Остановлено.".into(),
                control: Some(ControlAction::StopSpeaking),
            }),
            _ => bail!("неизвестный инструмент {name}"),
        }
    }
}

/// «Мои любимые треки» — не название плейлиста, а специальная коллекция
/// Spotify «Мне нравится». Такие просьбы нельзя отправлять в поиск: там
/// найдётся случайный трек с похожим названием.
fn is_liked_query(text: &str) -> bool {
    let q = text.to_lowercase();
    if q.contains("подкаст") || q.contains("выпуск") || q.contains("podcast") {
        return false;
    }
    let music_word = q.contains("трек")
        || q.contains("песн")
        || q.contains("музык")
        || q.contains("songs")
        || q.contains("collection");
    let direct = q.contains("мне нравится")
        || q.contains("мои любимые")
        || q.contains("залайкан")
        || q.contains("лайкну")
        || q.contains("liked songs")
        || q.contains("my likes");
    direct || (music_word && (q.contains("любим") || q.contains("лайк") || q.contains("liked")))
}

fn is_generic_place(text: &str) -> bool {
    crate::weather::is_generic_place(text)
}

fn format_duration(seconds: u64) -> String {
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    let s = seconds % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn parse_hhmm(text: &str) -> Result<(u32, u32)> {
    let t = NaiveTime::parse_from_str(text.trim(), "%H:%M")
        .map_err(|_| anyhow::anyhow!("alarm: ожидается HH:MM"))?;
    Ok((t.hour(), t.minute()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use petrovich_core::memory::Memory;
    use petrovich_core::ports::VolumeStatus;
    use std::sync::RwLock;
    use tokio::sync::mpsc;

    struct FakeVolume;
    impl VolumeControl for FakeVolume {
        fn get(&self) -> petrovich_core::Result<VolumeStatus> {
            Ok(VolumeStatus {
                percent: 40,
                muted: false,
            })
        }
        fn set_percent(&self, p: i32) -> petrovich_core::Result<VolumeStatus> {
            Ok(VolumeStatus {
                percent: p,
                muted: false,
            })
        }
        fn step(&self, d: i32) -> petrovich_core::Result<VolumeStatus> {
            Ok(VolumeStatus {
                percent: 40 + d,
                muted: false,
            })
        }
    }

    struct FakeMusic;
    impl MusicControl for FakeMusic {
        fn play(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn pause(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn resume(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn next(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn previous(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn status(&self) -> petrovich_core::Result<String> {
            Ok("играет".into())
        }
    }

    struct EmptyMusic;
    impl MusicControl for EmptyMusic {
        fn play(&self) -> petrovich_core::Result<()> {
            Err(petrovich_core::Error::Unsupported(
                "Spotify: нет выбранного трека".into(),
            ))
        }
        fn pause(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn resume(&self) -> petrovich_core::Result<()> {
            self.play()
        }
        fn next(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn previous(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn status(&self) -> petrovich_core::Result<String> {
            Ok("Spotify: ничего не играет".into())
        }
    }

    struct FakeChime;
    impl Chime for FakeChime {
        fn play(&self, _sound: ChimeSound) -> petrovich_core::Result<()> {
            Ok(())
        }
    }

    struct FakeYouTube;
    #[async_trait::async_trait]
    impl YouTubeControl for FakeYouTube {
        async fn play(&self, query: &str) -> petrovich_core::Result<String> {
            Ok(format!("Включаю: {query}"))
        }
        fn pause(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn resume(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn stop(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn status(&self) -> petrovich_core::Result<String> {
            Ok("Играет: тест".into())
        }
    }

    fn ctx_ui(enabled: &[&str]) -> (ToolContext, mpsc::UnboundedReceiver<UiEvent>) {
        ctx_ui_with_music(enabled, Arc::new(FakeMusic))
    }

    fn ctx_ui_with_music(
        enabled: &[&str],
        music: Arc<dyn MusicControl>,
    ) -> (ToolContext, mpsc::UnboundedReceiver<UiEvent>) {
        let (ui, ui_rx) = mpsc::unbounded_channel();
        let (ann, _) = mpsc::channel(4);
        let (alarm_ann, _) = mpsc::channel(4);
        let disabled: Vec<String> = ToolContext::BUILTINS
            .iter()
            .filter(|name| !enabled.contains(name))
            .map(|s| (*s).to_owned())
            .collect();
        let cfg = ToolsConfig {
            disabled,
            ..ToolsConfig::default()
        };
        let ctx = ToolContext::new(
            Arc::new(FakeVolume),
            Some(music),
            TimerManager::new(ui.clone(), ann),
            AlarmManager::new(ui.clone(), alarm_ann),
            Web::new(5000, 100_000, true).unwrap(),
            Arc::new(FakeChime),
            ui,
            cfg,
            5,
        )
        .with_youtube(Arc::new(FakeYouTube));
        (ctx, ui_rx)
    }

    fn ctx(enabled: &[&str]) -> ToolContext {
        ctx_ui(enabled).0
    }

    #[tokio::test]
    async fn plugin_reload_changes_the_next_turn_only() {
        let mut tools = ctx(&["time"]);
        let mut cfg = petrovich_core::config::PluginsConfig {
            dir: std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../docs/examples/plugins"),
            enabled: vec!["hello".into(), "time".into()],
            config: Default::default(),
        };
        let args = r#"{"language":"ru"}"#;
        assert!(tools.execute("hello", args).await.is_err());
        assert!(tools.reload_plugins(&cfg).is_err());
        assert!(tools.is_tool_enabled("hello"));
        assert!(!tools.is_plugin("time"));
        assert_eq!(tools.definitions().len(), 2);
        let current = tools.for_turn();
        let background = current.for_background();
        cfg.enabled.clear();
        tools.reload_plugins(&cfg).unwrap();
        assert!(!tools.is_tool_enabled("hello"));
        assert!(!background.is_tool_enabled("hello"));
        assert!(tools.execute("hello", args).await.is_err());
        assert_eq!(
            current.execute("hello", args).await.unwrap().content,
            "Привет из плагина!"
        );
    }

    #[tokio::test]
    async fn wait_and_schedule_run_plugin_sequences_in_background() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.log");
        let plugin_dir = dir.path().join("strip");
        std::fs::create_dir(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.toml"),
            r#"
protocol = 1
name = "strip"
description = "Лента"
executable = "./run"
timeout_ms = 2000
[parameters.mode]
type = "string"
required = true
"#,
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join("run"),
            format!(
                "#!/bin/sh\nIFS= read -r req\necho \"$req\" >> {}\necho '{{\"success\":true,\"message\":\"ок\"}}'\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(
            plugin_dir.join("run"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();

        let (say_tx, mut say_rx) = mpsc::channel(4);
        let mut tools = ctx(&["wait", "schedule"]).with_scheduler(Scheduler::new(Some(say_tx)));
        tools
            .reload_plugins(&petrovich_core::config::PluginsConfig {
                dir: dir.path().to_path_buf(),
                enabled: vec!["strip".into()],
                config: Default::default(),
            })
            .unwrap();

        let waited = tools.execute("wait", r#"{"seconds":0.1}"#).await.unwrap();
        assert!(waited.content.contains("0.1"), "{}", waited.content);

        let started = tools
            .execute(
                "schedule",
                r#"{"action":"run","name":"шоу","steps":[
                    {"delay_s":0,"tool":"strip","args":{"mode":"rainbow"}},
                    {"delay_s":0.1,"tool":"strip","args":{"mode":"fire"}},
                    {"delay_s":0.1,"tool":"strip","args":{"mode":"ocean"},"say":"Шоу закончено."}
                ]}"#,
            )
            .await
            .unwrap();
        assert!(started.content.contains("Запустил"), "{}", started.content);

        let active = tools
            .execute("schedule", r#"{"action":"list"}"#)
            .await
            .unwrap();
        assert!(active.content.contains("шоу"), "{}", active.content);

        let spoken = tokio::time::timeout(Duration::from_secs(2), say_rx.recv())
            .await
            .expect("say timeout")
            .unwrap();
        assert_eq!(spoken, "Шоу закончено.");
        let lines = std::fs::read_to_string(&log).unwrap();
        assert!(lines.contains("rainbow") && lines.contains("fire") && lines.contains("ocean"));

        assert!(tools
            .execute(
                "schedule",
                r#"{"action":"run","repeat":0,"steps":[{"say":"ошибка"}]}"#
            )
            .await
            .is_err());
        tools.execute("schedule",r#"{"action":"run","steps":[{"tool":"strip","args":{"invalid":true},"say":"Успех"}]}"#).await.unwrap();
        let failure = tokio::time::timeout(Duration::from_secs(2), say_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(failure.contains("не выполнено"), "{failure}");

        // Отмена длинной задачи.
        tools
            .execute(
                "schedule",
                r#"{"action":"run","name":"долгая","steps":[{"delay_s":60,"say":"поздно"}]}"#,
            )
            .await
            .unwrap();
        let cancelled = tools
            .execute("schedule", r#"{"action":"cancel","all":true}"#)
            .await
            .unwrap();
        assert!(cancelled.content.contains("Отменено задач: 1"));
    }

    #[tokio::test]
    async fn disabled_tool_is_forbidden() {
        let c = ctx(&["time"]);
        assert!(c.execute("volume", r#"{"action":"get"}"#).await.is_err());
        assert!(c.definitions().iter().all(|d| d.function.name != "volume"));
    }

    #[tokio::test]
    async fn time_and_volume_work() {
        let c = ctx(&["time", "volume"]);
        let t = c.execute("time", "{}").await.unwrap();
        assert!(t.content.contains("Сейчас"));
        let v = c
            .execute("volume", r#"{"action":"set","value":55}"#)
            .await
            .unwrap();
        assert!(v.content.contains("55%"));
        let v = c.execute("volume", r#"{"action":"up"}"#).await.unwrap();
        assert!(v.content.contains("45%"));
    }

    #[tokio::test]
    async fn music_play_without_query_does_not_lie() {
        let (c, _) = ctx_ui_with_music(&["music"], Arc::new(EmptyMusic));
        let err = c
            .execute("music", r#"{"action":"play"}"#)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("нет выбранного трека"), "{err}");
    }

    #[test]
    fn recognizes_liked_phrases() {
        for q in [
            "плейлист с моими любимыми треками",
            "включи залайканные треки",
            "мои любимые",
            "liked songs",
            "мне нравится",
        ] {
            assert!(is_liked_query(q), "{q}");
        }
        for q in ["любимый подкаст", "Metallica", "мои любимые выпуски"]
        {
            assert!(!is_liked_query(q), "{q}");
        }
    }

    #[tokio::test]
    async fn liked_phrases_use_collection_instead_of_search() {
        struct Liked(std::sync::atomic::AtomicUsize);

        #[async_trait::async_trait]
        impl MusicControl for Liked {
            async fn liked(&self) -> petrovich_core::Result<String> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok("Включаю любимые треки.".into())
            }
            async fn play_search(&self, _: &str) -> petrovich_core::Result<String> {
                panic!("поиск не должен вызываться для любимых треков");
            }
            fn play(&self) -> petrovich_core::Result<()> {
                Ok(())
            }
            fn pause(&self) -> petrovich_core::Result<()> {
                Ok(())
            }
            fn resume(&self) -> petrovich_core::Result<()> {
                Ok(())
            }
            fn next(&self) -> petrovich_core::Result<()> {
                Ok(())
            }
            fn previous(&self) -> petrovich_core::Result<()> {
                Ok(())
            }
            fn status(&self) -> petrovich_core::Result<String> {
                Ok("играет".into())
            }
        }

        let liked = Arc::new(Liked(0.into()));
        let (c, _) = ctx_ui_with_music(&["music"], liked.clone());
        let r = c
            .execute(
                "music",
                r#"{"action":"play","query":"плейлист с моими любимыми треками"}"#,
            )
            .await
            .unwrap();
        assert!(r.content.contains("любимые"), "{}", r.content);
        let r = c.execute("music", r#"{"action":"liked"}"#).await.unwrap();
        assert!(r.content.contains("любимые"), "{}", r.content);
        assert_eq!(liked.0.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn timer_and_music() {
        let c = ctx(&["timer", "music"]);
        let r = c
            .execute("timer", r#"{"seconds":10,"label":"чай"}"#)
            .await
            .unwrap();
        assert!(r.content.contains("10"));
        assert_eq!(c.timers().await, 1);
        assert_eq!(
            c.execute("music", r#"{"action":"status"}"#)
                .await
                .unwrap()
                .content,
            "играет"
        );
    }

    #[tokio::test]
    async fn youtube_tool_controls_player() {
        let c = ctx(&["youtube"]);
        let r = c
            .execute("youtube", r#"{"action":"play","query":"подкаст"}"#)
            .await
            .unwrap();
        assert!(r.content.contains("подкаст"), "{}", r.content);
        assert_eq!(
            c.execute("youtube", r#"{"action":"status"}"#)
                .await
                .unwrap()
                .content,
            "Играет: тест"
        );
        assert_eq!(
            c.execute("youtube", r#"{"action":"stop"}"#)
                .await
                .unwrap()
                .content,
            "Остановлено."
        );
        assert!(c.execute("youtube", r#"{"action":"play"}"#).await.is_err());
    }

    #[tokio::test]
    async fn alarm_and_emotion_tools_work() {
        let c = ctx(&["alarm", "emotion"]);
        let r = c
            .execute("alarm", r#"{"time":"07:30","label":"подъём"}"#)
            .await
            .unwrap();
        assert!(r.content.contains("07:30"), "{}", r.content);
        assert_eq!(c.alarms().await, 1);
        let l = c.execute("alarm", r#"{"action":"list"}"#).await.unwrap();
        assert!(l.content.contains("07:30"), "{}", l.content);
        let x = c
            .execute("alarm", r#"{"action":"cancel","id":1}"#)
            .await
            .unwrap();
        assert!(x.content.contains("отменён"));
        assert_eq!(c.alarms().await, 0);
        let e = c.execute("emotion", r#"{"name":"happy"}"#).await.unwrap();
        assert!(e.content.contains("happy"));
        assert!(c.execute("alarm", r#"{"time":"25:00"}"#).await.is_err());
    }

    #[tokio::test]
    async fn volume_tool_emits_ui_event() {
        let (c, mut ui) = ctx_ui(&["volume", "emotion"]);
        let v = c
            .execute("volume", r#"{"action":"set","value":55}"#)
            .await
            .unwrap();
        assert!(v.content.contains("55%"));
        assert!(matches!(ui.recv().await, Some(UiEvent::Volume(55))));
        c.execute("emotion", r#"{"name":"calm"}"#).await.unwrap();
        assert!(matches!(
            ui.recv().await,
            Some(UiEvent::Emotion(Emotion::Calm))
        ));
    }

    #[tokio::test]
    async fn bluetooth_tool_is_wired_to_bluez() {
        let c =
            ctx(&["bluetooth"]).with_bluetooth(Bluetooth::fake(|args| {
                assert_eq!(args, ["show"]);
                Ok("Controller 00:11 (public)\n\tAlias: Тест\n\tPowered: yes\n\tDiscoverable: no\n"
                .into())
            }));
        assert!(c
            .definitions()
            .iter()
            .any(|d| d.function.name == "bluetooth"));
        let r = c
            .execute("bluetooth", r#"{"action":"status"}"#)
            .await
            .unwrap();
        assert!(r.content.contains("включён"), "{}", r.content);
        assert!(c
            .execute("bluetooth", r#"{"action":"лазер"}"#)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn control_actions_are_returned() {
        let c = ctx(&["stop", "reset_dialog"]);
        assert_eq!(
            c.execute("stop", "{}").await.unwrap().control,
            Some(ControlAction::StopSpeaking)
        );
        assert_eq!(
            c.execute("reset_dialog", "{}").await.unwrap().control,
            Some(ControlAction::ResetDialog)
        );
    }

    #[tokio::test]
    async fn memory_tools_persist_facts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.json");
        let mem = Arc::new(RwLock::new(Memory::load(&path, 10, 1000, 500)));
        let c = ctx(&["remember", "forget"]).with_memory(mem);
        assert!(c
            .definitions()
            .iter()
            .any(|d| d.function.name == "remember"));
        assert_eq!(
            c.execute("remember", r#"{"text":"Любит зелёный чай"}"#)
                .await
                .unwrap()
                .content,
            "Запомнил."
        );
        assert_eq!(
            c.execute("remember", r#"{"text":"любит зелёный чай"}"#)
                .await
                .unwrap()
                .content,
            "Уже помню."
        );
        let reloaded = Memory::load(&path, 10, 1000, 500);
        assert_eq!(reloaded.facts(), &["Любит зелёный чай".to_owned()]);
        assert_eq!(
            c.execute("forget", r#"{"text":"чай"}"#)
                .await
                .unwrap()
                .content,
            "Удалено записей: 1."
        );
        assert!(Memory::load(&path, 10, 1000, 500).is_empty());
    }

    #[tokio::test]
    async fn memory_tools_require_memory() {
        let c = ctx(&["remember", "forget"]);
        assert!(c
            .definitions()
            .iter()
            .all(|d| d.function.name != "remember"));
        assert!(c.execute("remember", r#"{"text":"факт"}"#).await.is_err());
    }

    #[tokio::test]
    async fn rejects_non_object_arguments() {
        let c = ctx(&["time"]);
        for args in ["[]", "\"строка\"", "42", "true"] {
            let err = c.execute("time", args).await.unwrap_err().to_string();
            assert!(err.contains("JSON-объектом"), "{args}: {err}");
        }
    }

    #[tokio::test]
    async fn emotion_requires_name() {
        let c = ctx(&["emotion"]);
        let err = c.execute("emotion", "{}").await.unwrap_err().to_string();
        assert!(err.contains("нужен name"), "{err}");
    }

    #[tokio::test]
    async fn run_code_requires_sandbox() {
        let c = ctx(&["run_code"]);
        assert!(c
            .execute("run_code", r#"{"code":"echo hi"}"#)
            .await
            .is_err());
        assert!(c
            .definitions()
            .iter()
            .all(|d| d.function.name != "run_code"));
    }

    #[tokio::test]
    async fn weather_tool_is_available_when_configured() {
        let (url, handle) = crate::testutil::serve_once(
            200,
            "application/json",
            r#"{"current":{"temperature_2m":5.0,"weather_code":0},"daily":{"temperature_2m_max":[7.0],"temperature_2m_min":[1.0]}}"#,
        )
        .await;
        let w = crate::weather::Weather::new(url, 55.7, 37.6, "Москва", 5000, true).unwrap();
        let c = ctx(&["weather"]).with_weather(w);
        let r = c.execute("weather", "{}").await.unwrap();
        assert!(r.content.contains("Москва"));
        assert!(r.content.contains("ясно"));
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn sugar_tool_is_available_when_configured() {
        let now = chrono::Utc::now().timestamp_millis();
        let body = format!(
            r#"[{{"type":"sgv","sgv":136,"date":{},"direction":"Flat"}},
                {{"type":"sgv","sgv":135,"date":{},"direction":"Flat"}}]"#,
            now - 20 * 60_000,
            now - 5 * 60_000
        );
        let (url, handle) = crate::testutil::serve_once(200, "application/json", &body).await;
        let ns = crate::nightscout::Nightscout::new(url, "", 5000, true).unwrap();
        let c = ctx(&["sugar"]).with_nightscout(ns);
        let r = c.execute("sugar", "{}").await.unwrap();
        assert!(r.content.contains("7.5 ммоль/л"), "{}", r.content);
        assert!(r.content.contains("стабильный"), "{}", r.content);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn sugar_requires_nightscout() {
        let c = ctx(&["sugar"]);
        assert!(c.definitions().iter().all(|d| d.function.name != "sugar"));
        assert!(c.execute("sugar", "{}").await.is_err());
    }

    #[tokio::test]
    async fn web_fetch_works_with_local_server() {
        let (url, handle) = crate::testutil::serve_once(
            200,
            "text/html",
            "<html><title>T</title><body><p>Текст</p></body></html>",
        )
        .await;
        let c = ctx(&["web_fetch"]);
        let r = c
            .execute("web_fetch", &format!(r#"{{"url":"{url}"}}"#))
            .await
            .unwrap();
        assert!(r.content.contains("Текст"));
        handle.await.unwrap();
    }

    impl ToolContext {
        async fn timers(&self) -> usize {
            self.timers.count().await
        }
        async fn alarms(&self) -> usize {
            self.alarms.count().await
        }
    }
}

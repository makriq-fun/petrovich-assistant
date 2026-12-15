//! Быстрый локальный роутер для частых однозначных команд без обращения к LLM.
//!
//! Обрабатывает время, громкость, простые таймеры и включение/выключение
//! устройств умного дома (например, «включи лампу», «выключи свет»). Если
//! фраза сложнее или устройство требует уточнения — возвращает `None`, и ход
//! идёт в LLM обычным путём.

use chrono::{Datelike, Local, Timelike};
use petrovich_tools::ToolContext;

pub struct LocalReply {
    pub spoken: String,
    pub is_command: bool,
    pub silent_at_night: bool,
}

use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct Recent(Arc<Mutex<Option<(Instant, Action)>>>);
#[derive(Clone)]
enum Action {
    Timer(u64, Option<Instant>, &'static str),
    Volume(i32, i32),
    Light(String, serde_json::Value, i8),
    Media(&'static str, &'static str),
}
impl Recent {
    pub fn clear(&self) {
        self.0.lock().unwrap().take();
    }
    fn save(&self, action: Action) {
        *self.0.lock().unwrap() = Some((Instant::now(), action));
    }
    fn get(&self) -> Option<Action> {
        self.0
            .lock()
            .unwrap()
            .clone()
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(90))
            .map(|(_, a)| a)
    }
}
fn reply(text: impl Into<String>) -> Option<LocalReply> {
    Some(LocalReply {
        spoken: text.into(),
        is_command: true,
        silent_at_night: false,
    })
}

fn light_reply(text: &str) -> Option<LocalReply> {
    Some(LocalReply {
        spoken: text.into(),
        is_command: true,
        silent_at_night: true,
    })
}
async fn correction(norm: &str, tools: &ToolContext, recent: &Recent) -> Option<LocalReply> {
    let undo = matches!(
        norm,
        "отмени последнее действие" | "верни как было" | "отмени последнее" | "верни обратно"
    );
    let again = matches!(norm, "еще" | "еще немного" | "еще чуть чуть" | "еще разок");
    let Some(action) = recent.get() else {
        return if undo {
            reply("Нет недавнего действия для отмены.")
        } else {
            None
        };
    };
    match action {
        Action::Timer(id, previous, unit) if tools.is_tool_enabled("timer") => {
            let timers = tools.timer_manager();
            let active = timers.list().await.into_iter().find(|t| t.id == id);
            if undo || matches!(norm, "отмени таймер" | "останови таймер")
            {
                recent.clear();
                let ok = if let Some(deadline) = previous.filter(|_| undo) {
                    timers
                        .reschedule(
                            id,
                            deadline.saturating_duration_since(Instant::now()).as_secs(),
                        )
                        .await
                } else {
                    timers.cancel(id).await
                };
                return reply(if ok {
                    "Готово."
                } else {
                    "Таймер уже истёк."
                });
            }
            let tail = ["нет на ", "ой на ", "лучше на ", "на ", "нет ", "ой "]
                .iter()
                .find_map(|p| norm.strip_prefix(p))?;
            let active = active?;
            let seconds =
                parse_duration(tail).or_else(|| parse_duration(&format!("{tail} {unit}")))?;
            if timers.reschedule(id, seconds).await {
                recent.save(Action::Timer(
                    id,
                    Some(Instant::now() + Duration::from_secs(active.remaining_s)),
                    duration_unit(tail).unwrap_or(unit),
                ));
                return reply(format!(
                    "Изменил таймер на {}.",
                    format_russian_duration(seconds)
                ));
            }
            reply("Таймер уже истёк.")
        }
        Action::Volume(old, delta)
            if tools.is_tool_enabled("volume") && (undo || again && delta != 0) =>
        {
            if undo {
                recent.clear();
                set_volume(tools, recent, json!({"action":"set","value":old}), false).await
            } else {
                set_volume(
                    tools,
                    recent,
                    json!({"action":if delta>0 {"up"} else {"down"}}),
                    true,
                )
                .await
            }
        }
        Action::Media(tool, reverse) if undo => {
            recent.clear();
            reply(
                if tools
                    .execute(tool, &json!({"action":reverse}).to_string())
                    .await
                    .is_ok()
                {
                    "Готово."
                } else {
                    "Не получилось вернуть воспроизведение."
                },
            )
        }
        Action::Light(id, restore, last) if tools.is_tool_enabled("smart_home") => {
            if undo {
                recent.clear();
                return reply(
                    if tools
                        .execute("smart_home", &restore.to_string())
                        .await
                        .is_ok_and(|r| {
                            r.content.starts_with("Готово.") && !r.content.contains("Не удалось")
                        })
                    {
                        "Вернул."
                    } else {
                        "Не удалось вернуть состояние."
                    },
                );
            }
            let delta = match norm {
                "тусклее"
                | "потусклее"
                | "чуть потусклее"
                | "чуть тусклее"
                | "сделай потусклее" => -10,
                "ярче" | "поярче" | "чуть ярче" | "чуть поярче" | "сделай поярче" => {
                    10
                }
                _ if again && last != 0 => last,
                _ => return None,
            };
            let Some((id, _, Some(before))) = snapshot(tools, &id).await else {
                return reply("Не удалось узнать яркость.");
            };
            let args = json!({"action":"set","target":id,"brightness":(i16::from(before)+i16::from(delta)).clamp(1,100)});
            if !tools
                .execute("smart_home", &args.to_string())
                .await
                .is_ok_and(|r| {
                    r.content.starts_with("Готово.") && !r.content.contains("Не удалось")
                })
            {
                return reply("Не удалось изменить яркость.");
            }
            recent.save(Action::Light(
                id.clone(),
                json!({"action":"set","target":id,"brightness":before}),
                delta,
            ));
            light_reply(if delta > 0 {
                "Сделал ярче."
            } else {
                "Приглушил."
            })
        }
        _ => None,
    }
}
async fn snapshot(tools: &ToolContext, target: &str) -> Option<(String, Option<bool>, Option<u8>)> {
    tokio::time::timeout(
        Duration::from_secs(3),
        tools.smart_home()?.snapshot_target(target),
    )
    .await
    .ok()?
    .ok()
}
pub async fn try_handle(text: &str, tools: &ToolContext, recent: &Recent) -> Option<LocalReply> {
    let norm = normalize_phrase(text);
    if let Some(result) = correction(&norm, tools, recent).await {
        return Some(result);
    }
    recent.clear();
    if norm.starts_with("не ставь таймер") || norm.starts_with("не создавай таймер")
    {
        return reply("Хорошо, не ставлю.");
    }
    // 1. Текущее время.
    if is_time_query(&norm) && tools.is_tool_enabled("time") {
        let now = Local::now();
        let spoken = format!("Сейчас {:02}:{:02}.", now.hour(), now.minute());
        return Some(LocalReply {
            spoken,
            is_command: false,
            silent_at_night: false,
        });
    }

    // 2. Дата/день недели.
    if is_date_query(&norm) && tools.is_tool_enabled("time") {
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
        let spoken = format!(
            "Сегодня {}, {} {}.",
            weekdays[now.weekday().num_days_from_monday() as usize],
            now.day(),
            months[now.month0() as usize],
        );
        return Some(LocalReply {
            spoken,
            is_command: false,
            silent_at_night: false,
        });
    }

    // 3. Громкость.
    if tools.is_tool_enabled("volume") {
        if let Some(reply) = try_volume(&norm, tools, recent).await {
            return Some(reply);
        }
    }

    // 4. Простой таймер: «поставь таймер на 5 минут».
    if tools.is_tool_enabled("timer") {
        if let Some(seconds) = parse_simple_timer(&norm) {
            let id = tools.timer_manager().add(seconds, "таймер".into()).await;
            recent.save(Action::Timer(
                id,
                None,
                duration_unit(&norm).unwrap_or("минут"),
            ));
            return reply(format!(
                "Поставил таймер на {}.",
                format_russian_duration(seconds)
            ));
        }
    }
    if tools.is_tool_enabled("smart_home") {
        if let Some((power, Some(target))) = parse_simple_power(&norm) {
            // Перехватываем только если Tuya однозначно знает это устройство.
            // Иначе отдаём в LLM (например, устройством управляет плагин или
            // требуется уточнение/несколько устройств).
            if tools
                .smart_home()
                .is_some_and(|sh| sh.can_resolve_single(&target))
            {
                let (id, old) = match snapshot(tools, &target).await {
                    Some((id, p, _)) => (id, p),
                    None => (target, None),
                };
                let args = json!({"action":"set","target":id,"power":power});
                if let Ok(r) = tools.execute("smart_home", &args.to_string()).await {
                    if r.content.starts_with("Готово.") && !r.content.contains("Не удалось")
                    {
                        if let Some(old) = old {
                            recent.save(Action::Light(
                                id.clone(),
                                json!({"action":"set","target":id,"power":old}),
                                0,
                            ));
                        }
                        return light_reply(if power {
                            "Включил."
                        } else {
                            "Выключил."
                        });
                    }
                }
            }
        }
    }
    let (tool, action, reverse) = match norm.as_str() {
        "поставь музыку на паузу" | "выключи музыку" => {
            ("music", "pause", "resume")
        }
        "продолжи музыку" => ("music", "resume", "pause"),
        "поставь видео на паузу" => ("youtube", "pause", "resume"),
        "продолжи видео" => ("youtube", "resume", "pause"),
        _ => return None,
    };
    let was_playing = tools.media_active(tool);
    let result = tools
        .execute(tool, &json!({"action":action}).to_string())
        .await
        .ok()?;
    if was_playing == Some(action == "pause") {
        recent.save(Action::Media(tool, reverse));
    }
    reply(result.content)
}

pub(crate) fn normalize_phrase(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| match c {
            'ё' => 'е',
            c if c.is_alphanumeric() => c,
            _ => ' ',
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_time_query(norm: &str) -> bool {
    matches!(
        norm,
        "сколько времени"
            | "сколько сейчас времени"
            | "сколько время"
            | "сколько сейчас время"
            | "который час"
            | "подскажи время"
            | "скажи время"
            | "какое время"
            | "время"
    )
}

fn is_date_query(norm: &str) -> bool {
    matches!(
        norm,
        "какое сегодня число"
            | "какая сегодня дата"
            | "какой сегодня день"
            | "какой сегодня день недели"
            | "сегодня какое число"
    )
}

async fn set_volume(
    tools: &ToolContext,
    recent: &Recent,
    args: serde_json::Value,
    remember: bool,
) -> Option<LocalReply> {
    let old = tools
        .volume()
        .cached_percent()
        .or_else(|| tools.volume().get().ok().map(|v| v.percent));
    let result = tools.execute("volume", &args.to_string()).await.ok()?;
    if let Some(old) = old.filter(|_| remember) {
        let delta = match args["action"].as_str() {
            Some("up") => 1,
            Some("down") => -1,
            _ => 0,
        };
        recent.save(Action::Volume(old, delta));
    }
    reply(result.content)
}
async fn try_volume(norm: &str, tools: &ToolContext, recent: &Recent) -> Option<LocalReply> {
    let args = match norm {
        "громче"
        | "погромче"
        | "сделай громче"
        | "сделай погромче"
        | "прибавь громкость"
        | "прибавь звук" => json!({"action":"up"}),
        "тише" | "потише" | "сделай тише" | "сделай потише" | "убавь громкость" | "убавь звук" =>
        {
            json!({"action":"down"})
        }
        "какая громкость" | "какая сейчас громкость" => {
            return reply(
                tools
                    .execute("volume", r#"{"action":"get"}"#)
                    .await
                    .ok()?
                    .content,
            )
        }
        _ => {
            let n = ["поставь ", "установи ", "сделай "]
                .iter()
                .find_map(|p| norm.strip_prefix(p))
                .unwrap_or(norm);
            let n = n
                .strip_prefix("громкость ")
                .or_else(|| n.strip_prefix("звук "))?;
            let n = n.strip_prefix("на ").unwrap_or(n);
            let n = [" процентов", " процента", " процент"]
                .iter()
                .find_map(|p| n.strip_suffix(p))
                .unwrap_or(n);
            let pct = parse_ru_number(n).filter(|v| *v <= 100)?;
            json!({"action":"set","value":pct})
        }
    };
    set_volume(tools, recent, args, true).await
}

fn parse_simple_timer(norm: &str) -> Option<u64> {
    let tail = [
        "таймер ",
        "поставь таймер ",
        "запусти таймер ",
        "засеки таймер ",
        "установи таймер ",
        "засеки ",
    ]
    .iter()
    .find_map(|p| norm.strip_prefix(p))?;
    parse_duration(tail.strip_prefix("на ").unwrap_or(tail))
}

fn duration_unit(phrase: &str) -> Option<&'static str> {
    match phrase.split_whitespace().last()? {
        "час" | "часа" | "часов" => Some("часов"),
        "минуту" | "минуты" | "минут" | "мин" | "полчаса" => {
            Some("минут")
        }
        "секунду" | "секунды" | "секунд" | "сек" => Some("секунд"),
        _ => None,
    }
}
pub(crate) fn parse_duration(tail: &str) -> Option<u64> {
    match tail {
        "полчаса" => return Some(1800),
        "полторы минуты" => return Some(90),
        "полтора часа" => return Some(5400),
        "минуту" => return Some(60),
        "час" => return Some(3600),
        _ => {}
    }
    let (number, unit) = tail.rsplit_once(' ')?;
    let num = parse_ru_number(number)?;
    let unit = match duration_unit(unit)? {
        "секунд" => 1u64,
        "минут" => 60u64,
        "часов" => 3600u64,
        _ => return None,
    };
    let seconds = num.checked_mul(unit)?;
    (1..=86_400).contains(&seconds).then_some(seconds)
}

pub(crate) fn parse_ru_number(word: &str) -> Option<u64> {
    if let Ok(n) = word.parse::<u64>() {
        return Some(n);
    }
    if let Some((a, b)) = word.split_once(' ') {
        if b.contains(' ') {
            return None;
        }
        let tens = parse_ru_number(a)?;
        let ones = parse_ru_number(b)?;
        return ((20..=90).contains(&tens) && tens % 10 == 0 && (1..10).contains(&ones))
            .then_some(tens + ones);
    }
    Some(match word {
        "ноль" => 0,
        "одиннадцать" => 11,
        "двенадцать" => 12,
        "тринадцать" => 13,
        "четырнадцать" => 14,
        "шестнадцать" => 16,
        "семнадцать" => 17,
        "восемнадцать" => 18,
        "девятнадцать" => 19,
        "шестьдесят" => 60,
        "семьдесят" => 70,
        "восемьдесят" => 80,
        "девяносто" => 90,
        "сто" => 100,
        "один" | "одну" | "одна" => 1,
        "два" | "две" => 2,
        "три" => 3,
        "четыре" => 4,
        "пять" => 5,
        "шесть" => 6,
        "семь" => 7,
        "восемь" => 8,
        "девять" => 9,
        "десять" => 10,
        "пятнадцать" => 15,
        "двадцать" => 20,
        "тридцать" => 30,
        "сорок" => 40,

        "пятьдесят" => 50,
        _ => return None,
    })
}

pub(crate) fn parse_simple_power(norm: &str) -> Option<(bool, Option<String>)> {
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.is_empty() || words.len() > 5 || words.contains(&"не") || words.contains(&"через")
    {
        return None;
    }
    // Не перехватываем команды для музыки/видео/ПК/Bluetooth/таймеров/цвета/яркости.
    if words.iter().any(|w| {
        matches!(
            *w,
            "музыку"
                | "трек"
                | "песню"
                | "подкаст"
                | "радио"
                | "ютуб"
                | "youtube"
                | "спотифай"
                | "spotify"
                | "видео"
                | "компьютер"
                | "комп"
                | "пк"
                | "блютуз"
                | "блютус"
                | "bluetooth"
                | "таймер"
                | "будильник"
                | "яркость"
                | "цвет"
                | "теплее"
                | "холоднее"
                | "и"
                | "а"
        )
    }) {
        return None;
    }
    let power = match words[0] {
        "включи" | "вруби" | "зажги" | "вкл" | "вкли" => true,
        "выключи" | "выруби" | "погаси" | "потуши" | "выкл" => false,
        _ => return None,
    };
    let rest: Vec<&str> = words[1..]
        .iter()
        .copied()
        .filter(|w| !matches!(*w, "пожалуйста" | "плиз" | "мне"))
        .collect();
    if rest.is_empty() {
        return None;
    }
    let target = rest.join(" ");
    // Только если похоже на устройство умного дома (лампа, свет, розетка, модель вроде a61).
    let looks_like_device = rest.iter().any(|w| {
        w.starts_with("ламп")
            || w.starts_with("свет")
            || w.starts_with("люстр")
            || w.starts_with("торшер")
            || w.starts_with("розет")
            || w.starts_with("выключат")
            || w.starts_with("гирлянд")
            || w.starts_with("лент")
            || w.starts_with("кондицион")
            || w.chars().any(|c| c.is_ascii_digit())
    });
    if !looks_like_device {
        return None;
    }
    Some((power, Some(target)))
}

fn format_russian_duration(seconds: u64) -> String {
    if seconds % 3600 == 0 {
        let h = seconds / 3600;
        format!("{h} {}", plural(h, "час", "часа", "часов"))
    } else if seconds % 60 == 0 {
        let m = seconds / 60;
        format!("{m} {}", plural(m, "минуту", "минуты", "минут"))
    } else {
        format!(
            "{seconds} {}",
            plural(seconds, "секунду", "секунды", "секунд")
        )
    }
}

fn plural(n: u64, one: &'static str, few: &'static str, many: &'static str) -> &'static str {
    let m100 = n % 100;
    let m10 = n % 10;
    if (11..=19).contains(&m100) {
        many
    } else if m10 == 1 {
        one
    } else if (2..=4).contains(&m10) {
        few
    } else {
        many
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_lamp_and_ignores_music_or_pc() {
        assert_eq!(
            parse_simple_power("включи лампу"),
            Some((true, Some("лампу".into())))
        );
        assert_eq!(
            parse_simple_power("выключи лампу пожалуйста"),
            Some((false, Some("лампу".into())))
        );
        assert_eq!(
            parse_simple_power("включи a61"),
            Some((true, Some("a61".into())))
        );
        assert_eq!(
            parse_simple_power("включи свет"),
            Some((true, Some("свет".into())))
        );
        assert_eq!(parse_simple_power("включи музыку"), None);
        assert_eq!(parse_simple_power("включи компьютер"), None);
        assert_eq!(parse_simple_power("включи лампу и поставь таймер"), None);
    }

    #[test]
    fn parses_simple_timers() {
        assert_eq!(parse_simple_timer("поставь таймер на 5 минут"), Some(300));
        assert_eq!(parse_simple_timer("таймер на одну минуту"), Some(60));
        assert_eq!(parse_simple_timer("таймер на 30 секунд"), Some(30));
        assert_eq!(parse_simple_timer("таймер на сорок пять минут"), Some(2700));
        for phrase in [
            "не ставь таймер на 5 минут",
            "уже есть таймер на 5 минут",
            "останови таймер на 5 минут",
            "отмени таймер",
        ] {
            assert_eq!(parse_simple_timer(phrase), None);
        }
        assert_eq!(parse_simple_timer("поставь таймер на 5 минут на чай"), None);
    }
}

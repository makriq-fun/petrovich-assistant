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
}

/// Пытается выполнить простую команду локально. Возвращает `None`, если фразу
/// лучше передать в LLM.
pub async fn try_handle(text: &str, tools: &ToolContext) -> Option<LocalReply> {
    let norm = normalize_phrase(text);
    if norm.is_empty() {
        return None;
    }

    // 1. Текущее время.
    if is_time_query(&norm) && tools.is_tool_enabled("time") {
        let now = Local::now();
        let spoken = format!("Сейчас {:02}:{:02}.", now.hour(), now.minute());
        return Some(LocalReply {
            spoken,
            is_command: true,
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
            is_command: true,
        });
    }

    // 3. Громкость.
    if tools.is_tool_enabled("volume") {
        if let Some(reply) = try_volume(&norm, tools).await {
            return Some(reply);
        }
    }

    // 4. Простой таймер: «поставь таймер на 5 минут».
    if tools.is_tool_enabled("timer") {
        if let Some(seconds) = parse_simple_timer(&norm) {
            let args = serde_json::json!({
                "action": "add",
                "seconds": seconds,
                "label": "таймер"
            });
            if tools.execute("timer", &args.to_string()).await.is_ok() {
                return Some(LocalReply {
                    spoken: format!("Поставил таймер на {}.", format_russian_duration(seconds)),
                    is_command: true,
                });
            }
        }
    }

    // 5. Простое включение/выключение умного дома («включи лампу», «выключи свет», «включи A61»).
    if tools.is_tool_enabled("smart_home") {
        if let Some((power, target)) = parse_simple_power(&norm) {
            if let Some(sh) = tools.smart_home() {
                match sh.quick_power(target.as_deref(), power).await {
                    Ok(msg) if msg.starts_with("Готово.") => {
                        let spoken = if power {
                            "Включил.".to_owned()
                        } else {
                            "Выключил.".to_owned()
                        };
                        return Some(LocalReply {
                            spoken,
                            is_command: true,
                        });
                    }
                    Ok(_) | Err(_) => {
                        // Неоднозначность или особая команда — отдаём LLM для уточнения.
                        return None;
                    }
                }
            }
        }
    }

    None
}

fn normalize_phrase(text: &str) -> String {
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

async fn try_volume(norm: &str, tools: &ToolContext) -> Option<LocalReply> {
    if matches!(
        norm,
        "громче"
            | "погромче"
            | "сделай громче"
            | "сделай погромче"
            | "прибавь громкость"
            | "прибавь звук"
    ) {
        let res = tools.execute("volume", r#"{"action":"up"}"#).await.ok()?;
        return Some(LocalReply {
            spoken: res.content,
            is_command: true,
        });
    }
    if matches!(
        norm,
        "тише" | "потише" | "сделай тише" | "сделай потише" | "убавь громкость" | "убавь звук"
    ) {
        let res = tools.execute("volume", r#"{"action":"down"}"#).await.ok()?;
        return Some(LocalReply {
            spoken: res.content,
            is_command: true,
        });
    }
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.len() <= 5
        && words.iter().any(|w| matches!(*w, "громкость" | "звук"))
        && !words
            .iter()
            .any(|w| matches!(*w, "какая" | "сколько" | "проверь"))
    {
        for w in &words {
            if let Ok(pct) = w.parse::<i32>() {
                if (0..=100).contains(&pct) {
                    let args = serde_json::json!({"action": "set", "percent": pct});
                    let res = tools.execute("volume", &args.to_string()).await.ok()?;
                    return Some(LocalReply {
                        spoken: res.content,
                        is_command: true,
                    });
                }
            }
        }
    }
    None
}

fn parse_simple_timer(norm: &str) -> Option<u64> {
    let words: Vec<&str> = norm.split_whitespace().collect();
    let timer_pos = words.iter().position(|&w| w == "таймер")?;
    // Не перехватываем отмену, список или именованные сложные запросы.
    if words.iter().any(|w| {
        matches!(
            *w,
            "отмени" | "удали" | "убери" | "список" | "сколько" | "какие" | "будильник"
        )
    }) {
        return None;
    }
    // Проверяем только простые формы: «[поставь/засеки] таймер на <число> <единица>».
    if timer_pos > 2 {
        return None;
    }
    let tail = &words[timer_pos + 1..];
    let tail = if tail.first() == Some(&"на") {
        &tail[1..]
    } else {
        tail
    };
    if tail.len() != 2 {
        return None;
    }
    let num = parse_ru_number(tail[0])?;
    let unit = match tail[1] {
        "секунду" | "секунды" | "секунд" | "сек" => 1u64,
        "минуту" | "минуты" | "минут" | "мин" => 60u64,
        "час" | "часа" | "часов" => 3600u64,
        _ => return None,
    };
    let seconds = num.checked_mul(unit)?;
    (1..=86_400).contains(&seconds).then_some(seconds)
}

fn parse_ru_number(word: &str) -> Option<u64> {
    if let Ok(n) = word.parse::<u64>() {
        return Some(n);
    }
    Some(match word {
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
        "сорок пять" => 45,
        "пятьдесят" => 50,
        _ => return None,
    })
}

fn parse_simple_power(norm: &str) -> Option<(bool, Option<String>)> {
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.is_empty() || words.len() > 5 {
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
        assert_eq!(parse_simple_timer("отмени таймер"), None);
        assert_eq!(parse_simple_timer("поставь таймер на 5 минут на чай"), None);
    }
}

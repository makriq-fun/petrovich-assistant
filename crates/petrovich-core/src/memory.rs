//! Долговременная память: короткие факты, переживающие сброс диалога и
//! перезапуск демона.
//!
//! Поддерживает закреплённые факты (`pinned`) и обычные (`facts`). Закреплённые
//! (имя, город, псевдонимы устройств умного дома, важные предпочтения) не
//! вытесняются потоком мелких заметок и всегда попадают в системный промпт
//! первыми. Запись идёт атомарно через [`crate::jsonfile::write_atomic`] с
//! правами `0600`.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::chat::{ChatMessage, Role};
use crate::jsonfile;

/// Общая память для демона и инструментов.
pub type SharedMemory = Arc<RwLock<Memory>>;

#[derive(Debug, Error)]
pub enum MemoryError {
    #[error("пустая запись")]
    Empty,
    #[error("запись длиннее {0} символов")]
    TooLong(usize),
    #[error("ошибка ввода-вывода: {0}")]
    Io(#[from] std::io::Error),
    #[error("ошибка сериализации: {0}")]
    Serialize(#[from] serde_json::Error),
}

#[derive(Debug, Serialize, Deserialize)]
struct MemoryFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    pinned: Vec<String>,
    #[serde(default)]
    facts: Vec<String>,
}

fn default_version() -> u32 {
    2
}

pub struct Memory {
    path: PathBuf,
    pinned: Vec<String>,
    facts: Vec<String>,
    max_entries: usize,
    max_chars: usize,
    prompt_chars: usize,
}

impl Memory {
    /// Читает файл, если он есть. Повреждённый файл не считается фатальным:
    /// предупреждение в журнал и пустая память.
    pub fn load(
        path: impl Into<PathBuf>,
        max_entries: usize,
        max_chars: usize,
        prompt_chars: usize,
    ) -> Self {
        let path = path.into();
        let mut memory = Self {
            path,
            pinned: Vec::new(),
            facts: Vec::new(),
            max_entries: max_entries.max(1),
            max_chars: max_chars.max(1),
            prompt_chars: prompt_chars.min(max_chars),
        };
        match fs::read(&memory.path) {
            Ok(bytes) => match serde_json::from_slice::<MemoryFile>(&bytes) {
                Ok(file) => {
                    memory.pinned = file.pinned;
                    memory.facts = file.facts;
                }
                Err(e) => tracing::warn!("память {}: {e}", memory.path.display()),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("память {}: {e}", memory.path.display()),
        }
        memory.sanitize();
        memory
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Закреплённые факты (не вытесняются обычными).
    pub fn pinned(&self) -> &[String] {
        &self.pinned
    }

    /// Обычные факты.
    pub fn facts(&self) -> &[String] {
        &self.facts
    }

    /// Все факты: сначала закреплённые (`true`), затем обычные (`false`).
    pub fn all_entries(&self) -> Vec<(bool, String)> {
        let mut out = Vec::with_capacity(self.len());
        for f in &self.pinned {
            out.push((true, f.clone()));
        }
        for f in &self.facts {
            out.push((false, f.clone()));
        }
        out
    }

    pub fn len(&self) -> usize {
        self.pinned.len() + self.facts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pinned.is_empty() && self.facts.is_empty()
    }

    /// Обновляет лимиты (например, при горячей перезагрузке конфигурации).
    pub fn update_limits(&mut self, max_entries: usize, max_chars: usize, prompt_chars: usize) {
        self.max_entries = max_entries.max(1);
        self.max_chars = max_chars.max(1);
        self.prompt_chars = prompt_chars.min(self.max_chars);
        self.sanitize();
    }

    /// Добавляет факт. Важные категории (имя, город, псевдонимы умного дома)
    /// автоматически закрепляются.
    pub fn add(&mut self, text: &str) -> Result<bool, MemoryError> {
        let auto_pin = should_auto_pin(text);
        self.add_pinned(text, auto_pin)
    }

    /// Добавляет факт с явным признаком закрепления.
    /// `Ok(false)` — такой факт уже существует (с тем же или более высоким приоритетом).
    pub fn add_pinned(&mut self, text: &str, pinned: bool) -> Result<bool, MemoryError> {
        let text = normalize(text);
        if text.is_empty() {
            return Err(MemoryError::Empty);
        }
        if text.chars().count() > self.max_chars {
            return Err(MemoryError::TooLong(self.max_chars));
        }
        let key = text.to_lowercase();
        let in_pinned = self.pinned.iter().any(|f| f.to_lowercase() == key);
        if in_pinned {
            return Ok(false);
        }
        let in_facts = self.facts.iter().position(|f| f.to_lowercase() == key);
        if !pinned && in_facts.is_some() {
            return Ok(false);
        }

        let mut next_pinned = self.pinned.clone();
        let mut next_facts = self.facts.clone();
        if let Some(pos) = in_facts {
            next_facts.remove(pos);
        }
        // Если добавляется новый факт про город — вытесняем старый.
        if is_city_fact(&text) {
            next_pinned.retain(|f| !is_city_fact(f));
            next_facts.retain(|f| !is_city_fact(f));
        }
        if pinned {
            next_pinned.push(text);
        } else {
            next_facts.push(text);
        }
        enforce_limits(
            &mut next_pinned,
            &mut next_facts,
            self.max_entries,
            self.max_chars,
        );
        self.persist(&next_pinned, &next_facts)?;
        self.pinned = next_pinned;
        self.facts = next_facts;
        Ok(true)
    }

    /// Редактирование выбранного факта в панели без поиска по подстроке.
    pub fn edit_exact(
        &mut self,
        old: &str,
        text: Option<&str>,
        pin: bool,
    ) -> Result<bool, MemoryError> {
        let mut pinned = self.pinned.clone();
        let mut facts = self.facts.clone();
        if !pinned.iter().chain(&facts).any(|s| s == old) {
            return Ok(false);
        }
        pinned.retain(|s| s != old);
        facts.retain(|s| s != old);
        if let Some(text) = text {
            let text = normalize(text);
            if text.is_empty() {
                return Err(MemoryError::Empty);
            }
            if text.chars().count() > self.max_chars {
                return Err(MemoryError::TooLong(self.max_chars));
            }
            if pinned
                .iter()
                .chain(&facts)
                .any(|s| s.to_lowercase() == text.to_lowercase())
            {
                return Ok(false);
            }
            if pin {
                pinned.push(text)
            } else {
                facts.push(text)
            }
            enforce_limits(&mut pinned, &mut facts, self.max_entries, self.max_chars);
        }
        self.persist(&pinned, &facts)?;
        self.pinned = pinned;
        self.facts = facts;
        Ok(true)
    }

    /// Закрепляет существующие обычные факты, содержащие `needle`.
    pub fn pin(&mut self, needle: &str) -> Result<usize, MemoryError> {
        let needle = normalize(needle).to_lowercase();
        if needle.is_empty() {
            return Err(MemoryError::Empty);
        }
        let mut next_pinned = self.pinned.clone();
        let mut next_facts = Vec::with_capacity(self.facts.len());
        let mut moved = 0usize;
        for f in &self.facts {
            if f.to_lowercase().contains(&needle) {
                next_pinned.push(f.clone());
                moved += 1;
            } else {
                next_facts.push(f.clone());
            }
        }
        if moved == 0 {
            return Ok(0);
        }
        self.persist(&next_pinned, &next_facts)?;
        self.pinned = next_pinned;
        self.facts = next_facts;
        Ok(moved)
    }

    /// Снимает закрепление с фактов, содержащих `needle`.
    pub fn unpin(&mut self, needle: &str) -> Result<usize, MemoryError> {
        let needle = normalize(needle).to_lowercase();
        if needle.is_empty() {
            return Err(MemoryError::Empty);
        }
        let mut next_pinned = Vec::with_capacity(self.pinned.len());
        let mut next_facts = self.facts.clone();
        let mut moved = 0usize;
        for f in &self.pinned {
            if f.to_lowercase().contains(&needle) {
                next_facts.push(f.clone());
                moved += 1;
            } else {
                next_pinned.push(f.clone());
            }
        }
        if moved == 0 {
            return Ok(0);
        }
        enforce_limits(
            &mut next_pinned,
            &mut next_facts,
            self.max_entries,
            self.max_chars,
        );
        self.persist(&next_pinned, &next_facts)?;
        self.pinned = next_pinned;
        self.facts = next_facts;
        Ok(moved)
    }

    /// Удаляет факты, содержащие `needle` (без учёта регистра). Пустая
    /// строка очищает всю память.
    pub fn forget(&mut self, needle: &str) -> Result<usize, MemoryError> {
        let needle = normalize(needle);
        let (next_pinned, next_facts) = if needle.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let needle = needle.to_lowercase();
            (
                self.pinned
                    .iter()
                    .filter(|f| !f.to_lowercase().contains(&needle))
                    .cloned()
                    .collect(),
                self.facts
                    .iter()
                    .filter(|f| !f.to_lowercase().contains(&needle))
                    .cloned()
                    .collect(),
            )
        };
        let removed =
            (self.pinned.len() + self.facts.len()) - (next_pinned.len() + next_facts.len());
        if removed == 0 {
            return Ok(0);
        }
        self.persist(&next_pinned, &next_facts)?;
        self.pinned = next_pinned;
        self.facts = next_facts;
        Ok(removed)
    }

    /// Фрагмент для системного промпта: сначала все закреплённые факты, затем
    /// самые свежие обычные в пределах `prompt_chars`.
    pub fn prompt_fragment(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut pinned_lines = Vec::new();
        let mut used = 0usize;
        for fact in &self.pinned {
            let line = format!("- {fact}");
            let len = line.chars().count() + 1;
            if used + len > self.prompt_chars {
                if pinned_lines.is_empty() && self.prompt_chars > 4 {
                    let truncated: String = line
                        .chars()
                        .take(self.prompt_chars.saturating_sub(1))
                        .collect();
                    pinned_lines.push(format!("{truncated}…"));
                }
                break;
            }
            used += len;
            pinned_lines.push(line);
        }

        let mut regular_lines = Vec::new();
        for fact in self.facts.iter().rev() {
            let line = format!("- {fact}");
            let len = line.chars().count() + 1;
            if used + len > self.prompt_chars {
                if pinned_lines.is_empty() && regular_lines.is_empty() && self.prompt_chars > 4 {
                    let truncated: String = line
                        .chars()
                        .take(self.prompt_chars.saturating_sub(1))
                        .collect();
                    regular_lines.push(format!("{truncated}…"));
                }
                break;
            }
            used += len;
            regular_lines.push(line);
        }
        regular_lines.reverse();

        if pinned_lines.is_empty() && regular_lines.is_empty() {
            return None;
        }
        let mut out = String::from("Долговременная память (факты о пользователе):\n");
        if !pinned_lines.is_empty() {
            if !regular_lines.is_empty() {
                out.push_str("Закреплено:\n");
            }
            out.push_str(&pinned_lines.join("\n"));
            if !regular_lines.is_empty() {
                out.push('\n');
            }
        }
        if !regular_lines.is_empty() {
            if !pinned_lines.is_empty() {
                out.push_str("Недавнее:\n");
            }
            out.push_str(&regular_lines.join("\n"));
        }
        Some(out)
    }

    /// Дописывает факты в системное сообщение или создаёт его.
    pub fn inject(&self, messages: &mut Vec<ChatMessage>) {
        let Some(fragment) = self.prompt_fragment() else {
            return;
        };
        if let Some(system) = messages.iter_mut().find(|m| m.role == Role::System) {
            let mut content = system.content.take().unwrap_or_default();
            if !content.trim().is_empty() {
                content.push_str("\n\n");
            }
            content.push_str(&fragment);
            system.content = Some(content);
        } else {
            messages.insert(0, ChatMessage::system(fragment));
        }
    }

    /// Запоминает город как закреплённый канонический факт «Город: X», заменяя прежний.
    pub fn set_city(&mut self, city: &str) -> Result<bool, MemoryError> {
        let city = normalize(city);
        let city = extract_city(&city).unwrap_or(city);
        let city = city
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != ' ')
            .to_owned();
        if city.is_empty() {
            return Err(MemoryError::Empty);
        }
        let city = city.chars().take(80).collect::<String>();
        let existing = self.city();
        if existing
            .as_deref()
            .is_some_and(|c| c.to_lowercase() == city.to_lowercase())
        {
            return Ok(false);
        }
        let mut next_pinned: Vec<String> = self
            .pinned
            .iter()
            .filter(|f| !is_city_fact(f))
            .cloned()
            .collect();
        let mut next_facts: Vec<String> = self
            .facts
            .iter()
            .filter(|f| !is_city_fact(f))
            .cloned()
            .collect();
        next_pinned.push(format!("Город: {city}"));
        enforce_limits(
            &mut next_pinned,
            &mut next_facts,
            self.max_entries,
            self.max_chars,
        );
        self.persist(&next_pinned, &next_facts)?;
        self.pinned = next_pinned;
        self.facts = next_facts;
        Ok(true)
    }

    /// Город из памяти. Понимает каноническую запись и распространённые
    /// формулировки «живу в …», «переехал в …».
    pub fn city(&self) -> Option<String> {
        self.facts
            .iter()
            .rev()
            .chain(self.pinned.iter().rev())
            .find_map(|f| city_from_fact(f))
    }

    /// Удаляет прежние записи о городе (при переезде).
    pub fn forget_city(&mut self) -> Result<usize, MemoryError> {
        let before = self.len();
        let next_pinned: Vec<String> = self
            .pinned
            .iter()
            .filter(|f| !is_city_fact(f))
            .cloned()
            .collect();
        let next_facts: Vec<String> = self
            .facts
            .iter()
            .filter(|f| !is_city_fact(f))
            .cloned()
            .collect();
        let removed = before - (next_pinned.len() + next_facts.len());
        if removed > 0 {
            self.persist(&next_pinned, &next_facts)?;
            self.pinned = next_pinned;
            self.facts = next_facts;
        }
        Ok(removed)
    }

    /// Извлекает пользовательские псевдонимы устройств умного дома из памяти.
    /// Понимает форматы: «Умный дом: лампа -> A61», «Лампа — это A61»,
    /// «Основная лампа: A61», «лампа = A61».
    pub fn smart_home_aliases(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for fact in self.pinned.iter().chain(self.facts.iter()) {
            if let Some((alias, target)) = parse_smart_home_alias(fact) {
                out.insert(alias, target);
            }
        }
        out
    }

    /// Извлекает устройство умного дома по умолчанию из памяти, если задано.
    pub fn default_smart_home_device(&self) -> Option<String> {
        self.facts
            .iter()
            .rev()
            .chain(self.pinned.iter().rev())
            .find_map(|f| parse_default_device(f))
    }

    fn sanitize(&mut self) {
        let mut pinned = Vec::new();
        let mut facts = Vec::new();
        for raw in std::mem::take(&mut self.pinned) {
            let text = normalize(&raw);
            if text.is_empty() || text.chars().count() > self.max_chars {
                continue;
            }
            if pinned
                .iter()
                .any(|f: &String| f.to_lowercase() == text.to_lowercase())
            {
                continue;
            }
            pinned.push(text);
        }
        for raw in std::mem::take(&mut self.facts) {
            let text = normalize(&raw);
            if text.is_empty() || text.chars().count() > self.max_chars {
                continue;
            }
            let key = text.to_lowercase();
            if pinned.iter().any(|f| f.to_lowercase() == key)
                || facts.iter().any(|f: &String| f.to_lowercase() == key)
            {
                continue;
            }
            facts.push(text);
        }
        enforce_limits(&mut pinned, &mut facts, self.max_entries, self.max_chars);
        self.pinned = pinned;
        self.facts = facts;
    }

    fn persist(&self, pinned: &[String], facts: &[String]) -> Result<(), MemoryError> {
        let file = MemoryFile {
            version: default_version(),
            pinned: pinned.to_vec(),
            facts: facts.to_vec(),
        };
        jsonfile::write_atomic(&self.path, &file).map_err(|e| match e {
            crate::Error::Io(io) => MemoryError::Io(io),
            other => MemoryError::Io(std::io::Error::other(other.to_string())),
        })
    }
}

fn enforce_limits(
    pinned: &mut Vec<String>,
    facts: &mut Vec<String>,
    max_entries: usize,
    max_chars: usize,
) {
    while pinned.len() + facts.len() > max_entries {
        if !facts.is_empty() {
            facts.remove(0);
        } else if !pinned.is_empty() {
            pinned.remove(0);
        } else {
            break;
        }
    }
    while chars(pinned) + chars(facts) > max_chars {
        if !facts.is_empty() {
            facts.remove(0);
        } else if !pinned.is_empty() {
            pinned.remove(0);
        } else {
            break;
        }
    }
}

/// Факты, которые критично сохранять постоянно (имя, город, псевдонимы устройств).
fn should_auto_pin(text: &str) -> bool {
    let lower = normalize(text).to_lowercase();
    is_city_fact(&lower)
        || parse_smart_home_alias(text).is_some()
        || parse_default_device(text).is_some()
        || [
            "имя:",
            "зовут ",
            "меня зовут ",
            "пользователя зовут ",
            "умный дом:",
        ]
        .iter()
        .any(|p| lower.starts_with(p))
}

fn parse_smart_home_alias(fact: &str) -> Option<(String, String)> {
    let trimmed = normalize(fact);
    let lower = trimmed.to_lowercase();
    let body = if let Some(rest) = lower.strip_prefix("умный дом:") {
        let skip = trimmed.len() - rest.len();
        trimmed[skip..].trim()
    } else if let Some(rest) = lower.strip_prefix("основная лампа:") {
        let skip = trimmed.len() - rest.len();
        let target = clean_device_name(&trimmed[skip..]);
        if !target.is_empty() {
            return Some(("лампа".to_owned(), target));
        }
        return None;
    } else if let Some(rest) = lower.strip_prefix("лампа:") {
        let skip = trimmed.len() - rest.len();
        let target = clean_device_name(&trimmed[skip..]);
        if !target.is_empty() {
            return Some(("лампа".to_owned(), target));
        }
        return None;
    } else {
        trimmed.as_str()
    };

    for sep in ["->", "→", " — это ", " - это ", " — ", " = ", "="] {
        if let Some((left, right)) = body.split_once(sep) {
            let alias = left
                .trim()
                .trim_matches(|c: char| matches!(c, '«' | '»' | '"' | '\''))
                .to_lowercase();
            let target = clean_device_name(right);
            if !alias.is_empty()
                && !target.is_empty()
                && alias.chars().count() <= 40
                && target.chars().count() <= 80
                && (lower.starts_with("умный дом:")
                    || alias.contains("ламп")
                    || alias.contains("свет")
                    || alias.contains("люстр")
                    || alias.contains("торшер")
                    || alias.contains("розет")
                    || alias.contains("выключат")
                    || alias.contains("кондицион")
                    || alias.contains("штор"))
            {
                return Some((alias, target));
            }
        }
    }
    None
}

fn parse_default_device(fact: &str) -> Option<String> {
    let trimmed = normalize(fact);
    let lower = trimmed.to_lowercase();
    for prefix in [
        "устройство по умолчанию:",
        "умный дом по умолчанию:",
        "основное устройство:",
        "основная лампа:",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let skip = trimmed.len() - rest.len();
            let target = clean_device_name(&trimmed[skip..]);
            if !target.is_empty() {
                return Some(target);
            }
        }
    }
    None
}

fn clean_device_name(raw: &str) -> String {
    raw.trim()
        .trim_end_matches(['.', ',', ';', '!', '?'])
        .trim_matches(|c: char| matches!(c, '«' | '»' | '"' | '\''))
        .trim()
        .to_owned()
}

/// Добавляет память в системное сообщение под общей блокировкой.
pub fn inject_shared(memory: &SharedMemory, messages: &mut Vec<ChatMessage>) {
    let guard = memory.read().unwrap_or_else(|e| e.into_inner());
    guard.inject(messages);
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Публичный разбор «Город: X» / «живу в X» — инструмент remember
/// использует его, чтобы не завести второй формат города.
pub fn extract_city(text: &str) -> Option<String> {
    city_from_fact(text)
}

fn is_city_fact(fact: &str) -> bool {
    city_from_fact(fact).is_some()
}

/// Достаёт город из факта памяти. Каноническая запись — «Город: X».
fn city_from_fact(fact: &str) -> Option<String> {
    let lower = fact.to_lowercase();
    for prefix in [
        "город:",
        "город ",
        "мой город:",
        "мой город ",
        "я живу в ",
        "живу в ",
        "я переехал в ",
        "я переехала в ",
        "переехал в ",
        "переехала в ",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let _ = rest;
            let city = fact
                .chars()
                .skip(prefix.chars().count())
                .collect::<String>();
            let city = clean_city(&city);
            if !city.is_empty() {
                return Some(city);
            }
        }
    }
    None
}

fn clean_city(raw: &str) -> String {
    let raw = raw.trim().trim_end_matches(['.', ',', ';', '!', '?']);
    // «живу в Москве», «переехал в Казань»: приводим типичные падежные
    // окончания к именительному. Названия без окончания не трогаем.
    let mut city = raw.to_owned();
    let lower = city.to_lowercase();
    let replacement = if lower.ends_with("ии") {
        None
    } else if lower.ends_with('е') {
        Some('а')
    } else if lower.ends_with('и') {
        Some('ь')
    } else if lower.ends_with('у') {
        Some('а')
    } else {
        None
    };
    if let Some(last) = replacement {
        if city.chars().count() > 4 {
            city.pop();
            city.push(last);
        }
    }
    city.trim().to_owned()
}

fn chars(facts: &[String]) -> usize {
    facts.iter().map(|f| f.chars().count()).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &std::path::Path, entries: usize, chars: usize, prompt: usize) -> Memory {
        Memory::load(dir.join("memory.json"), entries, chars, prompt)
    }

    #[test]
    fn facts_persist_and_dedupe() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = store(dir.path(), 10, 1000, 500);
        assert!(m.add("  Любит   зелёный чай ").unwrap());
        assert!(!m.add("любит зелёный чай").unwrap());
        assert_eq!(m.facts(), &["Любит зелёный чай".to_owned()]);

        let reloaded = store(dir.path(), 10, 1000, 500);
        assert_eq!(reloaded.facts(), m.facts());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(reloaded.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn bounded_by_entries_and_chars() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = store(dir.path(), 2, 20, 20);
        m.add("первый").unwrap();
        m.add("второй").unwrap();
        m.add("третий").unwrap();
        assert_eq!(m.facts(), &["второй".to_owned(), "третий".to_owned()]);
        assert!(matches!(
            m.add(&"х".repeat(21)),
            Err(MemoryError::TooLong(20))
        ));
        assert!(matches!(m.add("   "), Err(MemoryError::Empty)));
    }

    #[test]
    fn pinned_facts_survive_eviction_and_lead_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = store(dir.path(), 3, 200, 80);
        m.add_pinned("Имя: Макс", true).unwrap();
        m.add("факт один").unwrap();
        m.add("факт два").unwrap();
        m.add("факт три").unwrap();
        assert_eq!(m.pinned(), &["Имя: Макс".to_owned()]);
        assert_eq!(m.facts(), &["факт два".to_owned(), "факт три".to_owned()]);
        let frag = m.prompt_fragment().unwrap();
        assert!(frag.contains("Имя: Макс"));
        assert!(frag.contains("факт три"));
    }

    #[test]
    fn extracts_smart_home_aliases_and_default_from_memory() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = store(dir.path(), 20, 2000, 1000);
        m.add("Умный дом: лампа -> A61").unwrap();
        m.add("Основная лампа: A61").unwrap();
        assert_eq!(m.pinned().len(), 2);
        let aliases = m.smart_home_aliases();
        assert_eq!(aliases.get("лампа").map(String::as_str), Some("A61"));
        assert_eq!(m.default_smart_home_device().as_deref(), Some("A61"));
    }

    #[test]
    fn exact_edits_do_not_match_substrings() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = store(dir.path(), 10, 1000, 500);
        m.add("чай").unwrap();
        m.add("зелёный чай").unwrap();
        assert!(m.edit_exact("чай", Some("кофе"), true).unwrap());
        assert_eq!(m.pinned(), &["кофе"]);
        assert!(m.edit_exact("кофе", None, false).unwrap());
        let m = store(dir.path(), 10, 1000, 500);
        assert_eq!(m.facts(), &["зелёный чай"]);
    }

    #[test]
    fn forget_by_substring_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = store(dir.path(), 10, 1000, 500);
        m.add("Любит зелёный чай").unwrap();
        m.add("Живёт в Москве").unwrap();
        assert_eq!(m.forget("чай").unwrap(), 1);
        assert_eq!(m.facts(), &["Живёт в Москве".to_owned()]);
        assert_eq!(m.forget("Москв").unwrap(), 1);
        assert!(m.is_empty());
        m.add("Снова факт").unwrap();
        assert_eq!(m.forget("").unwrap(), 1);
        assert!(store(dir.path(), 10, 1000, 500).is_empty());
    }

    #[test]
    fn prompt_uses_newest_with_budget() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = store(dir.path(), 10, 1000, 20);
        m.add("старый факт").unwrap();
        m.add("новый факт").unwrap();
        let fragment = m.prompt_fragment().unwrap();
        assert!(fragment.contains("новый факт"));
        assert!(!fragment.contains("старый факт"));
        assert!(fragment.starts_with("Долговременная память"));
    }

    #[test]
    fn city_is_remembered_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = store(dir.path(), 10, 1000, 500);
        assert!(m.set_city("Москва").unwrap());
        assert_eq!(m.city().as_deref(), Some("Москва"));
        assert!(!m.set_city("москва").unwrap());
        assert!(m.set_city("Санкт-Петербург").unwrap());
        assert_eq!(m.city().as_deref(), Some("Санкт-Петербург"));
        assert_eq!(
            m.all_entries()
                .iter()
                .filter(|(_, f)| is_city_fact(f))
                .count(),
            1
        );
        m.add("Живу в Казани").unwrap();
        assert_eq!(m.city().as_deref(), Some("Казань"));
        assert_eq!(
            store(dir.path(), 10, 1000, 500).city().as_deref(),
            Some("Казань")
        );
    }

    #[test]
    fn inject_appends_to_system_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = store(dir.path(), 10, 1000, 200);
        m.add("Зовут Максим").unwrap();
        let mut messages = vec![ChatMessage::system("Ты — Джарвис.")];
        m.inject(&mut messages);
        assert_eq!(messages.len(), 1);
        let system = messages[0].content.as_deref().unwrap();
        assert!(system.starts_with("Ты — Джарвис."));
        assert!(system.contains("Зовут Максим"));
        assert_eq!(messages[0].role, Role::System);
    }
}

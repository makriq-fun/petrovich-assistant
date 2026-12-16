//! Общая загрузка и ротация API-ключей для провайдеров и инструментов.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::config::Secrets;

/// Набор API-ключей одного сервиса с потокобезопасной ротацией (round-robin).
/// Значения ключей скрыты от `Debug` и не попадают в журналы.
#[derive(Clone, Default)]
pub struct ApiKeys {
    keys: Arc<[String]>,
    next: Arc<AtomicUsize>,
}

impl std::fmt::Debug for ApiKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiKeys")
            .field("count", &self.keys.len())
            .finish()
    }
}

impl ApiKeys {
    /// Загружает основной ключ (`primary_env`) и запасные (`extra_envs`) из `secrets`.
    /// Пустые имена, отсутствующие переменные и повторяющиеся значения пропускаются
    /// с сохранением порядка.
    pub fn from_secrets(secrets: &Secrets, primary_env: &str, extra_envs: &[String]) -> Self {
        let mut keys = Vec::new();
        for env in std::iter::once(primary_env).chain(extra_envs.iter().map(String::as_str)) {
            let env = env.trim();
            if env.is_empty() {
                continue;
            }
            if let Some(key) = secrets.get(env).filter(|k| !k.is_empty()) {
                if !keys.iter().any(|k| k == key) {
                    keys.push(key.to_owned());
                }
            }
        }
        Self {
            keys: Arc::from(keys),
            next: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Создаёт набор из готовых значений (для тестов и локальных вызовов).
    pub fn from_values<I, S>(values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut keys = Vec::new();
        for value in values {
            let key = value.into();
            if !key.is_empty() && !keys.iter().any(|k| k == &key) {
                keys.push(key);
            }
        }
        Self {
            keys: Arc::from(keys),
            next: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Удобный конструктор для одного ключа (пустая строка даёт пустой набор).
    pub fn single(key: impl Into<String>) -> Self {
        Self::from_values(std::iter::once(key))
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn has_multiple(&self) -> bool {
        self.keys.len() > 1
    }

    /// Выбирает стартовый ключ для нового запроса (round-robin между запросами)
    /// и возвращает переборщик, гарантирующий обход всех уникальных ключей
    /// без повторений даже при параллельных запросах.
    pub fn attempt_iter(&self) -> KeyAttempt<'_> {
        let start = if self.keys.is_empty() {
            0
        } else {
            self.next.fetch_add(1, Ordering::Relaxed) % self.keys.len()
        };
        KeyAttempt {
            keys: &self.keys,
            start,
            used: 0,
        }
    }
}

/// Перебор ключей в рамках одного логического запроса.
pub struct KeyAttempt<'a> {
    keys: &'a [String],
    start: usize,
    used: usize,
}

impl<'a> KeyAttempt<'a> {
    /// Возвращает очередной ключ для попытки; после обхода всех ключей
    /// оборачивается по кругу (для временных повторов при 5xx/тайм-аутах).
    pub fn next_key(&mut self) -> Option<&'a str> {
        if self.keys.is_empty() {
            return None;
        }
        let idx = (self.start + self.used) % self.keys.len();
        self.used += 1;
        Some(&self.keys[idx])
    }

    /// Остались ли ключи, которые ещё не пробовались в этом запросе.
    pub fn has_untried(&self) -> bool {
        self.used < self.keys.len()
    }

    pub fn total(&self) -> usize {
        self.keys.len()
    }
}

/// HTTP-коды, при которых имеет смысл сразу переключиться на следующий API-ключ:
/// 429 Too Many Requests, 401 Unauthorized, 402 Payment Required, 403 Forbidden.
pub fn is_key_rotation_status(status_code: u16) -> bool {
    matches!(status_code, 401 | 402 | 403 | 429)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn secrets_with(pairs: &[(&str, &str)]) -> Secrets {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.env");
        let text: String = pairs.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
        fs::write(&path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        Secrets::load(&path).unwrap()
    }

    #[test]
    fn loads_deduplicated_keys_skipping_missing_and_empty() {
        let secrets = secrets_with(&[
            ("K1", "secret-one"),
            ("K2", ""),
            ("K3", "secret-two"),
            ("K4", "secret-one"),
        ]);
        let keys = ApiKeys::from_secrets(
            &secrets,
            " K1 ",
            &[
                "MISSING".into(),
                "K2".into(),
                "K3".into(),
                "K4".into(),
                "".into(),
            ],
        );
        assert_eq!(keys.len(), 2);
        assert!(keys.has_multiple());
        assert!(!format!("{keys:?}").contains("secret-one"));
        assert!(!format!("{keys:?}").contains("secret-two"));

        let mut it = keys.attempt_iter();
        assert!(it.has_untried());
        assert_eq!(it.next_key(), Some("secret-one"));
        assert!(it.has_untried());
        assert_eq!(it.next_key(), Some("secret-two"));
        assert!(!it.has_untried());
        assert_eq!(it.next_key(), Some("secret-one"));
    }

    #[test]
    fn round_robin_and_concurrent_attempts_cover_all_keys() {
        let keys = ApiKeys::from_values(["k1", "k2", "k3"]);
        let mut req1 = keys.attempt_iter();
        let mut req2 = keys.attempt_iter();
        let mut req3 = keys.attempt_iter();

        assert_eq!(req1.next_key(), Some("k1"));
        assert_eq!(req2.next_key(), Some("k2"));
        assert_eq!(req3.next_key(), Some("k3"));

        // Даже если между попытками стартовали другие запросы, req1
        // перебирает остальные ключи без повторов.
        assert_eq!(req1.next_key(), Some("k2"));
        assert_eq!(req1.next_key(), Some("k3"));
        assert!(!req1.has_untried());
    }

    #[test]
    fn empty_keys_behave_cleanly() {
        let keys = ApiKeys::default();
        assert!(keys.is_empty());
        assert!(!keys.has_multiple());
        let mut it = keys.attempt_iter();
        assert!(!it.has_untried());
        assert_eq!(it.next_key(), None);
    }

    #[test]
    fn recognizes_rotation_statuses() {
        for code in [401, 402, 403, 429] {
            assert!(is_key_rotation_status(code), "{code}");
        }
        for code in [200, 400, 404, 500, 502, 503] {
            assert!(!is_key_rotation_status(code), "{code}");
        }
    }
}

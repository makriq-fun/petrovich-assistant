//! Общие типы, конфигурация и протоколы petrovichd.
//!
//! Крейт намеренно не знает ни про ALSA, ни про HTTP: его можно тестировать
//! на хосте и переиспользовать в установщике и диагностике.

pub mod agents_config;
pub mod chat;
pub mod config;
pub mod errors;
pub mod events;
pub mod flac;
pub mod history;
pub mod jsonfile;
pub mod keys;
pub mod memory;
pub mod ports;
pub mod profile;
pub mod text;
pub mod wav;

pub use config::{Config, LoadedConfig, Secrets};
pub use errors::{ConfigError, Error, Result};
pub use events::{TimerEvent, UiEvent, VoiceState};
pub use keys::{ApiKeys, KeyAttempt};

/// Версия демона и протокола конфигурации.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Короткий SHA коммита сборки (или `"unknown"` без `.git`).
pub const GIT_SHA: &str = env!("PETROVICH_GIT_SHA");
/// Полный идентификатор сборки (`<version>+<sha>`).
pub const BUILD_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("PETROVICH_GIT_SHA"));
pub const CONFIG_VERSION: u32 = config::CONFIG_VERSION;

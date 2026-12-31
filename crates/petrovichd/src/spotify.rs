//! Spotify Connect внутри `petrovichd` на librespot.
//!
//! Устройство постоянно зарегистрировано в Spotify Connect, даже когда
//! музыка не играет. Звук идёт в тот же ALSA-вывод, что и TTS, через
//! собственный sink без промежуточных процессов. Поиск — через Spotify Web
//! API (токен Connect-сессии или client credentials); для сессий, вошедших
//! только access token, есть резервный поиск Tavily по ссылкам open.spotify.com.
//! librespot умеет проигрывать контекст, но не искать.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use librespot::connect::{ConnectConfig, LoadRequest, LoadRequestOptions, Spirc};
use librespot::core::authentication::Credentials;
use librespot::core::cache::Cache;
use librespot::core::config::SessionConfig;
use librespot::core::session::Session;
use librespot::playback::audio_backend::{Sink, SinkError};
use librespot::playback::config::{Bitrate, PlayerConfig};
use librespot::playback::decoder::AudioPacket;
use librespot::playback::mixer::{self, MixerConfig};
use librespot::playback::player::{Player, PlayerEvent};
use petrovich_audio::alsa::Pcm;
use petrovich_audio::volume::MediaGain;
use petrovich_core::config::{Secrets, SpotifyConfig};
use petrovich_core::ports::{MusicControl, MusicKind};

use crate::music::DeferredMusic;

struct PetrovichSink {
    pcm: Option<Pcm>,
    duck_depth: Arc<Mutex<u32>>,
    gain: MediaGain,
}

impl PetrovichSink {
    fn new(name: &str, duck_depth: Arc<Mutex<u32>>) -> Self {
        let pcm = Pcm::open(None, name, 44_100, 2, 20, false)
            .map_err(|e| tracing::warn!("spotify: ALSA {name}: {e:#}"))
            .ok();
        Self {
            pcm,
            duck_depth,
            gain: MediaGain::new(44_100),
        }
    }
}

impl Sink for PetrovichSink {
    fn start(&mut self) -> std::result::Result<(), SinkError> {
        Ok(())
    }

    fn stop(&mut self) -> std::result::Result<(), SinkError> {
        if let Some(pcm) = self.pcm.as_mut() {
            pcm.stop();
        }
        Ok(())
    }

    fn write(
        &mut self,
        packet: AudioPacket,
        converter: &mut librespot::playback::convert::Converter,
    ) -> std::result::Result<(), SinkError> {
        let Some(pcm) = self.pcm.as_mut() else {
            return Err(SinkError::NotConnected("ALSA".into()));
        };
        match packet {
            AudioPacket::Samples(samples) => {
                let mut pcm16 = converter.f64_to_s16(&samples);
                self.gain.apply_stereo(
                    &mut pcm16,
                    *self.duck_depth.lock().unwrap_or_else(|e| e.into_inner()) > 0,
                );
                pcm.write(&pcm16)
                    .map_err(|e| SinkError::OnWrite(format!("{e:#}")))
            }
            AudioPacket::Raw(bytes) => {
                // Raw приходит только с passthrough, который мы не включаем.
                let _ = bytes;
                Err(SinkError::InvalidParams("raw PCM не поддерживается".into()))
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
struct PlaybackState {
    uri: String,
    title: String,
    position_ms: u64,
    duration_ms: u64,
    playing: bool,
    play_request_id: Option<u64>,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct SavedSession {
    uri: String,
    title: String,
    position_ms: u64,
}

#[derive(Clone, Debug)]
struct Item {
    uri: String,
    name: String,
    subtitle: String,
    kind: &'static str,
    /// Для выпусков подкастов: дата публикации, чтобы выбрать последний.
    release: String,
    /// Официальный плейлист редакции Spotify (`owner.id == "spotify"`).
    official: bool,
}

struct Api {
    client: reqwest::Client,
    session: librespot::core::Session,
    client_id: String,
    client_secret: String,
    market: String,
    limit: usize,
    token: Mutex<Option<(String, Instant)>>,
    tavily_keys: petrovich_core::ApiKeys,
}

impl Api {
    fn new(
        session: librespot::core::Session,
        cfg: &SpotifyConfig,
        secret: String,
        tavily_keys: petrovich_core::ApiKeys,
    ) -> Result<Self> {
        Ok(Self {
            client: {
                let mut b = reqwest::Client::builder().timeout(Duration::from_secs(12));
                if !cfg.proxy.trim().is_empty() {
                    b = b.proxy(reqwest::Proxy::all(cfg.proxy.trim()).with_context(|| {
                        format!(
                            "Spotify API: прокси {}",
                            petrovich_core::config::redact_proxy(cfg.proxy.trim())
                        )
                    })?);
                }
                b.build().context("Spotify API: клиент")?
            },
            session,
            client_id: cfg.client_id.clone(),
            client_secret: secret,
            // В РФ Spotify закрыт с 2022 года: `market=RU` режет каталог и отдаёт мусор.
            market: {
                let m = cfg.market.trim().to_ascii_uppercase();
                if m.is_empty() || m == "AUTO" || m == "RU" {
                    "US".to_owned()
                } else {
                    m
                }
            },
            limit: cfg.search_limit.clamp(1, 20),
            token: Mutex::new(None),
            tavily_keys,
        })
    }

    /// Сначала `client_credentials` (если заданы `client_id` и `client_secret`:
    /// работает стабильно и без лишнего запроса в отключённый keymaster).
    /// Иначе пробует встроенный токен Connect-сессии.
    async fn token(&self) -> Result<String> {
        let has_app_creds = !self.client_id.trim().is_empty() && !self.client_secret.is_empty();
        if has_app_creds {
            {
                let guard = self.token.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((token, until)) = guard.as_ref() {
                    if *until > Instant::now() {
                        return Ok(token.clone());
                    }
                }
            }
            let resp = self
                .client
                .post("https://accounts.spotify.com/api/token")
                .basic_auth(&self.client_id, Some(&self.client_secret))
                .form(&[("grant_type", "client_credentials")])
                .send()
                .await
                .context("Spotify: токен")?;
            if !resp.status().is_success() {
                bail!("Spotify: токен HTTP {}", resp.status());
            }
            let v: serde_json::Value = resp.json().await.context("Spotify: токен JSON")?;
            let token = v
                .get("access_token")
                .and_then(|x| x.as_str())
                .context("Spotify: нет access_token")?
                .to_owned();
            let ttl = v
                .get("expires_in")
                .and_then(|x| x.as_u64())
                .unwrap_or(3600)
                .saturating_sub(60);
            *self.token.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((token.clone(), Instant::now() + Duration::from_secs(ttl)));
            return Ok(token);
        }
        if let Ok(token) = self.session.token_provider().get_token("").await {
            return Ok(token.access_token);
        }
        bail!(
            "Spotify: поиск недоступен. Вход по старому токену не даёт Web API токен; \
             добавьте spotify.client_id и client_secret в secrets.env \
             (Spotify Developer Dashboard → Create app)."
        );
    }

    async fn search(&self, query: &str, kind: MusicKind) -> Result<Vec<Item>> {
        match self.search_api(query, kind).await {
            Ok(items) if !items.is_empty() => return Ok(items),
            Ok(_) => {}
            Err(e) if self.tavily_keys.is_empty() => return Err(e),
            Err(e) => tracing::warn!("Spotify Web API: {e:#}; ищу через Tavily"),
        }
        self.search_tavily(query).await
    }

    async fn search_api(&self, query: &str, kind: MusicKind) -> Result<Vec<Item>> {
        let token = self.token().await?;
        let types = match kind {
            MusicKind::Track => "track",
            MusicKind::Playlist => "playlist",
            MusicKind::Album => "album",
            MusicKind::Episode => "episode",
            MusicKind::Show => "show",
            MusicKind::Auto => "track,playlist,album,episode,show",
        };
        let resp = self
            .client
            .get("https://api.spotify.com/v1/search")
            .bearer_auth(token)
            .query(&[
                ("q", query),
                ("type", types),
                ("limit", &self.limit.to_string()),
                ("market", &self.market),
            ])
            .send()
            .await
            .context("Spotify: поиск")?;
        if !resp.status().is_success() {
            bail!("Spotify: поиск HTTP {}", resp.status());
        }
        let v: serde_json::Value = resp.json().await.context("Spotify: поиск JSON")?;
        let mut items = Vec::new();
        // Отдельные блоки, чтобы не путать типы в ответе.
        if let Some(arr) = v.pointer("/tracks/items").and_then(|x| x.as_array()) {
            for it in arr {
                if let Some(item) = parse_item(it, "трек", "artists", false) {
                    items.push(item);
                }
            }
        }
        if let Some(arr) = v.pointer("/playlists/items").and_then(|x| x.as_array()) {
            for it in arr {
                if let Some(item) = parse_item(it, "плейлист", "owner", false) {
                    items.push(item);
                }
            }
        }
        if let Some(arr) = v.pointer("/albums/items").and_then(|x| x.as_array()) {
            for it in arr {
                if let Some(item) = parse_item(it, "альбом", "artists", false) {
                    items.push(item);
                }
            }
        }
        if let Some(arr) = v.pointer("/episodes/items").and_then(|x| x.as_array()) {
            for it in arr {
                if let Some(item) = parse_item(it, "выпуск", "show", true) {
                    items.push(item);
                }
            }
        }
        if let Some(arr) = v.pointer("/shows/items").and_then(|x| x.as_array()) {
            for it in arr {
                if let Some(item) = parse_item(it, "подкаст", "publisher", false) {
                    items.push(item);
                }
            }
        }
        Ok(items)
    }

    /// Резервный поиск, если вход по старому токену не даёт Web API-токен.
    /// Tavily отдаёт ссылки open.spotify.com, из которых мы берём URI.
    async fn search_tavily(&self, query: &str) -> Result<Vec<Item>> {
        if self.tavily_keys.is_empty() {
            bail!("Spotify: нет ключа Tavily для резервного поиска");
        }
        let body = serde_json::json!({
            "query": format!("site:open.spotify.com {query}"),
            "search_depth": "basic",
            "max_results": self.limit.max(10),
            "include_answer": false,
            "include_raw_content": false,
        });
        let mut attempt_keys = self.tavily_keys.attempt_iter();
        let resp = loop {
            let key = attempt_keys
                .next_key()
                .context("Spotify: нет ключа Tavily для резервного поиска")?;
            let resp = self
                .client
                .post("https://api.tavily.com/search")
                .bearer_auth(key)
                .json(&body)
                .send()
                .await
                .context("Spotify: Tavily")?;
            if resp.status().is_success() {
                break resp;
            }
            let status = resp.status();
            let code = status.as_u16();
            if (petrovich_core::keys::is_key_rotation_status(code) || matches!(code, 432 | 433))
                && attempt_keys.has_untried()
            {
                tracing::warn!("Spotify: Tavily HTTP {status}; пробую следующий ключ");
                continue;
            }
            bail!("Spotify: Tavily HTTP {status}");
        };
        let v: serde_json::Value = resp.json().await.context("Spotify: Tavily JSON")?;
        let mut items = Vec::new();
        if let Some(arr) = v.get("results").and_then(|x| x.as_array()) {
            for r in arr {
                let Some(url) = r.get("url").and_then(|x| x.as_str()) else {
                    continue;
                };
                let Some(item) =
                    item_from_web_url(url, r.get("title").and_then(|x| x.as_str()).unwrap_or(""))
                else {
                    continue;
                };
                if !items.iter().any(|i: &Item| i.uri == item.uri) {
                    items.push(item);
                }
            }
        }
        Ok(items)
    }
}

fn item_from_web_url(url: &str, raw_title: &str) -> Option<Item> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.host_str() != Some("open.spotify.com") {
        return None;
    }
    let mut segments = parsed.path_segments()?.filter(|s| !s.is_empty());
    let mut kind = None;
    let mut id = None;
    for segment in segments.by_ref() {
        let candidate = match segment {
            "track" => Some("трек"),
            "episode" => Some("выпуск"),
            "album" => Some("альбом"),
            "playlist" => Some("плейлист"),
            "show" => Some("подкаст"),
            _ => None,
        };
        if let Some(candidate) = candidate {
            kind = Some(candidate);
            id = segments.next();
            break;
        }
    }
    let kind = kind?;
    let id = id?;
    if id.len() < 10 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let name = clean_web_title(raw_title);
    if name.is_empty() {
        return None;
    }
    let subtitle = raw_title
        .split(" by ")
        .nth(1)
        .map(|s| s.split(" | ").next().unwrap_or(s).trim().to_owned())
        .unwrap_or_default();
    Some(Item {
        uri: format!(
            "spotify:{kind_id}:{id}",
            kind_id = match kind {
                "трек" => "track",
                "выпуск" => "episode",
                "альбом" => "album",
                "плейлист" => "playlist",
                _ => "show",
            }
        ),
        name,
        subtitle,
        kind,
        release: String::new(),
        official: false,
    })
}

fn clean_web_title(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some((head, _)) = s.split_once(" | Spotify") {
        s = head;
    }
    for marker in [
        " - song and lyrics by ",
        " - Song, Lyrics, and Music Video by ",
    ] {
        if let Some((head, _)) = s.split_once(marker) {
            s = head;
        }
    }
    s = s.trim_start_matches("Listen to ").trim();
    s = s.strip_suffix(" Songs").unwrap_or(s);
    s.trim().to_owned()
}

fn parse_item(
    it: &serde_json::Value,
    kind: &'static str,
    owner: &str,
    episode: bool,
) -> Option<Item> {
    let uri = it.get("uri")?.as_str()?.to_owned();
    let name = it
        .get("name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_owned();
    if name.is_empty() {
        return None;
    }
    let subtitle = if owner == "artists" {
        it.get("artists")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.get("name").and_then(|n| n.as_str()))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    } else if owner == "show" {
        it.pointer("/show/name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned()
    } else if owner == "publisher" {
        it.get("publisher")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned()
    } else {
        it.pointer("/owner/display_name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned()
    };
    let release = it
        .get("release_date")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_owned();
    let official = kind == "плейлист"
        && (it
            .pointer("/owner/id")
            .and_then(|x| x.as_str())
            .is_some_and(|id| id.eq_ignore_ascii_case("spotify"))
            || subtitle.eq_ignore_ascii_case("spotify"));
    let _ = episode;
    Some(Item {
        uri,
        name,
        subtitle,
        kind,
        release,
        official,
    })
}

/// Прямой запуск по Spotify URI (`spotify:playlist:...`) или веб-ссылке `open.spotify.com/...`.
fn parse_direct_uri(raw: &str) -> Option<Item> {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix("spotify:") {
        let mut parts = rest.split(':');
        let kind_id = parts.next()?;
        let id = parts.next()?;
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        let kind = match kind_id {
            "track" => "трек",
            "playlist" => "плейлист",
            "album" => "альбом",
            "episode" => "выпуск",
            "show" => "подкаст",
            _ => return None,
        };
        return Some(Item {
            uri: format!("spotify:{kind_id}:{id}"),
            name: String::new(),
            subtitle: String::new(),
            kind,
            release: String::new(),
            official: false,
        });
    }
    if s.contains("open.spotify.com/") {
        if let Some(mut item) = item_from_web_url(s, "Spotify") {
            item.name.clear();
            return Some(item);
        }
    }
    None
}

/// Определяет нужный тип контента по запросу (если он не задан явно) и очищает
/// поисковую строку от служебных слов вроде «плейлист», «крутой», «включи».
fn infer_kind_and_clean_query(query: &str, explicit: MusicKind) -> (MusicKind, String) {
    let mut inferred = explicit;
    let mut kept = Vec::new();
    for raw in query.split_whitespace() {
        let clean = raw
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '-')
            .to_lowercase();
        if clean.is_empty() {
            continue;
        }
        let is_playlist_word = clean.starts_with("плейлист")
            || clean.starts_with("подборк")
            || clean.starts_with("сборник")
            || matches!(clean.as_str(), "playlist" | "playlists" | "микс" | "mix");
        let is_album_word = clean.starts_with("альбом") || clean == "album";
        let is_episode_word =
            clean.starts_with("выпуск") || clean.starts_with("эпизод") || clean == "episode";
        let is_show_word =
            clean.starts_with("подкаст") || matches!(clean.as_str(), "шоу" | "podcast");
        let is_track_word = clean.starts_with("трек")
            || clean.starts_with("песн")
            || matches!(clean.as_str(), "track" | "song");

        if inferred == MusicKind::Auto {
            if is_playlist_word {
                inferred = MusicKind::Playlist;
            } else if is_album_word {
                inferred = MusicKind::Album;
            } else if is_episode_word {
                inferred = MusicKind::Episode;
            } else if is_show_word {
                inferred = MusicKind::Show;
            } else if is_track_word {
                inferred = MusicKind::Track;
            }
        }

        let is_filler = is_playlist_word
            || is_album_word
            || is_episode_word
            || is_show_word
            || is_track_word
            || matches!(
                clean.as_str(),
                "включи"
                    | "поставь"
                    | "найди"
                    | "пожалуйста"
                    | "какой-нибудь"
                    | "какую-нибудь"
                    | "какие-нибудь"
                    | "что-нибудь"
                    | "крутой"
                    | "крутую"
                    | "крутые"
                    | "классный"
                    | "классную"
                    | "хороший"
                    | "хорошую"
                    | "нормальный"
                    | "адекватный"
                    | "spotify"
                    | "спотифай"
                    | "спотифае"
                    | "на"
                    | "в"
                    | "с"
            );
        if !is_filler {
            kept.push(raw.trim_matches(|c: char| c == ',' || c == '.' || c == '!' || c == '?'));
        }
    }
    let cleaned = kept.join(" ");
    let final_query = if cleaned.trim().is_empty() {
        query.trim().to_owned()
    } else {
        cleaned
    };
    (inferred, final_query)
}

fn choose(items: &[Item], kind: MusicKind) -> Option<&Item> {
    match kind {
        MusicKind::Playlist => items
            .iter()
            .find(|i| i.kind == "плейлист" && i.official)
            .or_else(|| items.iter().find(|i| i.kind == "плейлист"))
            .or_else(|| items.first()),
        MusicKind::Album => items
            .iter()
            .find(|i| i.kind == "альбом")
            .or_else(|| items.first()),
        MusicKind::Show => items
            .iter()
            .find(|i| i.kind == "подкаст")
            .or_else(|| items.first()),
        MusicKind::Episode => {
            // «Последний выпуск»: сортируем по дате публикации, свежие первыми.
            let episodes: Vec<&Item> = items.iter().filter(|i| i.kind == "выпуск").collect();
            episodes
                .iter()
                .copied()
                .filter(|i| !i.release.is_empty())
                .max_by(|a, b| a.release.cmp(&b.release))
                .or_else(|| episodes.first().copied())
                .or_else(|| items.first())
        }
        MusicKind::Track | MusicKind::Auto => items
            .iter()
            .find(|i| i.kind == "трек")
            .or_else(|| items.iter().find(|i| i.kind == "плейлист"))
            .or_else(|| items.iter().find(|i| i.kind == "альбом"))
            .or_else(|| items.iter().find(|i| i.kind == "выпуск"))
            .or_else(|| items.first()),
    }
}

/// Специальный контекст Spotify Connect для коллекции «Мне нравится».
/// У неё нет id плейлиста — только URI с каноническим именем пользователя.
fn liked_item(username: &str) -> Option<Item> {
    if username.is_empty() {
        return None;
    }
    Some(Item {
        uri: format!("spotify:user:{username}:collection"),
        name: "Любимые треки".into(),
        subtitle: "Мне нравится".into(),
        kind: "плейлист",
        release: String::new(),
        official: true,
    })
}

pub struct Spotify {
    spirc: Arc<Spirc>,
    state: Arc<Mutex<PlaybackState>>,
    api: Api,
    /// Канонический пользователь сессии: нужен для `spotify:user:<id>:collection`.
    username: String,
    queue: Mutex<Vec<Item>>,
    /// Приглушение действует только в PCM, до ALSA. Уровень Spotify Connect
    /// принадлежит пользователю и не перезаписывается после ответа.
    duck_depth: Arc<Mutex<u32>>,
    saved: Arc<Mutex<Option<SavedSession>>>,
    saved_path: Option<std::path::PathBuf>,
    /// Выполняющаяся задача таймера сна: повторный вызов отменяет её.
    sleep_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Задача Connect завершилась: канал команд закрыт, сессия мертва.
    /// Сторож перезапускает модуль, иначе Spotify молчит до перезапуска
    /// демона.
    dead: AtomicBool,
    /// Сессия librespot: `is_invalid()` становится true, когда соединение
    /// с сервером закрылось или пропал keep-alive. Это ранний признак того,
    /// что Connect сейчас отвалится.
    session: Session,
}

impl Spotify {
    /// Запускает Spotify Connect. `Ok(None)` — модуль выключен или нет
    /// учётных данных; в этом случае ничего не инициализируется.
    pub async fn start(
        cfg: &SpotifyConfig,
        secrets: &Secrets,
        playback_pcm: String,
        saved_path: Option<std::path::PathBuf>,
        tavily_keys: petrovich_core::ApiKeys,
    ) -> Result<Option<Arc<Self>>> {
        let token = secrets.get(&cfg.access_token_env).unwrap_or("");
        let password = secrets.get(&cfg.password_env).unwrap_or("");
        let cache_dir = cfg.cache_dir.clone().unwrap_or_default();
        // /data на колонке — около 90 МБ. Два релиза и резервные копии
        // занимают больше половины, поэтому кэш ограничен 8 МБ: этого
        // хватает на несколько минут вперёд, остальное evict-ится.
        let cache = Cache::new(
            Some(cache_dir.as_path()),
            Some(cache_dir.as_path()),
            Some(cache_dir.join("files").as_path()),
            Some(8 * 1024 * 1024),
        )
        .context("Spotify: кэш")?;
        let cached = cache.credentials();
        if cached.is_none() && token.is_empty() && (cfg.username.is_empty() || password.is_empty())
        {
            tracing::warn!("Spotify включён, но нет access token, логина/пароля или кэша");
            return Ok(None);
        }
        let credentials = cached
            .or_else(|| {
                if !token.is_empty() {
                    Some(Credentials::with_access_token(token))
                } else {
                    Some(Credentials::with_password(&cfg.username, password))
                }
            })
            .context("Spotify: нет учётных данных")?;
        let mut session_cfg = SessionConfig {
            autoplay: Some(false),
            ..SessionConfig::default()
        };
        if !cfg.proxy.trim().is_empty() {
            match url::Url::parse(cfg.proxy.trim()) {
                Ok(url) if matches!(url.scheme(), "http" | "https") => {
                    session_cfg.proxy = Some(url);
                }
                Ok(_) => tracing::warn!(
                    "Spotify: librespot поддерживает только HTTP(S)-прокси; {} пропущен",
                    petrovich_core::config::redact_proxy(&cfg.proxy)
                ),
                Err(e) => tracing::warn!(
                    "Spotify: прокси {}: {e}",
                    petrovich_core::config::redact_proxy(&cfg.proxy)
                ),
            }
        }
        let session = Session::new(session_cfg, Some(cache));
        let mixer = mixer::find(None).context("Spotify: микшер")?(MixerConfig::default())
            .context("Spotify: микшер")?;
        let bitrate = match cfg.bitrate {
            96 => Bitrate::Bitrate96,
            320 => Bitrate::Bitrate320,
            _ => Bitrate::Bitrate160,
        };
        let player_cfg = PlayerConfig {
            bitrate,
            position_update_interval: Some(Duration::from_secs(1)),
            ..PlayerConfig::default()
        };
        let duck_depth = Arc::new(Mutex::new(0));
        let sink_duck = duck_depth.clone();
        let player = Player::new(
            player_cfg,
            session.clone(),
            mixer.get_soft_volume(),
            move || Box::new(PetrovichSink::new(&playback_pcm, sink_duck)),
        );
        // `ConnectConfig` по умолчанию стартует с 50% (`u16::MAX / 2`), а TTS
        // идёт в ALSA напрямую. Из-за этого музыка звучала заметно тише речи.
        // Громкость колонки должен задавать только ALSA, поэтому softmixer
        // стартует на полной шкале.
        let connect_cfg = ConnectConfig {
            name: cfg.device_name.clone(),
            initial_volume: u16::MAX,
            ..ConnectConfig::default()
        };
        let api_session = session.clone();
        let (spirc, task) = Spirc::new(
            connect_cfg,
            session,
            credentials,
            player.clone(),
            mixer.clone(),
        )
        .await
        .context("Spotify: Connect")?;
        tokio::spawn(task);
        let spirc = Arc::new(spirc);
        let state = Arc::new(Mutex::new(PlaybackState::default()));
        let username = api_session.username();
        let session_health = api_session.clone();
        let api = Api::new(
            api_session,
            cfg,
            secrets
                .get(&cfg.client_secret_env)
                .unwrap_or_default()
                .to_owned(),
            tavily_keys,
        )?;
        let saved = saved_path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok());
        let app = Arc::new(Self {
            spirc: spirc.clone(),
            state: state.clone(),
            api,
            username,
            queue: Mutex::new(Vec::new()),
            duck_depth,
            saved: Arc::new(Mutex::new(saved)),
            saved_path,
            sleep_task: Mutex::new(None),
            dead: AtomicBool::new(false),
            session: session_health,
        });
        // События плеера: название, позиция, длительность.
        let mut events = player.get_player_event_channel();
        let state_events = state.clone();
        let saved_events = app.saved.clone();
        let saved_path_events = app.saved_path.clone();
        tokio::spawn(async move {
            let mut last_saved = Instant::now();
            while let Some(ev) = events.recv().await {
                let mut st = state_events.lock().unwrap_or_else(|e| e.into_inner());
                let mut persist = false;
                match ev {
                    PlayerEvent::TrackChanged { audio_item } => {
                        st.title = audio_item.name.clone();
                        st.uri = audio_item.uri.clone();
                        st.duration_ms = u64::from(audio_item.duration_ms);
                        st.position_ms = 0;
                        persist = true;
                    }
                    PlayerEvent::Playing {
                        position_ms,
                        play_request_id,
                        ..
                    } => {
                        st.position_ms = u64::from(position_ms);
                        st.play_request_id = Some(play_request_id);
                        st.playing = true;
                    }
                    PlayerEvent::PositionChanged { position_ms, .. }
                    | PlayerEvent::PositionCorrection { position_ms, .. }
                    | PlayerEvent::Seeked { position_ms, .. } => {
                        st.position_ms = u64::from(position_ms);
                    }
                    PlayerEvent::Paused { position_ms, .. } => {
                        st.position_ms = u64::from(position_ms);
                        st.playing = false;
                        persist = true;
                    }
                    PlayerEvent::Stopped { .. }
                    | PlayerEvent::EndOfTrack { .. }
                    | PlayerEvent::Loading { .. }
                    | PlayerEvent::Unavailable { .. }
                    | PlayerEvent::SessionDisconnected { .. } => {
                        st.playing = false;
                    }
                    _ => {}
                }
                let snapshot = st.clone();
                drop(st);
                if persist || (snapshot.playing && last_saved.elapsed() >= Duration::from_secs(15))
                {
                    save_snapshot(&snapshot, &saved_events, &saved_path_events);
                    last_saved = Instant::now();
                }
                // Экран обновляет демон раз в секунду (`tick`): иначе события
                // Spotify перебивают позицию YouTube и цифры прыгают.
            }
        });
        tracing::info!("Spotify Connect: «{}» готов", cfg.device_name);
        Ok(Some(app))
    }

    fn save_session(&self) {
        let st = self.state();
        save_snapshot(&st, &self.saved, &self.saved_path);
    }

    fn load_uri(&self, item: &Item, start_ms: u32) -> Result<()> {
        let opts = LoadRequestOptions {
            start_playing: true,
            seek_to: start_ms,
            ..LoadRequestOptions::default()
        };
        let req = if matches!(item.kind, "трек" | "выпуск") {
            LoadRequest::from_tracks(vec![item.uri.clone()], opts)
        } else {
            LoadRequest::from_context_uri(item.uri.clone(), opts)
        };
        // librespot молча игнорирует Load и Play, пока устройство не активно
        // (после перезапуска демона, простоя или передачи на телефон).
        // Активация идёт в той же очереди команд, поэтому Load выполнится
        // уже на активном устройстве.
        self.spirc.activate().map_err(|e| self.spirc_err(e))?;
        self.spirc.load(req).map_err(|e| self.spirc_err(e))?;
        self.spirc.play().map_err(|e| self.spirc_err(e))?;
        Ok(())
    }

    async fn search_items(&self, query: &str, kind: MusicKind) -> Result<(MusicKind, Vec<Item>)> {
        let (effective_kind, clean_query) = infer_kind_and_clean_query(query, kind);
        tracing::info!(
            "Spotify: поиск «{clean_query}» (исходно «{query}», kind={effective_kind:?})"
        );
        let items = self.api.search(&clean_query, effective_kind).await?;
        Ok((effective_kind, items))
    }

    /// Ждёт реального события от плеера, а не только успешной отправки
    /// команды Spirc. Иначе «Включаю» звучит при проигнорированной команде.
    async fn wait_started(&self, before: &PlaybackState) -> Result<()> {
        for _ in 0..50 {
            let st = self.state();
            if st.playing && (!before.playing || st.play_request_id != before.play_request_id) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        bail!("Spotify: команда принята, но воспроизведение не началось")
    }

    fn state(&self) -> PlaybackState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Ошибка команды Spirc. «channel closed» означает, что задача Connect
    /// завершилась (обрыв сети, `unexpected shutdown`), и сессия уже мертва:
    /// помечаем модуль, чтобы сторож перезапустил его.
    fn spirc_err(&self, e: librespot::core::Error) -> petrovich_core::Error {
        if format!("{e}").contains("channel closed") {
            self.dead.store(true, Ordering::Relaxed);
        }
        core_err(e.into())
    }

    /// Сессия Connect умерла и требует перезапуска.
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed) || self.session.is_invalid()
    }
}

#[async_trait::async_trait]
impl MusicControl for Spotify {
    fn play(&self) -> petrovich_core::Result<()> {
        let st = self.state();
        if st.uri.is_empty() {
            return Err(core_err(anyhow::anyhow!(
                "Spotify: нет выбранного трека. Скажите название, исполнителя или «включи сохранённое»."
            )));
        }
        self.spirc.activate().map_err(|e| self.spirc_err(e))?;
        self.spirc.play().map_err(|e| self.spirc_err(e))
    }

    async fn resume_checked(&self) -> petrovich_core::Result<()> {
        let before = self.state();
        if before.uri.is_empty() {
            return Err(core_err(anyhow::anyhow!(
                "Spotify: нечего продолжать. Скажите название или «включи сохранённое»."
            )));
        }
        if before.playing {
            return Ok(());
        }
        self.spirc.activate().map_err(|e| self.spirc_err(e))?;
        self.spirc.play().map_err(|e| self.spirc_err(e))?;
        self.wait_started(&before).await.map_err(core_err)
    }

    async fn play_search(&self, query: &str) -> petrovich_core::Result<String> {
        self.play_search_kind(query, MusicKind::Auto).await
    }

    async fn play_search_kind(
        &self,
        query: &str,
        kind: MusicKind,
    ) -> petrovich_core::Result<String> {
        let item = if let Some(direct) = parse_direct_uri(query) {
            tracing::info!("Spotify: прямой запуск {} ({})", direct.uri, direct.kind);
            direct
        } else {
            let (effective_kind, items) = self.search_items(query, kind).await.map_err(core_err)?;
            let chosen = choose(&items, effective_kind)
                .cloned()
                .ok_or_else(|| core_err(anyhow::anyhow!("Spotify: ничего не найдено")))?;
            tracing::info!(
                "Spotify: выбран {} «{}» — {} ({})",
                chosen.kind,
                chosen.name,
                chosen.subtitle,
                chosen.uri
            );
            chosen
        };
        let before = self.state();
        self.load_uri(&item, 0).map_err(core_err)?;
        self.wait_started(&before).await.map_err(core_err)?;
        if item.name.is_empty() {
            let st = self.state();
            if !st.title.is_empty() {
                return Ok(format!("Включаю: {} ({})", st.title, item.kind));
            }
            return Ok(format!("Включаю {} ({}).", item.kind, item.uri));
        }
        let mut text = if item.subtitle.is_empty() {
            format!("Включаю: {}", item.name)
        } else {
            format!("Включаю: {} — {}", item.name, item.subtitle)
        };
        if item.kind != "трек" {
            text.push_str(&format!(" ({})", item.kind));
        }
        Ok(text)
    }

    async fn search_music(&self, query: &str, kind: MusicKind) -> petrovich_core::Result<String> {
        let (_, items) = self.search_items(query, kind).await.map_err(core_err)?;
        if items.is_empty() {
            return Ok("Spotify: ничего не найдено.".into());
        }
        let lines: Vec<String> = items
            .iter()
            .take(8)
            .enumerate()
            .map(|(i, item)| {
                let author = if item.subtitle.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", item.subtitle)
                };
                format!(
                    "{}. [{}] {}{} | uri: {}",
                    i + 1,
                    item.kind,
                    item.name,
                    author,
                    item.uri
                )
            })
            .collect();
        Ok(lines.join("\n"))
    }

    async fn liked(&self) -> petrovich_core::Result<String> {
        let item = liked_item(&self.username).ok_or_else(|| {
            core_err(anyhow::anyhow!(
                "Spotify: не знаю пользователя, коллекция «Мне нравится» недоступна"
            ))
        })?;
        let before = self.state();
        self.load_uri(&item, 0).map_err(core_err)?;
        self.wait_started(&before).await.map_err(core_err)?;
        Ok("Включаю любимые треки из «Мне нравится».".into())
    }

    fn pause(&self) -> petrovich_core::Result<()> {
        self.spirc.pause().map_err(|e| self.spirc_err(e))?;
        self.save_session();
        Ok(())
    }

    fn resume(&self) -> petrovich_core::Result<()> {
        self.play()
    }

    fn next(&self) -> petrovich_core::Result<()> {
        let next = self
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .first()
            .cloned();
        if let Some(item) = next {
            if let Ok(mut q) = self.queue.lock() {
                if !q.is_empty() {
                    q.remove(0);
                }
            }
            self.load_uri(&item, 0).map_err(core_err)?;
        } else {
            self.spirc.next().map_err(|e| self.spirc_err(e))?;
        }
        Ok(())
    }

    fn previous(&self) -> petrovich_core::Result<()> {
        self.spirc.prev().map_err(|e| self.spirc_err(e))
    }

    fn status(&self) -> petrovich_core::Result<String> {
        let st = self.state();
        if st.title.is_empty() {
            return Ok("Spotify: устройство готово, ничего не играет.".into());
        }
        let pos = st.position_ms / 1000;
        let dur = st.duration_ms / 1000;
        Ok(format!(
            "{}Spotify: {}{}",
            if st.playing { "" } else { "Пауза. " },
            st.title,
            if dur > 0 {
                format!(
                    ", {}:{:02} из {}:{:02}",
                    pos / 60,
                    pos % 60,
                    dur / 60,
                    dur % 60
                )
            } else {
                String::new()
            }
        ))
    }

    fn is_playing(&self) -> petrovich_core::Result<bool> {
        Ok(self.state().playing)
    }

    fn seek_by(&self, delta_ms: i64) -> petrovich_core::Result<()> {
        let cur = self.state().position_ms as i64;
        let target = (cur + delta_ms).max(0) as u32;
        self.spirc
            .set_position_ms(target)
            .map_err(|e| self.spirc_err(e))?;
        if let Ok(mut st) = self.state.lock() {
            st.position_ms = u64::from(target);
        }
        self.save_session();
        Ok(())
    }

    fn seek_to(&self, position_ms: u64) -> petrovich_core::Result<()> {
        let target = position_ms.min(u64::from(u32::MAX)) as u32;
        self.spirc
            .set_position_ms(target)
            .map_err(|e| self.spirc_err(e))?;
        if let Ok(mut st) = self.state.lock() {
            st.position_ms = u64::from(target);
        }
        self.save_session();
        Ok(())
    }

    async fn queue(&self, query: &str) -> petrovich_core::Result<String> {
        let item = if let Some(direct) = parse_direct_uri(query) {
            direct
        } else {
            let (effective_kind, items) = self
                .search_items(query, MusicKind::Auto)
                .await
                .map_err(core_err)?;
            choose(&items, effective_kind)
                .cloned()
                .ok_or_else(|| core_err(anyhow::anyhow!("Spotify: ничего не найдено")))?
        };
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.push(item.clone());
        Ok(format!("В очереди: {} — {}.", item.name, item.subtitle))
    }

    async fn resume_saved(&self) -> petrovich_core::Result<String> {
        let saved = self
            .saved_path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<SavedSession>(&b).ok())
            .or_else(|| self.saved.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .filter(|s| !s.uri.is_empty())
            .ok_or_else(|| core_err(anyhow::anyhow!("нет сохранённой позиции Spotify")))?;
        let kind = if saved.uri.contains(":episode:") {
            "выпуск"
        } else if saved.uri.contains(":track:") {
            "трек"
        } else if saved.uri.contains(":album:") {
            "альбом"
        } else if saved.uri.contains(":playlist:") {
            "плейлист"
        } else {
            "подкаст"
        };
        let item = Item {
            uri: saved.uri.clone(),
            name: saved.title.clone(),
            subtitle: String::new(),
            kind,
            release: String::new(),
            official: false,
        };
        let before = self.state();
        self.load_uri(&item, saved.position_ms.min(u64::from(u32::MAX)) as u32)
            .map_err(core_err)?;
        self.wait_started(&before).await.map_err(core_err)?;
        Ok(format!(
            "Продолжаю: {} с {}:{:02}.",
            saved.title,
            saved.position_ms / 60_000,
            (saved.position_ms / 1000) % 60
        ))
    }

    fn sleep_timer(&self, minutes: u64) -> petrovich_core::Result<()> {
        let spirc = self.spirc.clone();
        let minutes = minutes.clamp(1, 24 * 60);
        // Повторный таймер заменяет предыдущий, а не копится: раньше
        // оба доигрывали до конца и «выключи через десять минут» после
        // «через час» останавливал музыку в первый же срок.
        if let Ok(mut task) = self.sleep_task.lock() {
            if let Some(old) = task.take() {
                old.abort();
                tracing::info!("spotify: прежний таймер сна отменён");
            }
            let handle = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(minutes * 60)).await;
                tracing::info!("spotify: таймер сна на {minutes} мин");
                let _ = spirc.pause();
            });
            *task = Some(handle);
        }
        Ok(())
    }

    fn duck(&self) {
        let mut depth = self.duck_depth.lock().unwrap_or_else(|e| e.into_inner());
        *depth = depth.saturating_add(1);
    }

    fn unduck(&self) {
        let mut depth = self.duck_depth.lock().unwrap_or_else(|e| e.into_inner());
        *depth = depth.saturating_sub(1);
    }

    fn position(&self) -> petrovich_core::Result<Option<(u64, u64)>> {
        let st = self.state();
        if st.title.is_empty() {
            return Ok(None);
        }
        Ok(Some((st.position_ms / 1000, st.duration_ms / 1000)))
    }
}

/// Запускает Spotify и держит сессию живой.
///
/// На холодном старте демон может опередить hysteria2: SOCKS5 на 1080 ещё не
/// слушает, librespot получает `unexpected EOF while tunnel reading`, и без
/// повтора Spotify остаётся выключенным до следующего перезапуска демона.
/// После успешного старта сессию сторожит [`spawn_supervisor`]: обрыв сети
/// завершает задачу Connect, и без перезапуска все команды возвращают
/// `channel closed` до перезапуска демона.
fn is_permanent_auth_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    [
        "travel restriction",
        "badcredentials",
        "bad credentials",
        "permission denied",
        "accountdisabled",
        "account disabled",
        "invalid credentials",
        "premium required",
    ]
    .iter()
    .any(|needle| msg.contains(needle))
}

const PERMANENT_AUTH_RETRY_INTERVAL: Duration = Duration::from_secs(1800);
const MAX_TRANSIENT_RETRY_INTERVAL: Duration = Duration::from_secs(300);

pub async fn start_resilient(
    cfg: SpotifyConfig,
    secrets: Secrets,
    playback_pcm: String,
    saved_path: Option<std::path::PathBuf>,
    tavily_keys: petrovich_core::ApiKeys,
) -> Option<Arc<dyn MusicControl>> {
    let slot = DeferredMusic::new(
        "Spotify: подключение ещё не готово, прокси не отвечает. Повторите через полминуты.",
    );
    let mut initial_permanent_logged = false;
    let mut initial_delay = Duration::from_secs(5);
    match tokio::time::timeout(
        Duration::from_secs(10),
        Spotify::start(
            &cfg,
            &secrets,
            playback_pcm.clone(),
            saved_path.clone(),
            tavily_keys.clone(),
        ),
    )
    .await
    {
        Ok(Ok(Some(spotify))) => {
            tracing::info!("Spotify Connect: «{}»", cfg.device_name);
            slot.install(spotify.clone());
            spawn_supervisor(
                slot.clone(),
                spotify,
                cfg,
                secrets,
                playback_pcm,
                saved_path,
                tavily_keys,
            );
            return Some(slot);
        }
        Ok(Ok(None)) => return None,
        Ok(Err(e)) if is_permanent_auth_error(&e) => {
            initial_permanent_logged = true;
            initial_delay = PERMANENT_AUTH_RETRY_INTERVAL;
            tracing::warn!(
                "Spotify отклонил авторизацию ({e:#}); повторная проверка через {} с",
                initial_delay.as_secs()
            );
        }
        Ok(Err(e)) => tracing::warn!("Spotify недоступен: {e:#}; повторяю в фоне"),
        Err(_) => {
            tracing::warn!("Spotify: тайм-аут стартового подключения (10 с); повторяю в фоне")
        }
    }
    let retry = slot.clone();
    let name = cfg.device_name.clone();
    tokio::spawn(async move {
        let mut delay = initial_delay;
        let mut permanent_logged = initial_permanent_logged;
        loop {
            tokio::time::sleep(delay).await;
            match Spotify::start(
                &cfg,
                &secrets,
                playback_pcm.clone(),
                saved_path.clone(),
                tavily_keys.clone(),
            )
            .await
            {
                Ok(Some(spotify)) => {
                    retry.install(spotify.clone());
                    tracing::info!("Spotify Connect: «{name}» подключён после повтора");
                    spawn_supervisor(
                        retry.clone(),
                        spotify,
                        cfg.clone(),
                        secrets.clone(),
                        playback_pcm.clone(),
                        saved_path.clone(),
                        tavily_keys.clone(),
                    );
                    return;
                }
                Ok(None) => {
                    tracing::warn!("Spotify: учётные данные пропали, повтор остановлен");
                    return;
                }
                Err(e) if is_permanent_auth_error(&e) => {
                    delay = PERMANENT_AUTH_RETRY_INTERVAL;
                    if !permanent_logged {
                        permanent_logged = true;
                        tracing::warn!(
                            "Spotify отклонил авторизацию ({e:#}); повторная проверка через {} с",
                            delay.as_secs()
                        );
                    } else {
                        tracing::debug!(
                            "Spotify всё ещё отклоняет авторизацию: {e:#}; следующая проверка через {} с",
                            delay.as_secs()
                        );
                    }
                }
                Err(e) => {
                    permanent_logged = false;
                    let sleep_for = (delay * 2).min(MAX_TRANSIENT_RETRY_INTERVAL);
                    delay = sleep_for;
                    tracing::warn!(
                        "Spotify: повтор не удался: {e:#}; следующий через {} с",
                        sleep_for.as_secs()
                    );
                }
            }
        }
    });
    Some(slot)
}

/// Как часто проверять, жива ли сессия Connect.
const SUPERVISE_INTERVAL: Duration = Duration::from_secs(15);

/// Сторож сессии Connect.
///
/// librespot завершает задачу Spirc при обрыве сети (`unexpected shutdown`),
/// после чего канал команд закрыт и любая команда возвращает `channel closed`.
/// Раньше Spotify в этом состоянии молчал до перезапуска демона — так он и
/// простоял 17 часов. Сторож замечает мёртвую сессию и поднимает модуль
/// заново; последний трек и позиция восстанавливаются из `spotify.json`.
fn spawn_supervisor(
    slot: Arc<DeferredMusic>,
    first: Arc<Spotify>,
    cfg: SpotifyConfig,
    secrets: Secrets,
    playback_pcm: String,
    saved_path: Option<std::path::PathBuf>,
    tavily_keys: petrovich_core::ApiKeys,
) {
    tokio::spawn(async move {
        let mut current = first;
        loop {
            tokio::time::sleep(SUPERVISE_INTERVAL).await;
            if !current.is_dead() {
                continue;
            }
            tracing::warn!("Spotify: сессия Connect умерла, переподключаюсь");
            let mut delay = Duration::from_secs(5);
            let mut permanent_logged = false;
            loop {
                match Spotify::start(
                    &cfg,
                    &secrets,
                    playback_pcm.clone(),
                    saved_path.clone(),
                    tavily_keys.clone(),
                )
                .await
                {
                    Ok(Some(spotify)) => {
                        slot.install(spotify.clone());
                        tracing::info!("Spotify Connect: «{}» переподключён", cfg.device_name);
                        current = spotify;
                        break;
                    }
                    Ok(None) => {
                        tracing::warn!("Spotify: учётные данные пропали, сторож остановлен");
                        return;
                    }
                    Err(e) if is_permanent_auth_error(&e) => {
                        let sleep_for = PERMANENT_AUTH_RETRY_INTERVAL;
                        delay = Duration::from_secs(5);
                        if !permanent_logged {
                            permanent_logged = true;
                            tracing::warn!(
                                "Spotify отклонил авторизацию при переподключении ({e:#}); повторная проверка через {} с",
                                sleep_for.as_secs()
                            );
                        } else {
                            tracing::debug!(
                                "Spotify всё ещё отклоняет авторизацию: {e:#}; следующая проверка через {} с",
                                sleep_for.as_secs()
                            );
                        }
                        tokio::time::sleep(sleep_for).await;
                    }
                    Err(e) => {
                        permanent_logged = false;
                        let sleep_for = delay;
                        tracing::warn!(
                            "Spotify: переподключение не удалось: {e:#}; следующий через {} с",
                            sleep_for.as_secs()
                        );
                        tokio::time::sleep(sleep_for).await;
                        delay = (delay * 2).min(MAX_TRANSIENT_RETRY_INTERVAL);
                    }
                }
            }
        }
    });
}

fn save_snapshot(
    st: &PlaybackState,
    saved: &Mutex<Option<SavedSession>>,
    path: &Option<std::path::PathBuf>,
) {
    if st.uri.is_empty() {
        return;
    }
    let session = SavedSession {
        uri: st.uri.clone(),
        title: st.title.clone(),
        position_ms: st.position_ms,
    };
    *saved.lock().unwrap_or_else(|e| e.into_inner()) = Some(session.clone());
    let Some(path) = path else { return };
    let Ok(bytes) = serde_json::to_vec(&session) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn core_err(e: anyhow::Error) -> petrovich_core::Error {
    petrovich_core::Error::External(format!("Spotify: {e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_liked_collection_uri() {
        let item = liked_item("31hensidfy3hxflkgpjduzuztiey").unwrap();
        assert_eq!(
            item.uri,
            "spotify:user:31hensidfy3hxflkgpjduzuztiey:collection"
        );
        assert_eq!(item.kind, "плейлист");
        assert!(liked_item("").is_none());
    }

    #[test]
    fn picks_latest_episode_for_podcast_query() {
        let items = vec![
            Item {
                uri: "spotify:episode:old".into(),
                name: "Старый выпуск".into(),
                subtitle: "Подкаст X".into(),
                kind: "выпуск",
                release: "2025-01-01".into(),
                official: false,
            },
            Item {
                uri: "spotify:episode:new".into(),
                name: "Новый выпуск".into(),
                subtitle: "Подкаст X".into(),
                kind: "выпуск",
                release: "2026-02-01".into(),
                official: false,
            },
            Item {
                uri: "spotify:track:noise".into(),
                name: "Похожий трек".into(),
                subtitle: "Noise".into(),
                kind: "трек",
                release: String::new(),
                official: false,
            },
        ];
        let chosen = choose(&items, MusicKind::Episode).unwrap();
        assert_eq!(chosen.uri, "spotify:episode:new");
        let chosen = choose(&items, MusicKind::Auto).unwrap();
        assert_eq!(chosen.uri, "spotify:track:noise");
    }

    #[test]
    fn picks_playlist_when_requested_and_prefers_official() {
        let items = vec![
            Item {
                uri: "spotify:track:random".into(),
                name: "Новогодняя песня".into(),
                subtitle: "Random".into(),
                kind: "трек",
                release: String::new(),
                official: false,
            },
            Item {
                uri: "spotify:playlist:user1".into(),
                name: "Новогодние хиты".into(),
                subtitle: "PLAYD".into(),
                kind: "плейлист",
                release: String::new(),
                official: false,
            },
            Item {
                uri: "spotify:playlist:official".into(),
                name: "Christmas Hits".into(),
                subtitle: "Spotify".into(),
                kind: "плейлист",
                release: String::new(),
                official: true,
            },
        ];
        assert_eq!(
            choose(&items, MusicKind::Playlist).unwrap().uri,
            "spotify:playlist:official"
        );
        // Без официального всё равно выбирается плейлист, а не случайный трек.
        assert_eq!(
            choose(&items[..2], MusicKind::Playlist).unwrap().uri,
            "spotify:playlist:user1"
        );
    }

    #[test]
    fn infers_kind_and_strips_filler_words() {
        assert_eq!(
            infer_kind_and_clean_query("крутой новогодний плейлист на Spotify", MusicKind::Auto),
            (MusicKind::Playlist, "новогодний".into())
        );
        assert_eq!(
            infer_kind_and_clean_query("новогодние хиты плейлист", MusicKind::Auto),
            (MusicKind::Playlist, "новогодние хиты".into())
        );
        assert_eq!(
            infer_kind_and_clean_query("альбом Random Access Memories", MusicKind::Auto),
            (MusicKind::Album, "Random Access Memories".into())
        );
        assert_eq!(
            infer_kind_and_clean_query("Daft Punk Get Lucky", MusicKind::Auto),
            (MusicKind::Auto, "Daft Punk Get Lucky".into())
        );
        // Прямой URI и веб-ссылка распознаются без поиска.
        let direct = parse_direct_uri("spotify:playlist:0IBl3vR4bdr9sJYVJAM65g").unwrap();
        assert_eq!(direct.kind, "плейлист");
        assert_eq!(direct.uri, "spotify:playlist:0IBl3vR4bdr9sJYVJAM65g");
        let url_direct =
            parse_direct_uri("https://open.spotify.com/playlist/0IBl3vR4bdr9sJYVJAM65g?si=1")
                .unwrap();
        assert_eq!(url_direct.kind, "плейлист");
        assert_eq!(url_direct.uri, "spotify:playlist:0IBl3vR4bdr9sJYVJAM65g");
    }

    #[test]
    fn keeps_search_order_for_undated_episodes() {
        let items = vec![
            Item {
                uri: "spotify:episode:first".into(),
                name: "Первый в выдаче".into(),
                subtitle: String::new(),
                kind: "выпуск",
                release: String::new(),
                official: false,
            },
            Item {
                uri: "spotify:episode:second".into(),
                name: "Второй в выдаче".into(),
                subtitle: String::new(),
                kind: "выпуск",
                release: String::new(),
                official: false,
            },
        ];
        assert_eq!(
            choose(&items, MusicKind::Episode).unwrap().uri,
            "spotify:episode:first"
        );
    }

    #[test]
    fn saves_and_loads_position() {
        let dir = std::env::temp_dir().join(format!("petrovich-spotify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("spotify.json");
        let st = PlaybackState {
            uri: "spotify:episode:42".into(),
            title: "Выпуск".into(),
            position_ms: 123_000,
            duration_ms: 600_000,
            playing: true,
            play_request_id: None,
        };
        let saved = Mutex::new(None);
        save_snapshot(&st, &saved, &Some(path.clone()));
        let bytes = std::fs::read(&path).unwrap();
        let loaded: SavedSession = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(loaded.uri, "spotify:episode:42");
        assert_eq!(loaded.position_ms, 123_000);
        assert_eq!(saved.lock().unwrap().as_ref().unwrap().title, "Выпуск");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parses_tavily_spotify_urls() {
        let track = item_from_web_url(
            "https://open.spotify.com/track/0dEIca2nhcxDUV8C5QkPYb?si=x",
            "Give Life Back to Music - song and lyrics by Daft Punk",
        )
        .unwrap();
        assert_eq!(track.uri, "spotify:track:0dEIca2nhcxDUV8C5QkPYb");
        assert_eq!(track.name, "Give Life Back to Music");
        assert_eq!(track.kind, "трек");

        let episode = item_from_web_url(
            "https://open.spotify.com/intl-ru/episode/abc123def456",
            "Выпуск 42 | Spotify",
        )
        .unwrap();
        assert_eq!(episode.uri, "spotify:episode:abc123def456");
        assert_eq!(episode.kind, "выпуск");

        assert!(item_from_web_url("https://example.com/track/abc", "x").is_none());
        assert!(item_from_web_url("https://open.spotify.com/artist/abc", "x").is_none());
    }

    #[test]
    fn parses_track_and_show_json() {
        let track = serde_json::json!({
            "uri": "spotify:track:1",
            "name": "Песня",
            "artists": [{"name": "Артист"}],
            "release_date": "2024-01-01"
        });
        let item = parse_item(&track, "трек", "artists", false).unwrap();
        assert_eq!(item.uri, "spotify:track:1");
        assert_eq!(item.subtitle, "Артист");

        let episode = serde_json::json!({
            "uri": "spotify:episode:2",
            "name": "Выпуск",
            "show": {"name": "Подкаст"},
            "release_date": "2026-01-01"
        });
        let item = parse_item(&episode, "выпуск", "show", true).unwrap();
        assert_eq!(item.subtitle, "Подкаст");
        assert_eq!(item.release, "2026-01-01");
    }
}

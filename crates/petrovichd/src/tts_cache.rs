//! LRU-кэш готовых коротких фраз с опциональным сохранением на диск.
//!
//! Таймеры, будильники, частые подтверждения («Включил.», «Готово.») и
//! сообщения об ошибках («Нет связи с сервисом.») кэшируются по тексту
//! и воспроизводятся мгновенно, в том числе без интернета и после перезапуска.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use futures_util::stream::{self, StreamExt};
use petrovich_core::config::TtsFormat;
use petrovich_providers::tts::AudioStream;
use tokio::sync::Mutex;

const DEFAULT_MAX: usize = 64;
const DISK_MAGIC: &[u8; 4] = b"PTTS";

#[derive(Clone)]
pub struct CachedAudio {
    pub format: TtsFormat,
    pub sample_rate: u32,
    pub channels: u16,
    pub bytes: Bytes,
}

impl CachedAudio {
    pub fn to_stream(&self) -> AudioStream {
        let bytes = self.bytes.clone();
        AudioStream {
            format: self.format,
            sample_rate: self.sample_rate,
            channels: self.channels,
            stream: stream::once(async move { Ok(bytes) }).boxed(),
        }
    }

    fn encode_disk(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.bytes.len());
        out.extend_from_slice(DISK_MAGIC);
        out.push(match self.format {
            TtsFormat::Pcm => 1,
            TtsFormat::Wav => 2,
        });
        out.push(0);
        out.extend_from_slice(&self.channels.to_le_bytes());
        out.extend_from_slice(&self.sample_rate.to_le_bytes());
        out.extend_from_slice(&self.bytes);
        out
    }

    fn decode_disk(raw: &[u8]) -> Option<Self> {
        if raw.len() <= 12 || &raw[..4] != DISK_MAGIC {
            return None;
        }
        let format = match raw[4] {
            1 => TtsFormat::Pcm,
            2 => TtsFormat::Wav,
            _ => return None,
        };
        let channels = u16::from_le_bytes([raw[6], raw[7]]);
        let sample_rate = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        if channels == 0 || !(8_000..=48_000).contains(&sample_rate) {
            return None;
        }
        Some(Self {
            format,
            sample_rate,
            channels,
            bytes: Bytes::copy_from_slice(&raw[12..]),
        })
    }
}

#[derive(Clone)]
pub struct TtsCache {
    prefix: String,
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    map: HashMap<String, CachedAudio>,
    order: VecDeque<String>,
    max: usize,
    disk_dir: Option<PathBuf>,
    disk_max_bytes: usize,
}

impl Default for TtsCache {
    fn default() -> Self {
        Self::new(DEFAULT_MAX)
    }
}

impl TtsCache {
    pub fn new(max: usize) -> Self {
        Self {
            prefix: String::new(),
            inner: Arc::new(Mutex::new(Inner {
                map: HashMap::new(),
                order: VecDeque::new(),
                max,
                disk_dir: None,
                disk_max_bytes: 0,
            })),
        }
    }

    /// Создаёт LRU-кэш с сохранением коротких фраз на диск (до `disk_max_bytes`).
    pub fn with_disk(max: usize, dir: PathBuf, disk_max_bytes: usize) -> Self {
        let disk_dir = (disk_max_bytes > 0).then_some(dir);
        Self {
            prefix: String::new(),
            inner: Arc::new(Mutex::new(Inner {
                map: HashMap::new(),
                order: VecDeque::new(),
                max,
                disk_dir,
                disk_max_bytes,
            })),
        }
    }

    pub fn for_voice(mut self, model: &str, voice: &str) -> Self {
        self.prefix = format!("{model}\0{voice}\0");
        self
    }
    pub async fn get(&self, text: &str) -> Option<CachedAudio> {
        let key = text.trim();
        if key.is_empty() {
            return None;
        }
        let full = format!("{}{key}", self.prefix);
        let key = full.as_str();
        let disk_path = {
            let mut inner = self.inner.lock().await;
            if let Some(audio) = inner.map.get(key).cloned() {
                touch_lru(&mut inner.order, key);
                return Some(audio);
            }
            inner.disk_dir.as_ref().map(|d| disk_file_path(d, key))
        };
        let path = disk_path?;
        let raw = tokio::fs::read(&path).await.ok()?;
        let audio = CachedAudio::decode_disk(&raw)?;
        let mut inner = self.inner.lock().await;
        insert_mem(&mut inner, key.to_owned(), audio.clone());
        Some(audio)
    }

    pub async fn put(&self, text: &str, audio: CachedAudio) {
        let key = text.trim().to_owned();
        if key.is_empty() || audio.bytes.is_empty() {
            return;
        }
        let key = format!("{}{key}", self.prefix);
        let disk_job = {
            let mut inner = self.inner.lock().await;
            if inner.max == 0 {
                return;
            }
            insert_mem(&mut inner, key.clone(), audio.clone());
            inner
                .disk_dir
                .clone()
                .map(|dir| (dir, inner.disk_max_bytes, key, audio))
        };
        if let Some((dir, max_bytes, key, audio)) = disk_job {
            let _ = tokio::task::spawn_blocking(move || {
                write_disk_entry(&dir, max_bytes, &key, &audio);
            })
            .await;
        }
    }

    #[cfg(test)]
    pub async fn len(&self) -> usize {
        self.inner.lock().await.map.len()
    }
}

fn touch_lru(order: &mut VecDeque<String>, key: &str) {
    if let Some(pos) = order.iter().position(|k| k == key) {
        if let Some(item) = order.remove(pos) {
            order.push_back(item);
        }
    }
}

fn insert_mem(inner: &mut Inner, key: String, audio: CachedAudio) {
    if inner.max == 0 {
        return;
    }
    if inner.map.contains_key(&key) {
        touch_lru(&mut inner.order, &key);
        inner.map.insert(key, audio);
        return;
    }
    while inner.map.len() >= inner.max {
        if let Some(oldest) = inner.order.pop_front() {
            inner.map.remove(&oldest);
        } else {
            inner.map.clear();
            break;
        }
    }
    inner.order.push_back(key.clone());
    inner.map.insert(key, audio);
}

fn disk_file_path(dir: &Path, key: &str) -> PathBuf {
    let h = fnv1a_128(key.as_bytes());
    dir.join(format!("{h:032x}.ptts"))
}

fn fnv1a_128(data: &[u8]) -> u128 {
    let mut h: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for &b in data {
        h ^= u128::from(b);
        h = h.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    h
}

fn write_disk_entry(dir: &Path, max_bytes: usize, key: &str, audio: &CachedAudio) {
    if max_bytes == 0 {
        return;
    }
    let encoded = audio.encode_disk();
    if encoded.len() > max_bytes {
        return;
    }
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let path = disk_file_path(dir, key);
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if fs::write(&tmp, &encoded).is_ok() {
        let _ = fs::rename(&tmp, &path);
    } else {
        let _ = fs::remove_file(&tmp);
    }
    prune_disk_cache(dir, max_bytes);
}

fn prune_disk_cache(dir: &Path, max_bytes: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("ptts"))
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            Some((e.path(), meta.len(), mtime))
        })
        .collect();
    let mut total: u64 = files.iter().map(|(_, len, _)| *len).sum();
    if total <= max_bytes as u64 {
        return;
    }
    files.sort_by_key(|(_, _, mtime)| *mtime);
    for (path, len, _) in files {
        if total <= max_bytes as u64 {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio(bytes: &[u8]) -> CachedAudio {
        CachedAudio {
            format: TtsFormat::Pcm,
            sample_rate: 24_000,
            channels: 1,
            bytes: Bytes::copy_from_slice(bytes),
        }
    }

    #[tokio::test]
    async fn stores_and_replays_phrase() {
        let c = TtsCache::new(2);
        c.put("Таймер сработал.", audio(b"abc")).await;
        let hit = c.get(" Таймер сработал. ").await.unwrap();
        assert_eq!(hit.bytes.as_ref(), b"abc");
        assert_eq!(hit.sample_rate, 24_000);
        let mut s = hit.to_stream();
        assert_eq!(s.stream.next().await.unwrap().unwrap().as_ref(), b"abc");
    }

    #[tokio::test]
    async fn lru_evicts_least_recently_used_phrase() {
        let c = TtsCache::new(2);
        c.put("a", audio(b"1")).await;
        c.put("b", audio(b"2")).await;
        // Освежаем «a» — теперь «b» становится самой старой.
        assert!(c.get("a").await.is_some());
        c.put("c", audio(b"3")).await;
        assert_eq!(c.len().await, 2);
        assert!(c.get("a").await.is_some());
        assert!(c.get("c").await.is_some());
        assert!(c.get("b").await.is_none());
    }

    #[tokio::test]
    async fn disk_cache_persists_across_restarts() {
        let dir = std::env::temp_dir().join(format!("petrovich-ttscache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let c1 = TtsCache::with_disk(4, dir.clone(), 1024 * 1024);
        c1.put("Нет связи с сервисом.", audio(b"pcm-bytes")).await;

        let c2 = TtsCache::with_disk(4, dir.clone(), 1024 * 1024);
        let hit = c2.get("Нет связи с сервисом.").await.unwrap();
        assert_eq!(hit.bytes.as_ref(), b"pcm-bytes");
        assert_eq!(hit.sample_rate, 24_000);
        let _ = fs::remove_dir_all(&dir);
    }
}

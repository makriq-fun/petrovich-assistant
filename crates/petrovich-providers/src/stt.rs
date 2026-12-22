//! Распознавание речи: OpenAI-совместимый HTTP (Whisper) или локальная
//! команда. Аудио всегда WAV PCM16; язык задаётся конфигурацией.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use petrovich_core::config::{SttAudioFormat, SttConfig, SttProvider};
use petrovich_core::{ApiKeys, Secrets};
use reqwest::multipart::{Form, Part};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::http::{client_with_ca_proxy, endpoint, read_limited, redact, send_with_retry};

#[async_trait]
pub trait Stt: Send + Sync {
    /// Пустая строка означает, что сервис отработал, но речи не распознано.
    async fn transcribe(&self, wav: Vec<u8>) -> Result<String>;

    /// Предпочитаемый формат аудио (WAV или сжатый FLAC).
    fn audio_format(&self) -> SttAudioFormat {
        SttAudioFormat::Wav
    }
}

pub fn from_config(cfg: &SttConfig, secrets: &Secrets) -> Result<Box<dyn Stt>> {
    match cfg.provider {
        SttProvider::Openai => Ok(Box::new(OpenAiStt::new(cfg, secrets)?)),
        SttProvider::Fish => Ok(Box::new(FishStt::new(cfg, secrets)?)),
        SttProvider::ChatAudio => Ok(Box::new(ChatAudioStt::new(cfg, secrets)?)),
        SttProvider::Command => Ok(Box::new(CommandStt::new(
            cfg.command.clone(),
            cfg.timeout_ms,
        )?)),
    }
}

pub struct FishStt {
    http: reqwest::Client,
    url: String,
    model: String,
    language: String,
    keys: ApiKeys,
    retries: u8,
    timeout: Duration,
    format: SttAudioFormat,
}

impl FishStt {
    pub fn new(cfg: &SttConfig, secrets: &Secrets) -> Result<Self> {
        Ok(Self {
            http: client_with_ca_proxy(cfg.tls_ca_file.as_deref(), &cfg.proxy)?,
            url: endpoint(&cfg.base_url, "/asr"),
            model: cfg.model.clone(),
            language: cfg.language.clone(),
            keys: ApiKeys::from_secrets(secrets, &cfg.api_key_env, &cfg.api_key_envs),
            retries: cfg.retries,
            timeout: Duration::from_millis(cfg.timeout_ms),
            format: cfg.format,
        })
    }
}

#[async_trait]
impl Stt for FishStt {
    fn audio_format(&self) -> SttAudioFormat {
        self.format
    }

    async fn transcribe(&self, wav: Vec<u8>) -> Result<String> {
        ensure_audio(&wav)?;
        let (fname, mime) = audio_part_meta(&wav);
        let resp = send_with_retry("Fish STT", &self.keys, self.retries, self.timeout, || {
            let part = Part::bytes(wav.clone())
                .file_name(fname)
                .mime_str(mime)
                .context("multipart audio")?;
            let mut form = Form::new()
                .part("audio", part)
                .text("ignore_timestamps", "true")
                .text("tag_audio_events", "false")
                .text("diarize", "false");
            if !self.language.is_empty() {
                form = form.text("language", self.language.clone());
            }
            Ok(self
                .http
                .post(&self.url)
                .header("model", &self.model)
                .multipart(form))
        })
        .await?;
        let bytes = tokio::time::timeout(self.timeout, read_limited(resp, 4 * 1024 * 1024))
            .await
            .context("Fish STT: тайм-аут чтения")?
            .context("Fish STT: чтение")?;
        let text = String::from_utf8_lossy(&bytes);
        let v: serde_json::Value = serde_json::from_str(&text)
            .with_context(|| format!("Fish STT: не JSON: {}", redact(&text)))?;
        let raw = v
            .get("text")
            .and_then(|t| t.as_str())
            .ok_or_else(|| anyhow::anyhow!("Fish STT: нет text"))?;
        Ok(strip_speaker_markers(raw))
    }
}

/// Минимальное аудио: заголовок WAV (46 байт) или FLAC-поток (> 42 байт).
/// Пустое аудио незачем отправлять в сеть или во внешнюю команду.
fn ensure_audio(audio: &[u8]) -> Result<()> {
    if audio.starts_with(b"fLaC") {
        if audio.len() <= 42 {
            bail!("STT: пустое аудио");
        }
        return Ok(());
    }
    if audio.len() < 46 {
        bail!("STT: пустое аудио");
    }
    Ok(())
}

fn audio_part_meta(audio: &[u8]) -> (&'static str, &'static str) {
    if audio.starts_with(b"fLaC") {
        ("audio.flac", "audio/flac")
    } else {
        ("audio.wav", "audio/wav")
    }
}

fn strip_speaker_markers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<|speaker:") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start..].find("|>") {
            rest = &rest[start + end + 2..];
        } else {
            rest = "";
        }
    }
    out.push_str(rest);
    out.trim().to_owned()
}

pub struct OpenAiStt {
    http: reqwest::Client,
    url: String,
    model: String,
    language: String,
    /// Словарь-подсказка: имена и команды, которые модель должна слышать.
    prompt: String,
    keys: ApiKeys,
    retries: u8,
    timeout: Duration,
    format: SttAudioFormat,
}

impl OpenAiStt {
    pub fn new(cfg: &SttConfig, secrets: &Secrets) -> Result<Self> {
        Ok(Self {
            http: client_with_ca_proxy(cfg.tls_ca_file.as_deref(), &cfg.proxy)?,
            url: endpoint(&cfg.base_url, "/audio/transcriptions"),
            model: cfg.model.clone(),
            language: cfg.language.clone(),
            prompt: cfg.prompt.clone(),
            keys: ApiKeys::from_secrets(secrets, &cfg.api_key_env, &cfg.api_key_envs),
            retries: cfg.retries,
            timeout: Duration::from_millis(cfg.timeout_ms),
            format: cfg.format,
        })
    }
}

#[async_trait]
impl Stt for OpenAiStt {
    fn audio_format(&self) -> SttAudioFormat {
        self.format
    }

    async fn transcribe(&self, wav: Vec<u8>) -> Result<String> {
        ensure_audio(&wav)?;
        let (fname, mime) = audio_part_meta(&wav);
        let resp = send_with_retry("STT", &self.keys, self.retries, self.timeout, || {
            let part = Part::bytes(wav.clone())
                .file_name(fname)
                .mime_str(mime)
                .context("multipart audio")?;
            let mut form = Form::new()
                .part("file", part)
                .text("model", self.model.clone())
                .text("response_format", "verbose_json")
                .text("temperature", "0");
            if !self.language.is_empty() {
                form = form.text("language", self.language.clone());
            }
            if !self.prompt.is_empty() {
                form = form.text("prompt", self.prompt.clone());
            }
            Ok(self.http.post(&self.url).multipart(form))
        })
        .await?;
        let status = resp.status();
        let bytes = tokio::time::timeout(self.timeout, read_limited(resp, 4 * 1024 * 1024))
            .await
            .context("STT: тайм-аут чтения")?
            .context("STT: чтение ответа")?;
        let text = String::from_utf8_lossy(&bytes);
        let value: serde_json::Value = serde_json::from_str(&text)
            .with_context(|| format!("STT HTTP {status}: не JSON: {}", redact(&text)))?;
        let text = extract_openai_transcript(&value)?;
        Ok(text)
    }
}

/// Разбирает ответ Whisper (`verbose_json` или обычный `json`) и отсеивает
/// сегменты-галлюцинации на тишине/шуме по метрикам уверенности модели.
fn extract_openai_transcript(value: &serde_json::Value) -> Result<String> {
    if let Some(segments) = value.get("segments").and_then(|s| s.as_array()) {
        if !segments.is_empty() {
            let mut kept = Vec::new();
            let mut dropped = 0usize;
            for seg in segments {
                let text = seg
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if text.is_empty() {
                    continue;
                }
                let no_speech = seg
                    .get("no_speech_prob")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let avg_logprob = seg
                    .get("avg_logprob")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let compression = seg
                    .get("compression_ratio")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(1.0);
                let hallucination = no_speech > 0.85
                    || (no_speech > 0.65 && avg_logprob < -0.75)
                    || avg_logprob < -1.35
                    || compression > 2.4;
                if hallucination {
                    dropped += 1;
                    tracing::info!(
                        "STT: отброшен неуверенный сегмент «{text}» (no_speech={no_speech:.2}, logprob={avg_logprob:.2}, comp={compression:.2})"
                    );
                } else {
                    kept.push(text);
                }
            }
            if dropped > 0 || !kept.is_empty() {
                return Ok(kept.join(" ").trim().to_owned());
            }
        }
    }
    let text = value
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("STT: в ответе нет text"))?
        .trim()
        .to_owned();
    Ok(text)
}

/// Распознавание через мультимодальную chat-модель. Некоторые провайдеры
/// не дают отдельный Whisper-эндпоинт, но принимают WAV прямо в сообщении.
pub struct ChatAudioStt {
    http: reqwest::Client,
    url: String,
    model: String,
    language: String,
    keys: ApiKeys,
    retries: u8,
    timeout: Duration,
}

impl ChatAudioStt {
    pub fn new(cfg: &SttConfig, secrets: &Secrets) -> Result<Self> {
        Ok(Self {
            http: client_with_ca_proxy(cfg.tls_ca_file.as_deref(), &cfg.proxy)?,
            url: endpoint(&cfg.base_url, "/chat/completions"),
            model: cfg.model.clone(),
            language: cfg.language.clone(),
            keys: ApiKeys::from_secrets(secrets, &cfg.api_key_env, &cfg.api_key_envs),
            retries: cfg.retries,
            timeout: Duration::from_millis(cfg.timeout_ms),
        })
    }
}

fn transcript_prompt(language: &str) -> String {
    if language.starts_with("ru") {
        "Распознай русскую речь дословно. Верни только текст без пояснений, кавычек и разметки."
            .to_owned()
    } else {
        "Transcribe the speech verbatim. Return only the text, without quotes or commentary."
            .to_owned()
    }
}

#[async_trait]
impl Stt for ChatAudioStt {
    async fn transcribe(&self, wav: Vec<u8>) -> Result<String> {
        ensure_audio(&wav)?;
        use base64::Engine as _;
        let audio = base64::engine::general_purpose::STANDARD.encode(&wav);
        let body = serde_json::json!({
            "model": self.model,
            "temperature": 0,
            "max_tokens": 512,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": transcript_prompt(&self.language)},
                    {"type": "input_audio", "input_audio": {"data": audio, "format": "wav"}}
                ]
            }]
        });
        let resp = send_with_retry("STT", &self.keys, self.retries, self.timeout, || {
            Ok(self.http.post(&self.url).json(&body))
        })
        .await?;
        let status = resp.status();
        let bytes = tokio::time::timeout(self.timeout, read_limited(resp, 4 * 1024 * 1024))
            .await
            .context("STT: тайм-аут чтения")?
            .context("STT: чтение ответа")?;
        let text = String::from_utf8_lossy(&bytes);
        let value: serde_json::Value = serde_json::from_str(&text)
            .with_context(|| format!("STT HTTP {status}: не JSON: {}", redact(&text)))?;
        let text = value
            .pointer("/choices/0/message/content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("STT: в ответе нет текста"))?;
        let text = text
            .trim()
            .trim_matches(|c| c == '"' || c == '«' || c == '»')
            .trim()
            .to_owned();
        Ok(text)
    }
}
/// Локальный распознаватель: WAV через stdin или `{file}` в аргументах.
pub struct CommandStt {
    argv: Vec<String>,
    timeout_ms: u64,
}

impl CommandStt {
    pub fn new(argv: Vec<String>, timeout_ms: u64) -> Result<Self> {
        if argv.is_empty() {
            bail!("STT: пустая команда");
        }
        Ok(Self { argv, timeout_ms })
    }
}

#[async_trait]
impl Stt for CommandStt {
    async fn transcribe(&self, wav: Vec<u8>) -> Result<String> {
        ensure_audio(&wav)?;
        let needs_file = self.argv.iter().any(|a| a.contains("{file}"));
        let mut temp: Option<PathBuf> = None;
        let mut argv = self.argv.clone();
        if needs_file {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir()
                .join(format!("petrovich-stt-{}-{stamp}.wav", std::process::id()));
            tokio::fs::write(&path, &wav)
                .await
                .with_context(|| format!("запись {}", path.display()))?;
            for a in &mut argv {
                *a = a.replace("{file}", &path.to_string_lossy());
            }
            temp = Some(path);
        }
        let mut child = match Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(if needs_file {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                if let Some(p) = &temp {
                    let _ = tokio::fs::remove_file(p).await;
                }
                return Err(e).with_context(|| format!("запуск {}", argv[0]));
            }
        };
        if !needs_file {
            let mut stdin = child.stdin.take().context("STT: нет stdin")?;
            let wav2 = wav.clone();
            tokio::spawn(async move {
                let _ = stdin.write_all(&wav2).await;
            });
        }
        let fut = child.wait_with_output();
        let result = match tokio::time::timeout(Duration::from_millis(self.timeout_ms), fut).await {
            Ok(r) => r.context("STT: ожидание процесса"),
            Err(_) => Err(anyhow::anyhow!("STT: тайм-аут {} мс", self.timeout_ms)),
        };
        // Временный WAV содержит речь пользователя: удаляем его на любом
        // исходе, включая ошибку запуска и тайм-аут.
        if let Some(p) = temp {
            let _ = tokio::fs::remove_file(p).await;
        }
        let out = result?;
        if !out.status.success() {
            bail!(
                "STT: команда завершилась с {}: {}",
                out.status,
                redact(&String::from_utf8_lossy(&out.stderr))
            );
        }
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let text = if raw.starts_with('{') {
            serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .and_then(|v| v.get("text").and_then(|t| t.as_str()).map(str::to_owned))
                .unwrap_or(raw)
        } else {
            raw
        };
        Ok(text.trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{secrets_with, serve_once, serve_sequence_captured};

    #[tokio::test]
    async fn command_stt_reads_stdin() {
        let s = CommandStt::new(
            vec![
                "sh".into(),
                "-c".into(),
                "cat >/dev/null; echo привет".into(),
            ],
            5000,
        )
        .unwrap();
        assert_eq!(s.transcribe(vec![0; 100]).await.unwrap(), "привет");
    }

    #[tokio::test]
    async fn command_stt_uses_file_placeholder() {
        let s = CommandStt::new(
            vec![
                "sh".into(),
                "-c".into(),
                "test -s \"$1\" && echo файл".into(),
                "sh".into(),
                "{file}".into(),
            ],
            5000,
        )
        .unwrap();
        assert_eq!(s.transcribe(vec![0; 100]).await.unwrap(), "файл");
    }

    #[tokio::test]
    async fn fish_stt_parses_text() {
        let (url, handle) = serve_once(200, "application/json", r#"{"text":" Петрович? "}"#).await;
        let cfg = SttConfig {
            provider: SttProvider::Fish,
            base_url: url,
            model: "transcribe-1".into(),
            timeout_ms: 5000,
            ..SttConfig::default()
        };
        let s = FishStt::new(&cfg, &Secrets::default()).unwrap();
        assert_eq!(s.transcribe(vec![0; 64]).await.unwrap(), "Петрович?");
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn openai_stt_parses_json() {
        let (url, handle) =
            serve_once(200, "application/json", r#"{"text":" включи свет "}"#).await;
        let cfg = SttConfig {
            base_url: url,
            timeout_ms: 5000,
            ..SttConfig::default()
        };
        let s = OpenAiStt::new(&cfg, &Secrets::default()).unwrap();
        assert_eq!(s.transcribe(vec![0; 64]).await.unwrap(), "включи свет");
        handle.await.unwrap();
    }

    #[test]
    fn filters_whisper_verbose_json_hallucinations() {
        let hallucinated = serde_json::json!({
            "text": "Выключи компьютер.",
            "segments": [{
                "text": "Выключи компьютер.",
                "no_speech_prob": 0.91,
                "avg_logprob": -0.95,
                "compression_ratio": 1.1
            }]
        });
        assert_eq!(extract_openai_transcript(&hallucinated).unwrap(), "");

        let real = serde_json::json!({
            "text": "Включи свет.",
            "segments": [{
                "text": " Включи свет.",
                "no_speech_prob": 0.08,
                "avg_logprob": -0.22,
                "compression_ratio": 1.05
            }]
        });
        assert_eq!(extract_openai_transcript(&real).unwrap(), "Включи свет.");
    }

    #[tokio::test]
    async fn empty_transcript_is_a_successful_recognition() {
        let (url, handle) = serve_once(200, "application/json", r#"{"text":"  "}"#).await;
        let cfg = SttConfig {
            base_url: url,
            ..SttConfig::default()
        };
        let stt = OpenAiStt::new(&cfg, &Secrets::default()).unwrap();
        assert_eq!(stt.transcribe(vec![0; 64]).await.unwrap(), "");
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn openai_stt_rotates_keys_on_rate_limit() {
        let (url, handle) = serve_sequence_captured(vec![
            (
                429,
                "application/json".into(),
                br#"{"error":{"message":"rate limit"}}"#.to_vec(),
            ),
            (
                200,
                "application/json".into(),
                r#"{"text":" второй ключ "}"#.as_bytes().to_vec(),
            ),
        ])
        .await;
        let cfg = SttConfig {
            base_url: url,
            api_key_env: "GROQ_1".into(),
            api_key_envs: vec!["GROQ_2".into()],
            retries: 0,
            timeout_ms: 5000,
            ..SttConfig::default()
        };
        let secrets = secrets_with(&[("GROQ_1", "k1"), ("GROQ_2", "k2")]);
        let stt = OpenAiStt::new(&cfg, &secrets).unwrap();
        assert_eq!(stt.transcribe(vec![0; 64]).await.unwrap(), "второй ключ");
        let reqs = handle.await.unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].auth.as_deref(), Some("Bearer k1"));
        assert_eq!(reqs[1].auth.as_deref(), Some("Bearer k2"));
    }

    #[tokio::test]
    async fn fish_stt_rotates_keys_on_unauthorized() {
        let (url, handle) = serve_sequence_captured(vec![
            (
                401,
                "application/json".into(),
                br#"{"error":"invalid key"}"#.to_vec(),
            ),
            (
                200,
                "application/json".into(),
                r#"{"text":"распознано"}"#.as_bytes().to_vec(),
            ),
        ])
        .await;
        let cfg = SttConfig {
            provider: SttProvider::Fish,
            base_url: url,
            model: "transcribe-1".into(),
            api_key_env: "FISH_1".into(),
            api_key_envs: vec!["FISH_2".into()],
            retries: 0,
            timeout_ms: 5000,
            ..SttConfig::default()
        };
        let secrets = secrets_with(&[("FISH_1", "f1"), ("FISH_2", "f2")]);
        let stt = FishStt::new(&cfg, &secrets).unwrap();
        assert_eq!(stt.transcribe(vec![0; 64]).await.unwrap(), "распознано");
        let reqs = handle.await.unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].auth.as_deref(), Some("Bearer f1"));
        assert_eq!(reqs[1].auth.as_deref(), Some("Bearer f2"));
    }

    #[tokio::test]
    async fn chat_audio_stt_rotates_keys_on_rate_limit() {
        let (url, handle) = serve_sequence_captured(vec![
            (
                429,
                "application/json".into(),
                br#"{"error":"limit"}"#.to_vec(),
            ),
            (
                200,
                "application/json".into(),
                r#"{"choices":[{"message":{"content":"привет"}}]}"#.as_bytes().to_vec(),
            ),
        ])
        .await;
        let cfg = SttConfig {
            provider: SttProvider::ChatAudio,
            base_url: url,
            model: "audio-chat".into(),
            api_key_env: "CHAT_1".into(),
            api_key_envs: vec!["CHAT_2".into()],
            retries: 0,
            timeout_ms: 5000,
            ..SttConfig::default()
        };
        let secrets = secrets_with(&[("CHAT_1", "c1"), ("CHAT_2", "c2")]);
        let stt = ChatAudioStt::new(&cfg, &secrets).unwrap();
        assert_eq!(stt.transcribe(vec![0; 64]).await.unwrap(), "привет");
        let reqs = handle.await.unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].auth.as_deref(), Some("Bearer c1"));
        assert_eq!(reqs[1].auth.as_deref(), Some("Bearer c2"));
    }
}

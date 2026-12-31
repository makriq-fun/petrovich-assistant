//! Потоковая озвучка (TTS), предзагрузка следующего предложения,
//! кэширование коротких ответов и нарезка байтового потока на PCM-кадры.

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use futures_util::StreamExt;
use petrovich_core::text::SentenceChunker;
use petrovich_providers::tts::AudioStream;

use crate::tts_cache::CachedAudio;

use super::TurnContext;

/// Короткие частые фразы (вроде «Включил.», «Готово.») кэшируются даже в обычном диалоге.
const AUTO_CACHE_MAX_CHARS: usize = 80;
/// Кэшируем только короткие фразы. Обычные ответы не копируют поток в память.
const MAX_CACHED_BYTES: usize = 256 * 1024;

/// Озвучивает готовый текст (например, сработавший таймер). Следующая фраза
/// синтезируется, пока играет текущая; готовые фразы берутся из кэша.
pub async fn speak_text(ctx: &TurnContext, text: &str) -> Result<()> {
    let mut chunker = SentenceChunker::default();
    let mut sentences = Vec::new();
    chunker.push(text, &mut sentences);
    sentences.extend(chunker.flush());
    let mut speech = Speech::new(ctx, Instant::now());
    speech
        .play(futures_util::stream::iter(sentences), true)
        .await?;
    ctx.playback
        .wait_idle()
        .await
        .context("воспроизведение объявления")?;
    Ok(())
}

/// Воспроизводит готовый моно PCM16 поток от нативного голосового агента
/// (GPT-Live, Gemini Live, Muse) напрямую в ALSA с учётом ночного режима.
pub async fn play_pcm_audio(ctx: &TurnContext, pcm: Vec<i16>, sample_rate: u32) -> Result<()> {
    if pcm.is_empty() || sample_rate == 0 {
        return Ok(());
    }
    let gain = if ctx.night.active() {
        ctx.night.speech_percent
    } else {
        100
    };
    const MAX_QUEUE_AHEAD: Duration = Duration::from_millis(1500);
    let block = (sample_rate as usize / 10).max(1);
    let mut started = false;
    for chunk in pcm.chunks(block) {
        let delay = ctx
            .playback
            .queued_duration()
            .saturating_sub(MAX_QUEUE_AHEAD);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let mut samples = chunk.to_vec();
        if gain < 100 {
            for s in &mut samples {
                *s = (i32::from(*s) * i32::from(gain) / 100) as i16;
            }
        }
        if ctx.playback.play_pcm(samples, sample_rate).is_zero() {
            bail!("воспроизведение голосового агента: очередь ALSA закрыта");
        }
        if !started {
            started = true;
            if let Some((generation, tx)) = &ctx.speech_started {
                let _ = tx.send(*generation);
            }
        }
    }
    ctx.playback
        .wait_idle()
        .await
        .context("воспроизведение ответа голосового агента")?;
    Ok(())
}

/// Потоково воспроизводит PCM16-чанки от нативного голосового агента по мере
/// поступления, не дожидаясь окончания всего ответа. Возвращает время до
/// первого воспроизведённого чанка относительно `turn_start`.
pub async fn play_pcm_stream(
    ctx: &TurnContext,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<petrovich_agents::AgentAudio>,
    turn_start: Instant,
) -> Result<Option<u64>> {
    let gain = if ctx.night.active() {
        ctx.night.speech_percent
    } else {
        100
    };
    const MAX_QUEUE_AHEAD: Duration = Duration::from_millis(1500);
    let mut first_voice_ms: Option<u64> = None;
    while let Some(chunk) = rx.recv().await {
        if ctx.cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(first_voice_ms);
        }
        if chunk.pcm.is_empty() || chunk.sample_rate == 0 {
            continue;
        }
        let block = (chunk.sample_rate as usize / 10).max(1);
        for slice in chunk.pcm.chunks(block) {
            if ctx.cancelled.load(std::sync::atomic::Ordering::Acquire) {
                return Ok(first_voice_ms);
            }
            let delay = ctx
                .playback
                .queued_duration()
                .saturating_sub(MAX_QUEUE_AHEAD);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let mut samples = slice.to_vec();
            if gain < 100 {
                for s in &mut samples {
                    *s = (i32::from(*s) * i32::from(gain) / 100) as i16;
                }
            }
            if ctx.playback.play_pcm(samples, chunk.sample_rate).is_zero() {
                bail!("потоковое воспроизведение голосового агента: очередь ALSA закрыта");
            }
            if first_voice_ms.is_none() {
                first_voice_ms = Some(turn_start.elapsed().as_millis() as u64);
                if let Some((generation, tx)) = &ctx.speech_started {
                    let _ = tx.send(*generation);
                }
            }
        }
    }
    if first_voice_ms.is_some() {
        ctx.playback
            .wait_idle()
            .await
            .context("воспроизведение ответа голосового агента")?;
    }
    Ok(first_voice_ms)
}

pub(super) struct Speech<'a> {
    pub(super) ctx: &'a TurnContext,
    pub(super) turn_start: Instant,
    pub(super) started: bool,
    pub(super) first_tts_ms: Option<u64>,
    pub(super) total_to_voice_ms: Option<u64>,
}

impl<'a> Speech<'a> {
    pub(super) fn new(ctx: &'a TurnContext, turn_start: Instant) -> Self {
        Self {
            ctx,
            turn_start,
            started: false,
            first_tts_ms: None,
            total_to_voice_ms: None,
        }
    }

    /// Подготавливает следующую фразу, пока текущая поступает в ALSA.
    /// При отмене хода отменяются оба запроса синтеза.
    pub(super) async fn play(
        &mut self,
        sentences: impl futures_util::Stream<Item = String>,
        cache: bool,
    ) -> Result<()> {
        let ctx = self.ctx;
        tokio::pin!(sentences);

        let mut pending = prepare_next(ctx, sentences.next(), cache).await?;
        while let Some((sentence, audio, capture, requested)) = pending {
            let (cached, prepared) =
                tokio::try_join!(queue_speech(self, audio, capture, requested), async {
                    Ok(prepare_next(ctx, sentences.next(), cache).await)
                },)?;
            if let Some(cached) = cached {
                ctx.tts_cache.put(&sentence, cached).await;
            }
            pending = prepared?;
        }
        Ok(())
    }
}

async fn prepare_next(
    ctx: &TurnContext,
    next: impl std::future::Future<Output = Option<String>>,
    cache: bool,
) -> Result<Option<(String, AudioStream, bool, Instant)>> {
    let Some(sentence) = next.await else {
        return Ok(None);
    };
    let requested = Instant::now();
    let use_cache = cache || sentence.chars().count() <= AUTO_CACHE_MAX_CHARS;
    if use_cache {
        if let Some(cached) = ctx.tts_cache.get(&sentence).await {
            return Ok(Some((sentence, cached.to_stream(), false, requested)));
        }
    }
    let audio = ctx.tts.synthesize(&sentence).await.context("TTS")?;
    Ok(Some((sentence, audio, use_cache, requested)))
}

pub(super) async fn queue_speech(
    speech: &mut Speech<'_>,
    audio: AudioStream,
    capture: bool,
    requested: Instant,
) -> Result<Option<CachedAudio>> {
    let ctx = speech.ctx;
    let gain = if ctx.night.active() {
        ctx.night.speech_percent
    } else {
        100
    };
    let AudioStream {
        format,
        sample_rate,
        channels,
        mut stream,
    } = audio;
    const MAX_QUEUE_AHEAD: Duration = Duration::from_millis(1500);
    let block = (sample_rate as usize / 10).max(1);
    let mut frames = PcmFrames::new(channels);
    let mut captured = capture.then(Vec::new);
    let mut has_samples = false;
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.context("TTS: чтение аудио")?;
        if let Some(buffer) = &mut captured {
            if buffer.len() + bytes.len() <= MAX_CACHED_BYTES {
                buffer.extend_from_slice(&bytes);
            } else {
                captured = None;
            }
        }
        let mut samples = frames.push(&bytes).into_iter();
        while !samples.as_slice().is_empty() {
            has_samples = true;
            // Быстрый провайдер не должен складывать весь ответ в очередь ALSA.
            let delay = ctx
                .playback
                .queued_duration()
                .saturating_sub(MAX_QUEUE_AHEAD);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let mut pcm: Vec<_> = samples.by_ref().take(block).collect();
            if gain < 100 {
                for sample in &mut pcm {
                    *sample = (i32::from(*sample) * i32::from(gain) / 100) as i16;
                }
            }
            if ctx.playback.play_pcm(pcm, sample_rate).is_zero() {
                bail!("воспроизведение TTS: очередь ALSA закрыта");
            }
            if !speech.started {
                speech.started = true;
                speech.first_tts_ms = Some(requested.elapsed().as_millis() as u64);
                speech.total_to_voice_ms = Some(speech.turn_start.elapsed().as_millis() as u64);
                if let Some((generation, tx)) = &ctx.speech_started {
                    let _ = tx.send(*generation);
                }
            }
        }
    }
    if !has_samples {
        bail!("TTS: пустой аудиоответ");
    }
    if !frames.pending.is_empty() {
        bail!("TTS: неполный PCM-кадр в конце ответа");
    }
    Ok(captured.map(|bytes| CachedAudio {
        format,
        sample_rate,
        channels,
        bytes: Bytes::from(bytes),
    }))
}

/// Граница сетевого чанка может приходиться на байт или канал PCM-кадра.
pub(super) struct PcmFrames {
    frame_size: usize,
    pub(super) pending: Vec<u8>,
}

impl PcmFrames {
    pub(super) fn new(channels: u16) -> Self {
        Self {
            frame_size: usize::from(channels.max(1)) * 2,
            pending: Vec::new(),
        }
    }

    pub(super) fn push(&mut self, bytes: &[u8]) -> Vec<i16> {
        self.pending.extend_from_slice(bytes);
        let chunks = self.pending.chunks_exact(self.frame_size);
        let left = chunks.remainder().len();
        let mono = chunks
            .map(|frame| {
                let samples = frame.chunks_exact(2);
                let channels = samples.len() as i32;
                let sum: i32 = samples
                    .map(|sample| i32::from(i16::from_le_bytes([sample[0], sample[1]])))
                    .sum();
                (sum / channels) as i16
            })
            .collect();
        let consumed = self.pending.len() - left;
        self.pending.copy_within(consumed.., 0);
        self.pending.truncate(left);
        mono
    }
}

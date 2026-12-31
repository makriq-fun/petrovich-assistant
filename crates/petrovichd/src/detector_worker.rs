//! Выделенный OS-поток распознавания слова активации (`WakeWord`) и быстрых
//! команд (`CommandSpotter`).
//!
//! Тяжёлая нейросетевая обработка (openWakeWord EmbedNet / TFLite и
//! `libyandex_evil` command spotter) больше не выполняется в основном цикле
//! `tokio::select!` демона — демон получает уже готовые события.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result};
use petrovich_audio::frontend::{AudioInput, PcmFrame};
use petrovich_audio::spotter::{Command, CommandSpotter};
use petrovich_wakeword::{Detection, WakeWord};
use tokio::sync::mpsc;

/// Режим работы детектора, синхронизируемый атомарно из демона.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DetectStage {
    Idle = 0,
    Listening = 1,
    ListeningFollowUp = 2,
    Thinking = 3,
    Live = 4,
}

impl DetectStage {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Listening,
            2 => Self::ListeningFollowUp,
            3 => Self::Thinking,
            4 => Self::Live,
            _ => Self::Idle,
        }
    }
}

/// Совместное управление потоком распознавания без мьютексов на горячем пути.
pub struct DetectorControl {
    pub threshold: std::sync::atomic::AtomicU32,
    stage: AtomicU8,
    muted: AtomicBool,
    announcement: AtomicBool,
    barge_in: AtomicBool,
    speaker_playing: AtomicBool,
    media_playing: AtomicBool,
    vad_in_speech: AtomicBool,
    reset_epoch: AtomicU64,
    command_ignore_until_ms: AtomicU64,
    started: Instant,
}

impl DetectorControl {
    pub fn new(started: Instant, barge_in: bool) -> Arc<Self> {
        Arc::new(Self {
            threshold: Default::default(),
            stage: AtomicU8::new(DetectStage::Idle as u8),
            muted: AtomicBool::new(false),
            announcement: AtomicBool::new(false),
            barge_in: AtomicBool::new(barge_in),
            speaker_playing: AtomicBool::new(false),
            media_playing: AtomicBool::new(false),
            vad_in_speech: AtomicBool::new(false),
            reset_epoch: AtomicU64::new(0),
            command_ignore_until_ms: AtomicU64::new(0),
            started,
        })
    }

    pub fn set_stage(&self, stage: DetectStage) {
        self.stage.store(stage as u8, Ordering::Release);
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    pub fn set_announcement(&self, active: bool) {
        self.announcement.store(active, Ordering::Release);
    }

    pub fn set_barge_in(&self, enabled: bool) {
        self.barge_in.store(enabled, Ordering::Release);
    }

    pub fn set_playback_state(
        &self,
        speaker_playing: bool,
        media_playing: bool,
        vad_in_speech: bool,
    ) {
        self.speaker_playing
            .store(speaker_playing, Ordering::Release);
        self.media_playing.store(media_playing, Ordering::Release);
        self.vad_in_speech.store(vad_in_speech, Ordering::Release);
    }

    pub fn request_wake_reset(&self) {
        self.reset_epoch.fetch_add(1, Ordering::Release);
    }

    pub fn ignore_commands_for(&self, duration: std::time::Duration) {
        let until = self.started.elapsed().saturating_add(duration).as_millis() as u64;
        self.command_ignore_until_ms
            .fetch_max(until, Ordering::Release);
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
}

/// Один кадр 16 кГц вместе с результатами детекторов.
pub struct AnalyzedFrame {
    pub frame: PcmFrame,
    pub wake_hit: Option<Detection>,
    pub commands: Vec<Command>,
}

/// Блок обработанных кадров, поступающий в цикл событий демона.
pub struct AnalyzedAudio {
    pub frames: Vec<AnalyzedFrame>,
    pub echo_cancelled: bool,
    pub uses_vqe: bool,
}

/// Запускает выделенный OS-поток, принимающий `AudioInput` от `petrovich-capture`
/// и отдающий `AnalyzedAudio` в `tokio::select!` демона.
pub fn spawn(
    mut capture: mpsc::Receiver<AudioInput>,
    mut wake: Option<WakeWord>,
    mut commands: Option<CommandSpotter>,
    control: Arc<DetectorControl>,
) -> Result<mpsc::Receiver<AnalyzedAudio>> {
    let (tx, rx) = mpsc::channel::<AnalyzedAudio>(8);
    thread::Builder::new()
        .name("petrovich-detect".into())
        .spawn(move || {
            // Прогрев во время Live замещает старое слово тишиной. После
            // заполнения окна сеть можно остановить до следующего Idle.
            let mut warm_remaining = 0usize;
            let mut seen_reset = control.reset_epoch.load(Ordering::Acquire);
            while let Some(input) = capture.blocking_recv() {
                let threshold = f32::from_bits(control.threshold.load(Ordering::Acquire));
                if let Some(detector) = wake
                    .as_mut()
                    .filter(|w| threshold > 0.0 && w.threshold() != threshold)
                {
                    detector.set_threshold(threshold);
                }
                let epoch = control.reset_epoch.load(Ordering::Acquire);
                if epoch != seen_reset {
                    seen_reset = epoch;
                    if let Some(w) = wake.as_mut() {
                        w.reset();
                    }
                }
                let muted = control.muted.load(Ordering::Acquire);
                let stage = DetectStage::from_u8(control.stage.load(Ordering::Acquire));
                if stage != DetectStage::Live {
                    warm_remaining = 40_000; // 2,5 с: мел-окно и 16 эмбеддингов
                }
                let announcement = control.announcement.load(Ordering::Acquire);
                let barge_in = control.barge_in.load(Ordering::Acquire);
                let speaker_playing = control.speaker_playing.load(Ordering::Acquire);
                let _media_playing = control.media_playing.load(Ordering::Acquire);
                let _vad_in_speech = control.vad_in_speech.load(Ordering::Acquire);
                let ignore_until = control.command_ignore_until_ms.load(Ordering::Acquire);
                let now_ms = control.now_ms();
                let echo_cancelled = input.echo_cancelled;
                let uses_vqe = input.uses_vqe;

                let mut analyzed = Vec::with_capacity(input.frames.len());
                for frame in input.frames {
                    if !muted && stage == DetectStage::Live && warm_remaining > 0 {
                        if let Some(w) = wake.as_mut() {
                            const SILENCE: [i16; 1280] = [0; 1280];
                            let n = frame.samples.len().min(warm_remaining).min(SILENCE.len());
                            w.warm(&SILENCE[..n]);
                            warm_remaining -= n;
                        }
                    }
                    if muted || stage == DetectStage::Live {
                        analyzed.push(AnalyzedFrame {
                            frame,
                            wake_hit: None,
                            commands: Vec::new(),
                        });
                        continue;
                    }

                    // Быстрые команды («пауза», «стоп», «хватит») работают во всех
                    // состояниях, включая Listening; фильтрацию по контексту фразы
                    // делает демон, чтобы «пауза» в середине вопроса не обрывала его.
                    let cmd_hits = if now_ms >= ignore_until {
                        match commands.as_mut() {
                            Some(spotter) => spotter.feed(&frame.samples),
                            None => Vec::new(),
                        }
                    } else {
                        Vec::new()
                    };

                    let run_wake = if announcement {
                        false
                    } else {
                        match stage {
                            DetectStage::Idle => !speaker_playing || echo_cancelled,
                            DetectStage::Listening | DetectStage::Live => false,
                            DetectStage::ListeningFollowUp => !speaker_playing || echo_cancelled,
                            DetectStage::Thinking => {
                                barge_in && (!speaker_playing || echo_cancelled)
                            }
                        }
                    };
                    let wake_hit = if run_wake {
                        wake.as_mut()
                            .and_then(|w| w.push(&frame.samples, now_ms).into_iter().next())
                    } else {
                        // Держим буфер признаков прогретым, чтобы при возврате в Idle
                        // не было 2-секундного слепого окна.
                        if let Some(w) = wake.as_mut() {
                            w.warm(&frame.samples);
                        }
                        None
                    };

                    analyzed.push(AnalyzedFrame {
                        frame,
                        wake_hit,
                        commands: cmd_hits,
                    });
                }

                if tx
                    .blocking_send(AnalyzedAudio {
                        frames: analyzed,
                        echo_cancelled,
                        uses_vqe,
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .context("поток распознавания активации")?;
    Ok(rx)
}

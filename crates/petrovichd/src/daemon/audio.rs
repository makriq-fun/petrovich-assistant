//! Обработка входящего аудиопотока: слово активации, быстрые команды,
//! VAD, защита от ложных срабатываний и pre-roll для слитных фраз.

use std::time::{Duration, Instant};

use petrovich_audio::spotter::Command;
use petrovich_core::events::UiEvent;

use crate::detector_worker::AnalyzedAudio;
use crate::wake_guard::FalseWake;

use super::state::{accept_fast_command, IdleReason, ListenReason, Mode};
use super::App;

/// Отложенный «стоп/пауза» в начале фразы: ждём короткую тишину после слова,
/// чтобы отличить отдельную команду «Пауза» от начала вопроса «Пауза в музыке…».
#[derive(Clone, Copy, Debug)]
pub(super) struct PendingListenStop {
    pub(super) armed_at: tokio::time::Instant,
    pub(super) deadline: tokio::time::Instant,
    pub(super) trailing_voiced_ms: u64,
}

/// Новый тайм-аут ожидания речи после кадра VAD.
///
/// Во время речи дедлайн сдвигается вперёд на каждом новом аудиокадре:
/// искусственного ограничения длительности запроса нет, фраза завершается
/// только по тишине, а тайм-аут страхует от зависания потока захвата.
/// После короткого всплеска без завершённой фразы возвращается обычное
/// окно ожидания, чтобы режим `Listening` не зависал навсегда.
pub(super) fn listen_deadline(
    now: tokio::time::Instant,
    in_speech: bool,
    was_in_speech: bool,
    listen_timeout_ms: u64,
    follow_up_ms: u64,
) -> Option<tokio::time::Instant> {
    let ms = if in_speech {
        listen_timeout_ms.max(5_000)
    } else if was_in_speech {
        follow_up_ms.max(1_000)
    } else {
        return None;
    };
    Some(now + Duration::from_millis(ms))
}

impl App {
    /// Действующий порог детектора: базовый, плюс надбавка после ложных
    /// срабатываний (спадает со временем), плюс ночная надбавка.
    pub(super) fn wake_threshold(&self) -> f32 {
        self.wake_guard.threshold(
            self.wake_base_threshold,
            self.turn.night.active(),
            Instant::now(),
        )
    }

    pub(super) fn apply_wake_threshold(&self) {
        self.detect_ctrl.threshold.store(
            self.wake_threshold().to_bits(),
            std::sync::atomic::Ordering::Release,
        );
    }

    /// Активация голосом подтвердилась настоящим запросом.
    pub(super) fn wake_confirmed(&mut self) {
        self.wake_guard.confirm(Instant::now());
        self.apply_wake_threshold();
    }

    /// Активация оказалась ложной. Возвращает `true`, если это была
    /// неподтверждённая активация голосом: тогда отвечать нельзя ничем.
    pub(super) fn wake_false(&mut self, why: FalseWake) -> bool {
        let was_wake = self.wake_guard.reject(why, Instant::now());
        if was_wake {
            self.apply_wake_threshold();
            tracing::info!("порог активации сейчас {:.2}", self.wake_threshold());
        }
        was_wake
    }

    pub(super) fn on_pending_listen_stop(&mut self) {
        let Some(_) = self.pending_listen_stop.take() else {
            return;
        };
        if self.mode == Mode::Listening {
            tracing::info!("быстрая команда Stop подтверждена в начале прослушивания");
            self.global_stop();
        }
    }

    pub(super) fn on_listen_timeout(&mut self) {
        if self.live.is_some() {
            tracing::info!("Live-сессия: таймаут тишины, завершаю");
            self.wake_false(FalseWake::Silence);
            self.enter_idle(IdleReason::Silent);
            return;
        }
        if self.mode != Mode::Listening {
            return;
        }
        self.pending_listen_stop = None;
        if let Some(utterance) = self.vad.finish() {
            self.start_turn(utterance.samples);
            return;
        }
        tracing::info!("ожидание речи истекло");
        let _ = self.wake_false(FalseWake::Silence);
        self.enter_idle(IdleReason::ListeningEnded);
    }

    pub(super) fn activate(&mut self, use_pre_roll: bool) {
        if self.muted {
            self.wake_guard.abandon();
            return;
        }
        if self
            .agents
            .active_agent()
            .is_some_and(|a| a.capabilities().full_duplex)
        {
            self.start_live_session(use_pre_roll);
            return;
        }
        tracing::info!("активация: начинаю слушать");
        self.retry_available = true;
        let reason = if use_pre_roll {
            ListenReason::VoiceWake
        } else {
            ListenReason::Button
        };
        self.enter_listening(reason);
        if !use_pre_roll {
            self.pre_roll.clear();
            return;
        }
        // Прогреваем RNNoise (только для VAD/fallback) на хвосте до активации;
        // сам пре-ролл на VQE оставляем чистым после ФВЧ, без двойного шумодава.
        let raw: Vec<i16> = self.pre_roll.drain(..).flatten().collect();
        if !raw.is_empty() {
            let clean = if self.uses_vqe {
                let hp = self.speech_hp.process(&raw);
                if let Some(enh) = self.enhancer.as_mut() {
                    let _ = enh.vad_prob(&hp);
                }
                hp
            } else if let Some(enh) = self.enhancer.as_mut() {
                let (c, _) = enh.process(&raw);
                c
            } else {
                raw
            };
            if !clean.is_empty() {
                self.pre_roll.push_back(clean);
            }
        }
        // После голосовой активации даём до 4 с начать фразу (при речи дедлайн продлится).
        let wait = Duration::from_millis(self.dialog.listen_timeout_ms.min(4_000));
        self.follow_deadline = Some(tokio::time::Instant::now() + wait);
    }

    pub(super) fn with_activation_audio(&mut self, pcm: Vec<i16>) -> Vec<i16> {
        if self.pre_roll.is_empty() || !self.wake_guard.is_pending() {
            self.pre_roll.clear();
            return pcm;
        }
        // Если после слова активации была пауза длиннее буфера VAD (`pre_roll_ms`),
        // сам VAD уже захватил всё начало команды — старый шум до активации не нужен.
        if self.listening_samples_before_speech > self.vad_pre_roll_samples {
            self.pre_roll.clear();
            return pcm;
        }
        let mut pre: Vec<i16> = self.pre_roll.drain(..).flatten().collect();
        let keep = self.pre_roll_samples.min(pre.len());
        if pre.len() > keep {
            pre.drain(..pre.len() - keep);
        }
        let fade = 80usize.min(pre.len()).min(pcm.len());
        let mut audio = Vec::with_capacity(pre.len() + pcm.len());
        audio.extend_from_slice(&pre[..pre.len() - fade]);
        for i in 0..fade {
            let t = (i + 1) as f32 / (fade + 1) as f32;
            let a = f32::from(pre[pre.len() - fade + i]);
            let b = f32::from(pcm[i]);
            audio.push((a * (1.0 - t) + b * t).round() as i16);
        }
        audio.extend_from_slice(&pcm[fade..]);
        audio
    }

    pub(super) fn remember_pre_roll(&mut self, samples: &[i16], clean_omni: &[i16]) {
        if !clean_omni.is_empty() {
            const LIVE_PRE_ROLL_MAX: usize = 4_800; // ~300 мс чистого VQE_OMNI
            self.live_pre_roll.push_back(clean_omni.to_vec());
            let mut ltotal: usize = self.live_pre_roll.iter().map(Vec::len).sum();
            while ltotal > LIVE_PRE_ROLL_MAX {
                if let Some(front) = self.live_pre_roll.pop_front() {
                    ltotal = ltotal.saturating_sub(front.len());
                } else {
                    break;
                }
            }
        }
        if self.pre_roll_samples == 0 {
            return;
        }
        self.pre_roll.push_back(samples.to_vec());
        let mut total: usize = self.pre_roll.iter().map(Vec::len).sum();
        while total > self.pre_roll_samples {
            if let Some(front) = self.pre_roll.pop_front() {
                total = total.saturating_sub(front.len());
            } else {
                break;
            }
        }
    }

    pub(super) fn on_block(&mut self, input: AnalyzedAudio) {
        let AnalyzedAudio {
            frames,
            echo_cancelled,
            uses_vqe,
        } = input;
        self.echo_cancelled = echo_cancelled;
        self.uses_vqe = uses_vqe;
        for item in frames {
            if self.muted {
                continue;
            }
            let frame = item.frame;
            if self.live.is_some() {
                self.on_audio_live(frame.samples);
                continue;
            }
            let media_playing = self.media_playing();
            self.handle_fast_commands(item.commands, media_playing);
            if self.announcement.is_some() {
                continue;
            }
            match self.mode {
                Mode::Idle => self.on_audio_idle(&frame, item.wake_hit, media_playing),
                Mode::Listening => self.on_audio_listening(&frame, item.wake_hit.is_some()),
                Mode::Thinking => self.on_audio_thinking(&frame, item.wake_hit.is_some()),
            }
        }
    }

    fn handle_fast_commands(&mut self, commands: Vec<Command>, media_playing: bool) {
        for command in commands {
            if (self.mode == Mode::Listening || self.announcement.is_some())
                && command != Command::Stop
            {
                continue;
            }
            if !accept_fast_command(
                command,
                self.playback.is_playing() || media_playing,
                self.echo_cancelled,
            ) {
                tracing::debug!("быстрая команда {command:?}: нет AEC, пропускаю во время звука");
                continue;
            }
            if self.mode == Mode::Listening && command == Command::Stop {
                // Различаем отдельную команду «Пауза/Стоп» и слово «пауза» внутри вопроса:
                // если до него уже шла речь (>900 мс с учётом самого слова), это часть
                // запроса. Если это начало фразы — ждём 320 мс: тишина подтвердит стоп,
                // продолжение речи отменит его.
                if self.vad.in_speech() && self.vad.speech_ms() > 900 {
                    tracing::debug!(
                        "быстрая команда Stop проигнорирована в середине фразы ({} мс)",
                        self.vad.speech_ms()
                    );
                } else if self.pending_listen_stop.is_none() {
                    let now = tokio::time::Instant::now();
                    tracing::info!("быстрая команда Stop в начале прослушивания: жду паузу 320 мс");
                    self.pending_listen_stop = Some(PendingListenStop {
                        armed_at: now,
                        deadline: now + Duration::from_millis(320),
                        trailing_voiced_ms: 0,
                    });
                }
                continue;
            }
            self.on_command(command);
        }
    }

    fn on_audio_idle(
        &mut self,
        frame: &petrovich_audio::frontend::PcmFrame,
        wake_hit: Option<petrovich_wakeword::Detection>,
        media_playing: bool,
    ) {
        if self.playback.is_playing() && !self.echo_cancelled {
            self.pre_roll.clear();
            self.live_pre_roll.clear();
            self.wake_levels.clear();
            return;
        }
        // Шумовая полка VAD калибруется по речевому каналу (VQE_OMNI_WITH_GAIN),
        // а шумовая полка WakeGuard — отдельно в `wake_levels` по `VQE_OMNI`.
        if !media_playing && !self.playback.is_playing() {
            let bg = self.speech_hp.process(frame.speech_samples());
            self.vad.observe_background(&bg);
        }
        self.remember_pre_roll(frame.speech_samples(), &frame.samples);
        self.wake_levels.push(&frame.samples);
        if let Some(d) = wake_hit {
            let peak = self.wake_levels.sustained_db(self.vad.sample_rate());
            let noise = self.wake_levels.noise_db();
            if !self.wake_guard.admit(d.score, peak, noise) {
                tracing::info!(
                    "слово активации отклонено: score {:.4}, уровень {:.1} dBFS \
                     при шуме {noise:.1} dBFS",
                    d.score,
                    peak.unwrap_or(-120.0)
                );
                return;
            }
            tracing::info!(
                "слово активации: score {:.4}, уровень {:.1} dBFS при шуме \
                 {noise:.1} dBFS, порог {:.2}",
                d.score,
                peak.unwrap_or(-120.0),
                self.wake_threshold()
            );
            // До activate: фраза из пре-ролла может сразу уйти в
            // STT, и ход должен знать, что активация не подтверждена.
            self.wake_guard.begin();
            self.activate(true);
        }
    }

    fn on_audio_listening(&mut self, frame: &petrovich_audio::frontend::PcmFrame, wake_hit: bool) {
        if self.playback.is_playing() && !self.echo_cancelled {
            return;
        }
        let now = tokio::time::Instant::now();
        if self.follow_up && wake_hit {
            tracing::info!("слово активации в follow-up: свежая активация");
            self.wake_guard.begin();
            self.activate(true);
            return;
        }
        if now < self.vad_ignore_until {
            return;
        }
        let speech_in = frame.speech_samples();
        let (speech_buf, neural_prob) = if self.uses_vqe {
            // VQE прошивки уже выполнил beamforming, AEC и нейрошумодав:
            // не портим аудио вторым шумодавом, RNNoise даёт только оценку речи.
            let hp = self.speech_hp.process(speech_in);
            let prob = if self.use_rnnoise_vad {
                self.enhancer.as_mut().map(|enh| enh.vad_prob(&hp))
            } else {
                None
            };
            (hp, prob)
        } else {
            match self.enhancer.as_mut() {
                Some(enh) => {
                    let (clean, prob) = enh.process(speech_in);
                    (clean, self.use_rnnoise_vad.then_some(prob))
                }
                None => (self.speech_hp.process(speech_in), None),
            }
        };
        if speech_buf.is_empty() {
            return;
        }
        let level = if let Some(p) = neural_prob {
            (p * 4.0).ceil().clamp(0.0, 4.0) as u8
        } else {
            let level_db = petrovich_audio::vad::dbfs(&speech_buf);
            ((level_db - self.vad.threshold_db()) / 6.0)
                .ceil()
                .clamp(0.0, 4.0) as u8
        };
        let _ = self.ui.send(UiEvent::InputLevel(level));
        let was_in_speech = self.vad.in_speech();
        if !was_in_speech {
            self.listening_samples_before_speech = self
                .listening_samples_before_speech
                .saturating_add(speech_buf.len());
        }
        let utts = self.vad.push_with_prob(&speech_buf, neural_prob);
        if let Some(p) = self.pending_listen_stop.as_mut() {
            // После 120 мс хвоста самого слова «пауза» проверяем, продолжает ли
            // пользователь говорить предложение («Пауза в музыке…»).
            if now.duration_since(p.armed_at) >= Duration::from_millis(120) && self.vad.voiced() {
                let frame_ms =
                    (speech_buf.len() as u64 * 1000) / u64::from(self.vad.sample_rate().max(1));
                p.trailing_voiced_ms += frame_ms.max(20);
                if p.trailing_voiced_ms >= 140 {
                    tracing::info!("речь продолжилась после «Пауза/Стоп»: отменяю стоп");
                    self.pending_listen_stop = None;
                }
            }
        }
        if let Some(d) = listen_deadline(
            now,
            self.vad.in_speech(),
            was_in_speech,
            self.dialog.listen_timeout_ms,
            self.dialog.follow_up_ms,
        ) {
            self.follow_deadline = Some(d);
        }
        if !was_in_speech && self.vad.in_speech() {
            tracing::info!("VAD: речь пошла");
        } else if was_in_speech && !self.vad.in_speech() {
            tracing::info!("VAD: речь закончилась");
        }
        if let Some(u) = utts.into_iter().next() {
            if self.pending_listen_stop.take().is_some() {
                tracing::info!("быстрая команда Stop закрыла фразу локально");
                self.global_stop();
                return;
            }
            tracing::info!(
                "фраза: {} мс (речь {} мс), отправляю в STT",
                u.speech_ms,
                u.voiced_ms
            );
            self.start_turn(u.samples);
        }
    }

    fn on_audio_thinking(&mut self, frame: &petrovich_audio::frontend::PcmFrame, wake_hit: bool) {
        if !self.dialog.barge_in {
            return;
        }
        if self.dialog.barge_in_voice && self.playback.is_playing() && self.echo_cancelled {
            let _ = self.vad.push(&frame.samples);
            if self.vad.in_speech() {
                tracing::info!("бардж-ин по голосу");
                self.abort_turn();
                self.playback.stop();
                self.enter_listening(ListenReason::BargeIn {
                    preserve_utterance: true,
                });
                return;
            }
        }
        if self.playback.is_playing() && !self.echo_cancelled {
            return;
        }
        if wake_hit {
            tracing::info!("бардж-ин");
            self.abort_turn();
            self.playback.stop();
            self.enter_listening(ListenReason::BargeIn {
                preserve_utterance: false,
            });
        }
    }
}

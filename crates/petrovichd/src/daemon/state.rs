//! Единая машина состояний голосового ассистента и таблица звуков.
//!
//! Все переходы `Idle ↔ Listening → Thinking → (Speaking) → Listening | Idle`
//! проходят через этот модуль. Звуки, световая индикация, приглушение медиа и
//! защита микрофона от самозапуска привязаны строго к причинам переходов
//! (`ListenReason` и `IdleReason`), а не разбросаны по обработчикам.

use std::time::Duration;

use petrovich_audio::spotter::Command;
use petrovich_core::events::{UiEvent, UiNotice, VoiceState};
use petrovich_core::ports::ChimeSound;

use crate::detector_worker::DetectStage;

use super::App;

/// Основные режимы голосового автомата.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Idle,
    Listening,
    Thinking,
}

/// Что именно останавливает глобальная «пауза». Только одно, самое «переднее»:
/// активный ход ассистента (`Thinking`) важнее медиа; звучащая музыка/видео
/// важнее пассивного `Listening`; если медиа нет, останавливается и `Listening`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StopTarget {
    Assistant,
    Media,
    None,
}

pub(super) fn accept_fast_command(command: Command, speaker_playing: bool, aec: bool) -> bool {
    matches!(command, Command::Stop) || !speaker_playing || aec
}

pub(super) fn stop_target(mode: Mode, media_playing: bool) -> StopTarget {
    match mode {
        Mode::Thinking => StopTarget::Assistant,
        Mode::Listening if media_playing => StopTarget::Media,
        Mode::Listening => StopTarget::Assistant,
        Mode::Idle if media_playing => StopTarget::Media,
        Mode::Idle => StopTarget::None,
    }
}

/// Причина входа в режим прослушивания.
///
/// Каждая причина всегда даёт единый сигнал активации (`ChimeSound::Listening`),
/// но по-разному настраивает приглушение, порог VAD и защитную паузу после звука.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ListenReason {
    /// Голосовая активация «Петрович» (или повторный вызов в окне follow-up).
    /// Без защитной паузы VAD, чтобы не обрезать слитную фразу «Петрович, который час?».
    VoiceWake,
    /// Вызов ассистента кнопкой на колонке.
    Button,
    /// Перебивание во время ответа ассистента.
    BargeIn { preserve_utterance: bool },
    /// Окно продолжения диалога сразу после ответа ассистента.
    FollowUp,
    /// Повторная попытка после фразы «Не расслышал. Повтори, пожалуйста.».
    Retry,
    /// STT услышал только слово активации без самого вопроса.
    WakeOnly,
}

impl ListenReason {
    pub(super) fn is_follow_up(self) -> bool {
        matches!(self, Self::FollowUp)
    }

    fn preserve_utterance(self) -> bool {
        matches!(
            self,
            Self::BargeIn {
                preserve_utterance: true
            }
        )
    }

    fn needs_duck(self) -> bool {
        !matches!(self, Self::WakeOnly)
    }

    /// Дополнительный запас после окончания сигнала активации (реверберация комнаты),
    /// в течение которого VAD игнорирует кадры, чтобы микрофон не сработал сам на звук.
    fn vad_guard_after_chime(self, chime_dur: Option<Duration>) -> Duration {
        match self {
            // При голосовой активации и перебивании голосом речь может идти слитно
            // без паузы — защиту не ставим.
            Self::VoiceWake
            | Self::BargeIn {
                preserve_utterance: true,
            } => Duration::ZERO,
            // В follow-up после ответа гарантируем защиту и от эха ответа, и от чима.
            Self::FollowUp => {
                let base = chime_dur.unwrap_or(Duration::from_millis(120));
                base + Duration::from_millis(170)
            }
            // Кнопка, повтор, WakeOnly, бардж-ин по слову: пользователь ждёт сигнал.
            Self::Button
            | Self::Retry
            | Self::WakeOnly
            | Self::BargeIn {
                preserve_utterance: false,
            } => match chime_dur {
                Some(d) => d + Duration::from_millis(100),
                None => Duration::ZERO,
            },
        }
    }
}

/// Причина возврата в покой (`Mode::Idle`).
/// Однозначно задаёт звуковой и световой отклик.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IdleReason {
    /// Тихий выход (удалённый запрос, мьют, возврат после старта медиа).
    Silent,
    /// Прослушивание завершилось (таймаут, прощание, неадресованная фраза).
    ListeningEnded,
    /// Остановлено пользователем («Стоп», «Пауза», кнопка).
    Stopped,
    /// История диалога сброшена.
    Cleared,
    /// Ошибка, которую нельзя озвучить голосом.
    Error,
}

impl App {
    pub(super) fn chimes_muted(&self) -> bool {
        self.turn.night.active()
    }

    pub(super) fn sync_detector_state(&self) {
        let stage = match self.mode {
            Mode::Idle => DetectStage::Idle,
            Mode::Listening if self.follow_up => DetectStage::ListeningFollowUp,
            Mode::Listening => DetectStage::Listening,
            Mode::Thinking => DetectStage::Thinking,
        };
        self.detect_ctrl.set_stage(stage);
        self.detect_ctrl.set_muted(self.muted);
        self.detect_ctrl
            .set_announcement(self.announcement.is_some());
        self.detect_ctrl.set_barge_in(self.dialog.barge_in);
        self.detect_ctrl.set_playback_state(
            self.playback.is_playing(),
            self.media_playing(),
            self.vad.in_speech(),
        );
    }

    /// Единый переход в покой (`Mode::Idle`).
    pub(super) fn enter_idle(&mut self, reason: IdleReason) {
        self.mode = Mode::Idle;
        self.progress_at = None;
        self.pending_listen_stop = None;
        #[cfg(feature = "youtube")]
        if let Some(yt) = &self.youtube {
            yt.unduck();
        }
        self.release_music_duck();
        self.pre_roll.clear();
        self.wake_levels.clear();
        // Итог активации, если он не учтён раньше, уже не узнать.
        self.wake_guard.abandon();
        self.follow_deadline = None;
        self.follow_up = false;
        self.vad.reset_utterance();
        let _ = self.ui.send(UiEvent::State(VoiceState::Idle));

        match reason {
            IdleReason::Silent => {}
            IdleReason::ListeningEnded => {
                if self.dialog.state_chimes {
                    let _ = self.play_chime(ChimeSound::ListeningEnd);
                }
            }
            IdleReason::Stopped => self.feedback(ChimeSound::Stopped, UiNotice::Stopped),
            IdleReason::Cleared => self.feedback(ChimeSound::Cleared, UiNotice::Cleared),
            IdleReason::Error => self.feedback(ChimeSound::Error, UiNotice::Error),
        }
    }

    /// Единый переход в обработку запроса (`Mode::Thinking`).
    pub(super) fn enter_processing(&mut self) {
        self.mode = Mode::Thinking;
        self.progress_at = None;
        self.pending_listen_stop = None;
        self.follow_deadline = None;
        self.pre_roll.clear();
        self.vad.reset_utterance();
        let _ = self.ui.send(UiEvent::State(VoiceState::Thinking));
    }

    /// Единый переход в режим прослушивания (`Mode::Listening`).
    ///
    /// Всегда уведомляет UI, при включённом `wake_chime` играет единый короткий
    /// сигнал активации и выставляет точную защиту VAD от самозапуска.
    pub(super) fn enter_listening(&mut self, reason: ListenReason) {
        let follow_up = reason.is_follow_up();
        if reason.needs_duck() {
            self.duck_for_listening();
        }
        self.mode = Mode::Listening;
        self.progress_at = None;
        self.pending_listen_stop = None;
        self.follow_up = follow_up;
        self.listening_samples_before_speech = 0;

        if !reason.preserve_utterance() {
            self.vad.reset_utterance();
            self.speech_hp.reset();
            if let Some(enh) = self.enhancer.as_mut() {
                enh.reset();
            }
        }

        // После явной активации снижаем порог, чтобы не приходилось кричать.
        // В окне follow-up, наоборот, держим порог строже, чтобы фоновый шум
        // не провоцировал случайные реплики.
        if follow_up {
            self.vad.set_follow_up_bonus(self.vad_follow_up_bonus_db);
        } else {
            self.vad.set_follow_up_bonus(0.0);
            self.vad.arm_activation_boost();
        }
        tracing::info!(
            "VAD: порог {:.1} dBFS (шум {:.1} dBFS, reason={reason:?})",
            self.vad.threshold_db(),
            self.vad.noise_db(),
        );

        let _ = self.ui.send(UiEvent::State(VoiceState::Listening));
        let _ = self.ui.send(UiEvent::Notice(UiNotice::Listening));
        let chime_dur = if self.dialog.wake_chime {
            self.play_chime(ChimeSound::Listening)
        } else {
            None
        };

        let now = tokio::time::Instant::now();
        let guard = reason.vad_guard_after_chime(chime_dur);
        self.vad_ignore_until = now + guard;

        let listen_ms = if follow_up {
            self.dialog.follow_up_ms
        } else {
            self.dialog.listen_timeout_ms
        };
        // Полное окно ожидания считается после защитной паузы сигнала.
        self.follow_deadline = Some(self.vad_ignore_until + Duration::from_millis(listen_ms));
    }

    /// Световое + звуковое уведомление (учитывает `state_chimes` и ночной режим).
    pub(super) fn feedback(&mut self, sound: ChimeSound, notice: UiNotice) {
        let _ = self.ui.send(UiEvent::Notice(notice));
        if self.dialog.state_chimes {
            let _ = self.play_chime(sound);
        }
    }

    /// Единственная точка воспроизведения системных сигналов.
    /// Возвращает длительность реально запущенного сигнала (или `None`, если тихо).
    pub(super) fn play_chime(&mut self, sound: ChimeSound) -> Option<Duration> {
        if self.chimes_muted() {
            return None;
        }
        match self.chime.play_timed(sound) {
            Ok(duration) => {
                let ignore = duration + Duration::from_millis(120);
                let now = tokio::time::Instant::now();
                self.command_ignore_until = now + ignore;
                self.detect_ctrl.ignore_commands_for(ignore);
                Some(duration)
            }
            Err(e) => {
                tracing::warn!("сигнал {sound:?}: {e}");
                None
            }
        }
    }

    pub(super) fn duck_for_listening(&mut self) {
        #[cfg(feature = "youtube")]
        if let Some(yt) = &self.youtube {
            yt.duck();
        }
        if let Some(music) = &self.music {
            if !self.music_ducked {
                music.duck();
                self.music_ducked = true;
            }
        }
    }

    pub(super) fn release_music_duck(&mut self) {
        if std::mem::take(&mut self.music_ducked) {
            if let Some(music) = &self.music {
                music.unduck();
            }
        }
    }

    pub(super) fn youtube_playing(&self) -> bool {
        #[cfg(feature = "youtube")]
        {
            self.youtube.as_ref().is_some_and(|yt| yt.is_playing())
        }
        #[cfg(not(feature = "youtube"))]
        {
            false
        }
    }

    pub(super) fn media_playing(&self) -> bool {
        self.youtube_playing()
            || self
                .music
                .as_ref()
                .is_some_and(|m| m.is_playing().unwrap_or(false))
    }

    pub(super) fn update_media_display(&mut self) {
        #[cfg(feature = "youtube")]
        let video = self.youtube.as_ref().filter(|yt| yt.is_playing());
        #[cfg(not(feature = "youtube"))]
        let video: Option<&()> = None;
        let music = self
            .music
            .as_ref()
            .filter(|music| music.is_playing().unwrap_or(false));
        // Одно достоверное состояние плеера вместо событий от разных инструментов.
        let position = if let Some(_video) = video {
            #[cfg(feature = "youtube")]
            {
                self.last_playback_video = true;
                _video.position_now()
            }
            #[cfg(not(feature = "youtube"))]
            None
        } else if let Some(music) = music {
            self.last_playback_video = false;
            music.position().ok().flatten()
        } else {
            None
        };
        if let Some((position_s, duration_s)) = position {
            let _ = self.ui.send(UiEvent::Playback {
                playing: true,
                title: String::new(),
                position_s,
                duration_s,
            });
            self.playback_displayed = true;
        } else if std::mem::take(&mut self.playback_displayed) {
            let _ = self.ui.send(UiEvent::PlaybackStopped);
        }
    }
}

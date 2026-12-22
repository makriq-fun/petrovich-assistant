//! Кнопки, быстрые команды без слова активации и громкость.

use petrovich_audio::spotter::Command;
use petrovich_core::events::UiNotice;
use petrovich_core::ports::ChimeSound;
use petrovich_hw::ButtonEvent;

use super::state::{stop_target, IdleReason, StopTarget};
use super::*;

impl App {
    pub(super) fn change_volume(&mut self, delta: i32) {
        if let Err(e) = self.volume_requests.try_send(delta) {
            tracing::warn!("очередь регулировки громкости: {e}");
        }
    }

    /// Короткое подтверждение изменения громкости. Звук не ставится поверх
    /// ответа или объявления: иначе тик доиграл бы уже после речи и сбивал
    /// с толку. Тик звучит на каждом реальном шаге, включая кнопки и
    /// быстрые голосовые команды.
    pub(super) fn volume_tick(&mut self, up: bool) {
        if !self.dialog.state_chimes {
            return;
        }
        if self.announcement.is_some() {
            return;
        }
        if self.mode == Mode::Thinking && self.playback.is_playing() {
            return;
        }
        let sound = if up {
            ChimeSound::VolumeUp
        } else {
            ChimeSound::VolumeDown
        };
        let _ = self.play_chime(sound);
    }

    pub(super) fn on_command(&mut self, command: Command) {
        tracing::info!("быстрая команда: {command:?}");
        match command {
            Command::Next | Command::Previous => {
                if !self.youtube_playing() {
                    if command == Command::Next {
                        self.music_call(|m| m.next());
                    } else {
                        self.music_call(|m| m.previous());
                    }
                }
            }
            Command::Play => {
                #[cfg(feature = "youtube")]
                if let Some(yt) = &self.youtube {
                    if yt.is_playing() {
                        return;
                    }
                    if self.last_playback_video && yt.is_paused() {
                        if let Err(e) = yt.resume_playback() {
                            tracing::warn!("быстрая команда: YouTube: {e:#}");
                        }
                        self.update_media_display();
                        return;
                    }
                }
                let Some(music) = self.music.clone() else {
                    tracing::debug!("быстрая команда: музыка не настроена");
                    return;
                };
                tokio::spawn(async move {
                    if let Err(e) = music.resume_checked().await {
                        tracing::warn!("быстрая команда: музыка: {e:#}");
                    }
                });
            }
            Command::Stop => self.global_stop(),
            Command::VolumeUp => self.change_volume(self.volume_step),
            Command::VolumeDown => self.change_volume(-self.volume_step),
        }
    }

    pub(super) fn music_call<F>(&self, f: F)
    where
        F: FnOnce(&dyn MusicControl) -> petrovich_core::Result<()>,
    {
        let Some(music) = self.music.as_ref() else {
            tracing::debug!("быстрая команда: музыка не настроена");
            return;
        };
        if let Err(e) = f(music.as_ref()) {
            tracing::warn!("быстрая команда: музыка: {e}");
        }
    }

    /// Глобальная «пауза»/«стоп»/«хватит»: останавливает только то, что
    /// сейчас на переднем плане, а не всё сразу.
    pub(super) fn global_stop(&mut self) {
        // Объявление (таймер, будильник) не является ходом диалога, но
        // звучит громче всего. Раньше «стоп» в этот момент не делал ничего.
        if self.stop_foreground_announcement() {
            tracing::info!("глобальная пауза: объявление");
            if self.mode == Mode::Thinking {
                self.abort_turn();
            }
            self.enter_idle(IdleReason::Stopped);
            return;
        }
        let youtube_playing = self.youtube_playing();
        let music_playing = self
            .music
            .as_ref()
            .map(|m| m.is_playing().unwrap_or(false))
            .unwrap_or(false);
        // Остаточная озвучка после завершённого хода: гасим её, даже если
        // автомат уже вернулся в Idle.
        if self.mode == Mode::Idle && self.playback.is_playing() {
            tracing::info!("глобальная пауза: остаточная озвучка");
            self.playback.stop();
            self.feedback(ChimeSound::Stopped, UiNotice::Stopped);
            return;
        }
        match stop_target(self.mode, youtube_playing || music_playing) {
            StopTarget::Assistant => {
                tracing::info!("глобальная пауза: ассистент");
                self.abort_turn();
                self.playback.stop();
                self.enter_idle(IdleReason::Stopped);
            }
            StopTarget::Media => {
                tracing::info!("глобальная пауза: музыка/видео");
                let mut failed = false;
                if music_playing {
                    if let Some(music) = self.music.as_ref() {
                        if let Err(e) = music.pause() {
                            tracing::warn!("глобальная пауза: музыка: {e}");
                            failed = true;
                        }
                    }
                }
                #[cfg(feature = "youtube")]
                if youtube_playing {
                    if let Some(yt) = &self.youtube {
                        if let Err(e) = yt.pause_playback() {
                            tracing::warn!("глобальная пауза: видео: {e:#}");
                            failed = true;
                        }
                    }
                }
                if !failed {
                    self.last_playback_video = youtube_playing;
                    self.playback_displayed = false;
                    let _ = self.ui.send(UiEvent::PlaybackStopped);
                    if self.mode == Mode::Listening {
                        self.enter_idle(IdleReason::Stopped);
                    } else {
                        self.feedback(ChimeSound::Stopped, UiNotice::Stopped);
                    }
                } else if self.mode == Mode::Listening {
                    self.enter_idle(IdleReason::Error);
                } else {
                    self.feedback(ChimeSound::Error, UiNotice::Error);
                }
            }
            StopTarget::None => self.dismiss_ringing_alarm(),
        }
    }

    pub(super) fn toggle_media_pause(&mut self) {
        if self.media_playing() {
            self.global_stop();
            return;
        }
        #[cfg(feature = "youtube")]
        if let Some(yt) = &self.youtube {
            if self.last_playback_video && yt.is_paused() {
                if let Err(e) = yt.resume_playback() {
                    tracing::warn!("кнопка паузы: YouTube: {e:#}");
                }
                self.update_media_display();
                return;
            }
        }
        if let Some(music) = self.music.clone() {
            tokio::spawn(async move {
                if let Err(e) = music.resume_checked().await {
                    tracing::warn!("кнопка паузы: музыка: {e:#}");
                }
            });
        }
    }

    pub(super) fn on_button(&mut self, ev: ButtonEvent) {
        match ev {
            // Короткое нажатие центральной кнопки: выключить звонящее оповещение /
            // прервать ассистента / поставить или снять медиа с паузы.
            ButtonEvent::ActionShort => {
                tracing::info!("кнопка: короткое нажатие (mode={:?})", self.mode);
                let ringing = self.mode == Mode::Idle
                    && self
                        .ringing_alarm
                        .as_ref()
                        .is_some_and(AlarmFired::is_active);
                if ringing {
                    self.dismiss_ringing_alarm();
                }
                if self.stop_foreground_announcement() || ringing {
                    self.enter_idle(IdleReason::Stopped);
                    return;
                }
                match self.mode {
                    Mode::Idle => self.toggle_media_pause(),
                    Mode::Listening => {
                        self.playback.stop();
                        self.enter_idle(IdleReason::Stopped);
                    }
                    Mode::Thinking => {
                        self.abort_turn();
                        self.playback.stop();
                        self.enter_idle(IdleReason::Stopped);
                    }
                }
            }
            // Удержание центральной кнопки: вызов ассистента.
            ButtonEvent::ActionLong => {
                tracing::info!("кнопка: удержание (вызов ассистента)");
                self.stop_foreground_announcement();
                if self.mode == Mode::Thinking {
                    self.abort_turn();
                    self.playback.stop();
                }
                self.activate(false);
            }
            // Свайп влево по трём кнопкам: предыдущий трек.
            ButtonEvent::SwipeLeft => {
                tracing::info!("жест: свайп влево (предыдущий трек)");
                if !self.youtube_playing() {
                    self.music_call(|m| m.previous());
                }
            }
            // Свайп вправо по трём кнопкам: следующий трек.
            ButtonEvent::SwipeRight => {
                tracing::info!("жест: свайп вправо (следующий трек)");
                if !self.youtube_playing() {
                    self.music_call(|m| m.next());
                }
            }
            ButtonEvent::VolumeUp | ButtonEvent::VolumeDown => {
                let delta = if matches!(ev, ButtonEvent::VolumeUp) {
                    self.volume_step
                } else {
                    -self.volume_step
                };
                self.change_volume(delta);
            }
            ButtonEvent::Mute(m) => {
                if self.muted == m {
                    return;
                }
                self.muted = m;
                self.detect_ctrl.set_muted(m);
                self.detect_ctrl.request_wake_reset();
                let _ = self.ui.send(UiEvent::Muted(m));
                if self
                    .announcement
                    .as_ref()
                    .is_some_and(|a| a.alert.is_some())
                {
                    return;
                }
                self.stop_announcement();
                self.abort_turn();
                self.playback.stop();
                if m {
                    tracing::info!("микрофоны выключены аппаратно");
                } else {
                    tracing::info!("микрофоны включены");
                }
                self.enter_idle(IdleReason::Silent);
            }
        }
    }
}

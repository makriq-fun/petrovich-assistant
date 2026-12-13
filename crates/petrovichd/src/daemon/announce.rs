//! Объявления: таймеры, будильники, служебные фразы. Объявление владеет
//! голосовым трактом до завершения или отмены.

use super::*;

impl App {
    /// Объявление владеет голосовым трактом до завершения или отмены.
    /// При замене сначала убираем старый звук, затем ставим новый сигнал.
    pub(super) fn announce(
        &mut self,
        text: impl Into<String>,
        sound: Option<ChimeSound>,
        after: AfterAnnouncement,
    ) {
        self.start_announcement(Some(text.into()), sound, after, None);
    }

    pub(super) fn start_announcement(
        &mut self,
        text: Option<String>,
        sound: Option<ChimeSound>,
        after: AfterAnnouncement,
        alert: Option<UiAlert>,
    ) {
        self.stop_announcement();
        if self.task.is_some() {
            self.abort_turn();
            self.playback.stop();
        }
        self.enter_processing();
        self.duck_for_listening();
        if alert.is_some() {
            let _ = self.ui.send(UiEvent::Alert(alert));
        }
        if let Some(sound) = sound {
            let percent = if sound == ChimeSound::Alarm {
                self.turn.night.alarm_percent
            } else {
                100
            };
            if let Err(e) = self.chime.play_scaled(sound, percent) {
                tracing::warn!("сигнал объявления: {e}");
            }
        }
        self.generation = self.generation.wrapping_add(1);
        let mut ctx = self.turn.clone();
        ctx.playback = self.playback.for_current_generation();
        ctx.speech_started = Some((self.generation, self.speech_tx.clone()));
        let timeout = if alert.is_some() {
            Duration::from_secs(10)
        } else {
            Duration::from_millis(self.dialog.response_timeout_ms)
        };
        let task = tokio::spawn(async move {
            tokio::time::timeout(timeout, async {
                let play = async {
                    if let Some(text) = text {
                        if sound.is_some() {
                            ctx.playback.wait_idle().await?;
                        }
                        speak_text(&ctx, &text).await
                    } else {
                        ctx.playback.wait_idle().await
                    }
                };
                if alert.is_some() {
                    let (result, ()) =
                        tokio::join!(play, tokio::time::sleep(Duration::from_secs(1)));
                    result
                } else {
                    play.await
                }
            })
            .await
            .context("превышено время объявления")?
        });
        self.announcement = Some(Announcement { task, after, alert });
    }

    pub(super) fn enqueue_alarm(&mut self, alarm: AlarmFired) {
        if !alarm.is_active()
            || (self
                .ringing_alarm
                .as_ref()
                .is_some_and(|ringing| ringing.id == alarm.id)
                && self
                    .announcement
                    .as_ref()
                    .is_some_and(|a| matches!(a.alert, Some(UiAlert::Alarm { .. }))))
            || self
                .pending_alerts
                .iter()
                .any(|a| matches!(a, Alert::Alarm(a) if a.id == alarm.id))
        {
            return;
        }
        self.pending_alerts.push_back(Alert::Alarm(alarm));
    }

    pub(super) fn start_next_alert(&mut self) {
        if self
            .announcement
            .as_ref()
            .is_some_and(|a| a.alert.is_some())
        {
            return;
        }
        while let Some(alert) = self.pending_alerts.pop_front() {
            let (text, sound, alert) = match alert {
                Alert::Timer(timer) => {
                    tracing::info!("сработал таймер {}", timer.id);
                    let text = (!timer.label.is_empty() && timer.label != "таймер")
                        .then(|| format!("Таймер «{}» сработал.", timer.label));
                    (text, ChimeSound::Timer, UiAlert::Timer)
                }
                Alert::Alarm(alarm) => {
                    if !alarm.is_active() {
                        continue;
                    }
                    tracing::info!("звонит будильник {}", alarm.id);
                    let display = UiAlert::Alarm {
                        hour: alarm.hour,
                        minute: alarm.minute,
                    };
                    self.ringing_alarm = Some(alarm);
                    (None, ChimeSound::Alarm, display)
                }
            };
            self.start_announcement(text, Some(sound), AfterAnnouncement::Idle, Some(alert));
            break;
        }
    }

    pub(super) fn on_announcement_finished(
        &mut self,
        result: std::result::Result<Result<()>, tokio::task::JoinError>,
    ) {
        let Some(announcement) = self.announcement.take() else {
            return;
        };
        if announcement.alert.is_some() {
            let _ = self.ui.send(UiEvent::Alert(None));
        }
        if let Err(e) = result
            .context("задача объявления")
            .and_then(|result| result)
        {
            tracing::warn!("объявление: {e:#}");
            self.playback.stop();
            if !matches!(announcement.after, AfterAnnouncement::Idle) {
                self.feedback(ChimeSound::Error, UiNotice::Error);
            }
            self.enter_idle();
            return;
        }
        match announcement.after {
            AfterAnnouncement::Idle => self.enter_idle(),
            AfterAnnouncement::FollowUp => self.listen_after_answer(),
            AfterAnnouncement::Retry => {
                self.duck_for_listening();
                self.enter_listening(true, false);
            }
        }
    }

    pub(super) fn stop_announcement(&mut self) -> bool {
        let Some(announcement) = self.announcement.take() else {
            return false;
        };
        if announcement.alert.is_some() {
            let _ = self.ui.send(UiEvent::Alert(None));
        }
        announcement.task.abort();
        self.generation = self.generation.wrapping_add(1);
        self.playback.stop();
        true
    }

    pub(super) fn stop_foreground_announcement(&mut self) -> bool {
        let is_alarm = self
            .announcement
            .as_ref()
            .is_some_and(|a| matches!(a.alert, Some(UiAlert::Alarm { .. })));
        if is_alarm {
            self.dismiss_ringing_alarm();
        }
        self.stop_announcement()
    }

    /// Отключает звонящий будильник, не дожидаясь, пока он доиграет.
    pub(super) fn dismiss_ringing_alarm(&mut self) {
        if let Some(alarm) = self.ringing_alarm.take().filter(AlarmFired::is_active) {
            alarm.silence();
            let id = alarm.id;
            self.pending_alerts
                .retain(|a| !matches!(a, Alert::Alarm(a) if a.id == id));
            let alarms = self.alarms.clone();
            tokio::spawn(async move {
                alarms.dismiss(id).await;
            });
        }
    }
}

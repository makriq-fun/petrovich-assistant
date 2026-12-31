//! Объявления: таймеры, будильники, служебные фразы. Объявление владеет
//! голосовым трактом до завершения или отмены.

use petrovich_core::ports::ChimeSound;

use crate::turn::speak_text;

use super::state::{IdleReason, ListenReason};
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
        if self.live.is_some() {
            self.stop_live_session();
            self.playback.stop();
        }
        if self.task.is_some() {
            self.abort_turn();
            self.playback.stop();
        }
        self.enter_processing();
        self.duck_for_listening();
        if alert.is_some() {
            let _ = self.ui.send(UiEvent::Alert(alert));
        }
        let percent = if alert.is_some() && self.turn.night.active() {
            self.turn.night.alarm_percent
        } else {
            100
        };
        let chime = self.chime.for_current_generation();
        if let Some(sound) = sound {
            if let Err(e) = chime.play_scaled(sound, percent) {
                tracing::warn!("сигнал объявления: {e}");
            }
        }
        self.generation = self.generation.wrapping_add(1);
        let mut ctx = self.turn.clone();
        ctx.playback = self.playback.for_current_generation();
        ctx.speech_started = Some((self.generation, self.speech_tx.clone()));
        let timeout = Duration::from_millis(self.dialog.response_timeout_ms);
        let task = tokio::spawn(async move {
            if alert.is_some() {
                // Повторами будильника владеет AlarmManager (repeat_s, max_ring_s).
                // Таймер одноразовый, повторяем локально в отменяемой задаче.
                ctx.playback.wait_idle().await?;
                if matches!(alert, Some(UiAlert::Timer)) {
                    if let Some(text) = text {
                        match tokio::time::timeout(Duration::from_secs(5), speak_text(&ctx, &text))
                            .await
                        {
                            Ok(Ok(())) => {}
                            _ => tracing::warn!("таймер: метка не озвучена, продолжаю сигнал"),
                        }
                    }
                    for _ in 1..10 {
                        tokio::time::sleep(Duration::from_millis(900)).await;
                        chime.play_scaled(ChimeSound::Timer, percent)?;
                        ctx.playback.wait_idle().await?;
                    }
                }
                return Ok(());
            }
            tokio::time::timeout(timeout, async {
                if sound.is_some() || text.is_none() {
                    ctx.playback.wait_idle().await?;
                }
                if let Some(text) = text {
                    speak_text(&ctx, &text).await?;
                }
                Ok(())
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
        // У таймера уже прозвучал первый сигнал. Будильник не должен
        // ждать окончания всех его повторов, особенно при малом max_ring_s.
        if self
            .announcement
            .as_ref()
            .is_some_and(|a| a.alert == Some(UiAlert::Timer))
        {
            self.stop_announcement();
        }
        self.pending_alerts.push_front(Alert::Alarm(alarm));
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
                    let native = self
                        .agents
                        .active_agent()
                        .is_some_and(|a| a.capabilities().native_voice);
                    let text = (!native && !timer.label.is_empty() && timer.label != "таймер")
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
        // Между повторами будильника время и цвет остаются стабильными.
        if announcement.alert.is_some()
            && !(matches!(announcement.alert, Some(UiAlert::Alarm { .. }))
                && self
                    .ringing_alarm
                    .as_ref()
                    .is_some_and(AlarmFired::is_active))
        {
            let _ = self.ui.send(UiEvent::Alert(None));
        }
        if let Err(e) = result
            .context("задача объявления")
            .and_then(|result| result)
        {
            tracing::warn!("объявление: {e:#}");
            self.playback.stop();
            let reason = if matches!(announcement.after, AfterAnnouncement::Idle) {
                IdleReason::Silent
            } else {
                IdleReason::Error
            };
            self.enter_idle(reason);
            return;
        }
        match announcement.after {
            AfterAnnouncement::Idle => self.enter_idle(IdleReason::Silent),
            AfterAnnouncement::FollowUp => self.listen_after_answer(),
            AfterAnnouncement::Retry => self.enter_listening(ListenReason::Retry),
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
            let _ = self.ui.send(UiEvent::Alert(None));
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

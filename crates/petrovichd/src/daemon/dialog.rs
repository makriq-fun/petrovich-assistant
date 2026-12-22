//! Жизненный цикл диалогового хода: запуск STT→LLM→TTS, прогресс,
//! обработка результата, повтор, переход в follow-up и отмена.

use std::sync::Arc;
use std::time::Duration;

use petrovich_core::chat::ChatMessage;
use petrovich_core::events::{UiEvent, UiNotice, VoiceState};
use petrovich_core::memory::inject_shared;
use petrovich_core::ports::ChimeSound;
use petrovich_tools::ControlAction;

use crate::ipc::ControlResponse;
use crate::turn::{run_text_turn, run_turn, NoRequest, TurnOrigin, TurnOutcome};
use crate::wake_guard::FalseWake;

use super::state::{IdleReason, ListenReason, Mode};
use super::{AfterAnnouncement, App};

pub(super) enum RequestInput {
    Voice(Vec<i16>),
    Text(String, bool),
}

pub(super) struct TurnEvent {
    pub(super) generation: u64,
    pub(super) result: std::result::Result<TurnOutcome, String>,
}

/// Короткая причина для озвучки. Технический текст остаётся в журнале, а
/// пользователь слышит, что именно сломалось, а не только сигнал ошибки.
pub(super) fn error_reason(error: &str) -> Option<&'static str> {
    let e = error.to_lowercase();
    if e.contains("отмен") || e.contains("tts") || e.contains("alsa") {
        return None;
    }
    let status = |code: &str| {
        e.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| part == code)
    };
    if status("429") || e.contains("rate limit") {
        Some("Сервис временно ограничил запросы. Попробуй чуть позже.")
    } else if status("413") || e.contains("context_length_exceeded") {
        Some("Запрос слишком длинный. Попробуй спросить короче.")
    } else if e.contains("tool_use_failed") || e.contains("did not match schema") {
        Some("Модель не смогла выполнить действие.")
    } else if e.contains("распознаван") {
        Some("Распознавание речи сейчас недоступно.")
    } else if e.contains("тайм-аут")
        || e.contains("timeout")
        || e.contains("время ответа")
        || e.contains("молчит дольше")
    {
        Some("Сервис не ответил вовремя.")
    } else if e.contains("llm") || e.contains("модел") {
        Some("Не смог получить ответ от модели.")
    } else if e.contains("connect")
        || e.contains("dns")
        || e.contains("network")
        || e.contains("сеть")
        || e.contains("связ")
    {
        Some("Нет связи с сервисом.")
    } else {
        Some("Запрос не выполнен из-за внутренней ошибки.")
    }
}

impl App {
    pub(super) fn start_turn(&mut self, pcm: Vec<i16>) {
        let pcm = self.with_activation_audio(pcm);
        self.start_request(RequestInput::Voice(pcm));
    }

    pub(super) fn start_request(&mut self, input: RequestInput) {
        self.history.expire_if_idle();
        let mut snapshot = self.history.snapshot();
        if let Some(memory) = &self.memory {
            inject_shared(memory, &mut snapshot);
        }
        tracing::info!("ход диалога: STT → LLM → TTS");
        let origin = match input {
            RequestInput::Voice(_) if self.wake_guard.is_pending() => TurnOrigin::Wake,
            RequestInput::Voice(_) if self.follow_up => TurnOrigin::FollowUp,
            _ => TurnOrigin::Direct,
        };
        self.enter_processing();
        if matches!(input, RequestInput::Voice(_)) {
            self.feedback(ChimeSound::Heard, UiNotice::Heard);
            if self.dialog.state_chimes && !self.chimes_muted() {
                self.progress_at = Some(tokio::time::Instant::now() + Duration::from_millis(2500));
            }
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.turn.cancelled = Arc::default();
        let mut ctx = self.turn.clone();
        ctx.tools = ctx.tools.for_turn();
        ctx.origin = origin;
        ctx.playback = self.playback.for_current_generation();
        ctx.tools = ctx
            .tools
            .with_volume_chimes(self.dialog.state_chimes && !self.chimes_muted())
            .with_chime(Arc::new(self.chime.for_current_generation()));
        ctx.speech_started = Some((generation, self.speech_tx.clone()));
        let tx = self.task_tx.clone();
        let timeout = Duration::from_millis(self.dialog.response_timeout_ms);
        self.task = Some(tokio::spawn(async move {
            let request = async {
                match input {
                    RequestInput::Voice(pcm) => run_turn(&ctx, snapshot, pcm).await,
                    RequestInput::Text(text, speak) => {
                        run_text_turn(&ctx, snapshot, text, speak).await
                    }
                }
            };
            let result = match tokio::time::timeout(timeout, request).await {
                Ok(Ok(o)) => Ok(o),
                Ok(Err(e)) => Err(format!("{e:#}")),
                Err(_) => Err("превышено время ответа".into()),
            };
            let _ = tx.send(TurnEvent { generation, result }).await;
        }));
    }

    pub(super) fn on_progress(&mut self) {
        self.progress_at = None;
        if self.mode != Mode::Thinking
            || !self.dialog.state_chimes
            || self.chimes_muted()
            || self.task.as_ref().is_none_or(|task| task.is_finished())
        {
            return;
        }
        if !self.playback.is_playing() {
            let _ = self.play_chime(ChimeSound::Thinking);
        }
        self.progress_at = Some(tokio::time::Instant::now() + Duration::from_secs(5));
    }

    pub(super) fn on_speech_started(&mut self, generation: u64) {
        if self.mode == Mode::Thinking && generation == self.generation {
            self.progress_at = None;
            let _ = self.ui.send(UiEvent::State(VoiceState::Speaking));
        }
    }

    pub(super) fn on_turn(&mut self, ev: TurnEvent) {
        if ev.generation != self.generation {
            return;
        }
        self.task = None;
        self.progress_at = None;
        let remote = self.reply.is_some();
        let quiet_idle = if remote {
            IdleReason::Silent
        } else {
            IdleReason::ListeningEnded
        };
        if let Some(reply) = self.reply.take() {
            let resp = match &ev.result {
                Ok(outcome) => ControlResponse::ok_data(
                    serde_json::json!({"answer": outcome.spoken, "timings": outcome.timings}),
                ),
                Err(e) => ControlResponse::err(e.clone()),
            };
            let _ = reply.send(resp);
        }
        match ev.result {
            Ok(outcome) => self.handle_turn_outcome(outcome, remote, quiet_idle),
            Err(e) => self.handle_turn_error(&e, remote),
        }
    }

    fn handle_turn_outcome(&mut self, outcome: TurnOutcome, remote: bool, quiet_idle: IdleReason) {
        self.last_timings = Some(outcome.timings.clone());
        if self.timings.len() == 32 {
            self.timings.pop_front();
        }
        self.timings.push_back(outcome.timings.clone());

        if outcome.no_request == Some(NoRequest::WakeOnly) {
            // STT услышал имя: человек действительно позвал.
            self.wake_confirmed();
            self.enter_listening(ListenReason::WakeOnly);
            return;
        }
        if outcome.no_request == Some(NoRequest::NotAddressed) {
            // Реплика из телевизора или чужого разговора: уходим в покой молча.
            self.wake_false(FalseWake::NotAddressed);
            self.enter_idle(quiet_idle);
            return;
        }
        if outcome.no_request == Some(NoRequest::Unclear) {
            let false_wake = self.wake_false(FalseWake::Unclear);
            if !self.follow_up
                && (!false_wake || self.dialog.reprompt_unclear)
                && std::mem::take(&mut self.retry_available)
            {
                self.announce(
                    "Не расслышал. Повтори, пожалуйста.",
                    None,
                    AfterAnnouncement::Retry,
                );
            } else {
                self.enter_idle(quiet_idle);
            }
            return;
        }

        if outcome.control.is_some() || !outcome.spoken.is_empty() {
            self.wake_confirmed();
        }
        tracing::debug!("ответ: {}", outcome.spoken);
        if outcome.control.is_none() && !outcome.spoken.is_empty() {
            let user = outcome.messages.first().cloned();
            if !self.history.push_turn(outcome.messages) {
                if let Some(user) = user {
                    self.history
                        .push_turn(vec![user, ChatMessage::assistant(&outcome.spoken)]);
                }
            }
            self.last_answer = outcome.spoken.clone();
        }
        if outcome.spoken.is_empty() && outcome.control.is_none() {
            // Модель промолчала. После неподтверждённой активации голосом
            // это не повод говорить «не получилось».
            if self.follow_up || self.wake_guard.is_pending() {
                self.enter_idle(quiet_idle);
            } else {
                self.announce(
                    "Не получилось ответить. Скажи «Петрович» и попробуй ещё раз.",
                    None,
                    AfterAnnouncement::Idle,
                );
            }
            return;
        }

        match outcome.control {
            Some(ControlAction::ResetDialog) => {
                self.history.reset();
                self.turn.recent.clear();
                self.last_answer.clear();
                self.enter_idle(IdleReason::Cleared);
            }
            Some(ControlAction::RepeatLast) => {
                let text = if self.last_answer.is_empty() {
                    "Пока нечего повторять.".to_owned()
                } else {
                    self.last_answer.clone()
                };
                self.announce(text, None, AfterAnnouncement::FollowUp);
            }
            Some(ControlAction::StopSpeaking) => {
                self.playback.stop();
                self.dismiss_ringing_alarm();
                self.enter_idle(IdleReason::Stopped);
            }
            Some(ControlAction::EndDialog) => {
                self.playback.stop();
                let _ = self.ui.send(UiEvent::Notice(UiNotice::Done));
                self.enter_idle(quiet_idle);
            }
            None => {
                let _ = self.ui.send(UiEvent::Notice(UiNotice::Done));
                if outcome.keep_listening && !remote {
                    self.listen_after_answer();
                } else {
                    self.enter_idle(quiet_idle);
                }
            }
        }
    }

    fn handle_turn_error(&mut self, error: &str, remote: bool) {
        if remote {
            self.playback.stop();
            self.enter_idle(IdleReason::Silent);
            return;
        }
        tracing::warn!("ход диалога: {error}");
        self.playback.stop();
        // Не будим дом и не комментируем фоновый шум в follow-up.
        match error_reason(error) {
            Some(reason) if !self.follow_up && !self.chimes_muted() => {
                let _ = self.ui.send(UiEvent::Notice(UiNotice::Error));
                self.announce(
                    reason,
                    self.dialog.state_chimes.then_some(ChimeSound::Error),
                    AfterAnnouncement::Idle,
                );
            }
            _ => self.enter_idle(IdleReason::Error),
        }
    }

    pub(super) fn listen_after_answer(&mut self) {
        self.retry_available = true;
        // После запуска или продолжения медиа возвращаем ему громкость
        // сразу после реплики. Для нового запроса остаётся активация.
        if self.muted || self.media_playing() {
            self.enter_idle(IdleReason::Silent);
        } else {
            self.enter_listening(ListenReason::FollowUp);
        }
    }

    pub(super) fn abort_turn(&mut self) {
        self.progress_at = None;
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(ControlResponse::err("запрос отменён"));
        }
        self.turn
            .cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        self.generation = self.generation.wrapping_add(1);
        if let Some(t) = self.task.take() {
            t.abort();
        }
        // Ход прерван: был ли запрос настоящим, уже не узнать.
        self.wake_guard.abandon();
    }
}

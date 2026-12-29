//! Жизненный цикл диалогового хода: запуск STT→LLM→TTS, прогресс,
//! обработка результата, повтор, переход в follow-up и отмена.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use petrovich_agents::{AgentManager, AgentTurnContext, VoiceRoute};
use petrovich_control::{AuthorizedToolExecutor, CallerIdentity};
use petrovich_core::chat::ChatMessage;
use petrovich_core::config::{AgentType, SttAudioFormat};
use petrovich_core::events::{UiEvent, UiNotice, VoiceState};
use petrovich_core::memory::inject_shared;
use petrovich_core::ports::ChimeSound;
use petrovich_tools::ControlAction;

use crate::ipc::ControlResponse;
use crate::turn::{
    play_pcm_audio, run_text_turn, run_turn, speak_text, strip_wake_word, NoRequest, TurnContext,
    TurnOrigin, TurnOutcome, TurnTimings,
};
use crate::wake_guard::FalseWake;

use super::state::{IdleReason, ListenReason, Mode};
use super::{AfterAnnouncement, App};

pub(super) enum RequestInput {
    Voice(Vec<i16>),
    Text {
        text: String,
        speak: bool,
        agent: Option<String>,
    },
}

pub(super) struct TurnEvent {
    pub(super) generation: u64,
    pub(super) result: std::result::Result<TurnOutcome, String>,
    pub(super) switched_agent: Option<String>,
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
        let agents = self.agents.clone();
        let executor = self.executor.clone();
        self.task = Some(tokio::spawn(async move {
            let mut switched_agent = None;
            let request = run_multi_agent_request(
                &ctx,
                &agents,
                &executor,
                snapshot,
                input,
                &mut switched_agent,
            );
            let result = match tokio::time::timeout(timeout, request).await {
                Ok(Ok(o)) => Ok(o),
                Ok(Err(e)) => Err(format!("{e:#}")),
                Err(_) => Err("превышено время ответа".into()),
            };
            let _ = tx
                .send(TurnEvent {
                    generation,
                    result,
                    switched_agent,
                })
                .await;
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
        if let Some(new_id) = ev.switched_agent {
            if self.agents.switch_active(&new_id).is_ok() {
                let _ = self
                    .ui
                    .send(UiEvent::AgentColor(self.agents.active_color_rgb()));
            }
        }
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

/// Диспетчер хода диалога Петровича 2.0:
/// - для нативных голосовых агентов (`openai_live`, `gemini_live`) передаёт PCM16 напрямую
///   и воспроизводит полученный аудиопоток без локальных STT/TTS;
/// - для остальных агентов распознаёт речь через STT, проверяет голосовое переключение /
///   адресное обращение («Муся, ...», «Переключись на Дота»), и направляет ход либо в
///   штатный конвейер встроенного Петровича, либо в выбранного внешнего агента.
async fn run_multi_agent_request(
    ctx: &TurnContext,
    agents: &AgentManager,
    executor: &AuthorizedToolExecutor,
    snapshot: Vec<ChatMessage>,
    input: RequestInput,
    switched_agent: &mut Option<String>,
) -> anyhow::Result<TurnOutcome> {
    let turn_start = Instant::now();
    match input {
        RequestInput::Voice(pcm) => {
            let active = agents.active_agent();
            if let Some(agent) = active.as_ref() {
                if agent.capabilities().native_voice {
                    tracing::info!(
                        "ход диалога (нативный голос): агент «{}» ({})",
                        agent.display_name(),
                        agent.id()
                    );
                    let agent_ctx = make_agent_ctx(ctx, agents, executor, agent.id(), true);
                    let resp = agent.send_audio(&agent_ctx, &pcm).await?;
                    return finish_external_response(ctx, turn_start, 0, true, resp).await;
                }
            }

            let has_multiple_agents = agents.list_statuses().await.len() > 1;
            let active_builtin = agents.active_is_builtin();
            if active_builtin && !has_multiple_agents {
                return run_turn(ctx, snapshot, pcm).await;
            }

            // Распознаём речь через STT, чтобы выполнить голосовую маршрутизацию или
            // передать текст текстовому агенту (Dot, Muse, Hermes, OpenClaw, Builtin).
            let normalized = petrovich_audio::rnnoise::normalize_speech(&pcm);
            let audio = match ctx.stt.audio_format() {
                SttAudioFormat::Flac => petrovich_core::flac::encode_mono(16_000, &normalized),
                SttAudioFormat::Wav => petrovich_core::wav::encode_mono(16_000, &normalized),
            };
            let stt_start = Instant::now();
            let heard = ctx.stt.transcribe(audio).await.context("распознавание")?;
            let stt_ms = stt_start.elapsed().as_millis() as u64;
            let text = strip_wake_word(&heard);
            if text.trim().is_empty() {
                return Ok(TurnOutcome {
                    messages: Vec::new(),
                    spoken: String::new(),
                    control: None,
                    no_request: Some(if !heard.trim().is_empty() {
                        NoRequest::WakeOnly
                    } else {
                        NoRequest::Unclear
                    }),
                    keep_listening: false,
                    timings: TurnTimings {
                        stt_ms,
                        ..TurnTimings::default()
                    },
                });
            }
            tracing::info!("STT ({stt_ms} мс): «{text}»");
            dispatch_text_with_routing(
                ctx,
                agents,
                executor,
                snapshot,
                text,
                true,
                None,
                stt_ms,
                turn_start,
                switched_agent,
            )
            .await
        }
        RequestInput::Text { text, speak, agent } => {
            dispatch_text_with_routing(
                ctx,
                agents,
                executor,
                snapshot,
                text,
                speak,
                agent,
                0,
                turn_start,
                switched_agent,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_text_with_routing(
    ctx: &TurnContext,
    agents: &AgentManager,
    executor: &AuthorizedToolExecutor,
    snapshot: Vec<ChatMessage>,
    text: String,
    speak: bool,
    explicit_agent: Option<String>,
    stt_ms: u64,
    turn_start: Instant,
    switched_agent: &mut Option<String>,
) -> anyhow::Result<TurnOutcome> {
    let (target_agent, prompt) = if let Some(explicit) = explicit_agent {
        let resolved = agents
            .resolve(&explicit)
            .ok_or_else(|| anyhow::anyhow!("агент '{explicit}' не найден"))?;
        (resolved, text)
    } else {
        match agents.route_voice_text(&text) {
            VoiceRoute::SwitchOnly {
                agent_id,
                agent_name,
            } => {
                *switched_agent = Some(agent_id);
                let spoken = format!("Переключил на {agent_name}.");
                if speak {
                    let _ = speak_text(ctx, &spoken).await;
                }
                return Ok(TurnOutcome {
                    messages: Vec::new(),
                    spoken,
                    control: None,
                    no_request: None,
                    keep_listening: true,
                    timings: TurnTimings {
                        stt_ms,
                        local_intent: true,
                        ..TurnTimings::default()
                    },
                });
            }
            VoiceRoute::Addressed {
                agent_id,
                remainder,
                make_active,
                ..
            } => {
                if make_active {
                    *switched_agent = Some(agent_id.clone());
                }
                let resolved = agents
                    .get(&agent_id)
                    .ok_or_else(|| anyhow::anyhow!("агент '{agent_id}' не найден"))?;
                (resolved, remainder)
            }
            VoiceRoute::Active => {
                let active = agents
                    .active_agent()
                    .ok_or_else(|| anyhow::anyhow!("активный агент не настроен"))?;
                (active, text)
            }
        }
    };

    if target_agent.kind() == AgentType::Builtin {
        let mut outcome = run_text_turn(ctx, snapshot, prompt, speak).await?;
        if stt_ms > 0 {
            outcome.timings.stt_ms = stt_ms;
        }
        return Ok(outcome);
    }

    tracing::info!(
        "ход диалога: агент «{}» ({}, {:?})",
        target_agent.display_name(),
        target_agent.id(),
        target_agent.kind()
    );
    let agent_ctx = make_agent_ctx(ctx, agents, executor, target_agent.id(), speak);
    let resp = target_agent.send_text(&agent_ctx, &prompt).await?;
    finish_external_response(ctx, turn_start, stt_ms, speak, resp).await
}

fn make_agent_ctx(
    ctx: &TurnContext,
    agents: &AgentManager,
    executor: &AuthorizedToolExecutor,
    agent_id: &str,
    speak: bool,
) -> AgentTurnContext {
    AgentTurnContext {
        executor: executor.clone(),
        caller: CallerIdentity::Agent(agent_id.to_owned()),
        cancelled: ctx.cancelled.clone(),
        notifications: agents.notifications_sender(),
        speak,
    }
}

async fn finish_external_response(
    ctx: &TurnContext,
    turn_start: Instant,
    stt_ms: u64,
    speak: bool,
    resp: petrovich_agents::AgentResponse,
) -> anyhow::Result<TurnOutcome> {
    let mut timings = TurnTimings {
        stt_ms,
        ..TurnTimings::default()
    };
    if speak {
        if let Some(audio) = resp.audio {
            timings.total_to_voice_ms = Some(turn_start.elapsed().as_millis() as u64);
            play_pcm_audio(ctx, audio.pcm, audio.sample_rate).await?;
        } else if !resp.text.trim().is_empty() {
            let tts_start = Instant::now();
            speak_text(ctx, &resp.text).await?;
            timings.tts_ttfa_ms = Some(tts_start.elapsed().as_millis() as u64);
            timings.total_to_voice_ms = Some(turn_start.elapsed().as_millis() as u64);
        }
    }
    Ok(TurnOutcome {
        // Внешние агенты хранят собственную историю в AgentManager/адаптере,
        // чтобы не смешивать контекст со встроенным Петровичем.
        messages: Vec::new(),
        spoken: resp.text,
        control: resp.control,
        no_request: None,
        keep_listening: resp.keep_listening,
        timings,
    })
}

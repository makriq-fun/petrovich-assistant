//! Один ход диалога: запись уже собрана VAD. Здесь STT, LLM с инструментами,
//! потоковый TTS и воспроизведение. Задача прерывается abort() при бардж-ине.

pub(crate) mod agents;
mod phrases;
mod speech;
#[cfg(test)]
mod tests;

pub use phrases::{is_farewell_phrase, strip_wake_word};
pub use speech::{play_pcm_audio, play_pcm_stream, speak_text};
#[cfg(test)]
pub(crate) use tests::integration_tests;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use petrovich_core::chat::{ChatMessage, LlmEvent, Role, ToolCall, ToolDefinition};
use petrovich_core::config::SttAudioFormat;
use petrovich_core::flac;
use petrovich_core::text::SentenceChunker;
use petrovich_core::wav;
use petrovich_providers::llm::OpenAiLlm;
use petrovich_providers::stt::Stt;
use petrovich_providers::tts::Tts;
use petrovich_tools::{ControlAction, ToolContext};
use serde::Serialize;
use tokio::sync::mpsc::UnboundedSender;

use petrovich_audio::frontend::PlaybackHandle;

use crate::tts_cache::TtsCache;

use phrases::{
    dedup_key, is_filler_tail, is_interjection_only, is_repeat_phrase, is_stop_phrase,
    is_stt_artifact,
};
use speech::Speech;

#[derive(Clone, Debug, Default, Serialize)]
pub struct TurnTimings {
    pub stt_ms: u64,
    pub llm_ttft_ms: Option<u64>,
    pub tts_ttfa_ms: Option<u64>,
    pub total_to_voice_ms: Option<u64>,
    pub local_intent: bool,
}

#[derive(Clone)]
pub struct TurnContext {
    pub agents: Option<agents::Agents>,
    pub recent: crate::local_intent::Recent,
    pub routines: crate::routines::Routines,
    pub night: petrovich_core::config::NightConfig,
    pub llm: Arc<OpenAiLlm>,
    pub stt: Arc<dyn Stt>,
    pub tts: Arc<dyn Tts>,
    pub tts_cache: TtsCache,
    pub tools: ToolContext,
    /// Единый авторизованный шлюз инструментов (включает внешние MCP-инструменты).
    pub executor: Option<petrovich_control::AuthorizedToolExecutor>,
    pub playback: PlaybackHandle,
    pub speech_started: Option<(u64, UnboundedSender<u64>)>,
    pub max_tool_rounds: u8,
    pub local_intents: bool,
    pub follow_up_after_command: bool,
    /// Отмена текущего поручения: ставится демоном при бардж-ине, кнопке и
    /// слове «стоп». Проверяется между раундами и вызовами инструментов.
    pub cancelled: Arc<AtomicBool>,
    /// Откуда пришла реплика. Демон выставляет перед каждым ходом.
    pub origin: TurnOrigin,
    /// Разрешить модели молча пропустить фразу не к ассистенту.
    pub addressee_check: bool,
    /// Запрет действий с последствиями после текста из интернета.
    pub guard_after_web: bool,
}

/// Откуда пришла реплика и насколько уверенно она обращена к ассистенту.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TurnOrigin {
    /// Активация словом, ещё не подтверждённая запросом: детектор мог
    /// сработать на телевизор или чужой разговор.
    Wake,
    /// Пассивное окно follow-up после ответа: могла записаться фоновая речь.
    FollowUp,
    /// Кнопка, текст из панели или уже подтверждённое обращение.
    #[default]
    Direct,
}

impl TurnOrigin {
    fn uncertain(self) -> bool {
        matches!(self, Self::Wake | Self::FollowUp)
    }
}

/// Инструмент для молчаливого пропуска фразы, обращённой не к ассистенту.
/// Предлагается модели только для реплик неуверенного происхождения.
const NOT_FOR_ME_TOOL: &str = "not_for_me";

fn not_for_me_tool() -> ToolDefinition {
    ToolDefinition::new(
        NOT_FOR_ME_TOOL,
        "Вызови ВМЕСТО ответа, если реплика явно обращена не к тебе: слово активации сработало \
         ложно, и записалась фраза из телевизора, радио или чужого разговора, обрывок без \
         вопроса и просьбы. Ничего не говори. Если реплика хоть немного похожа на вопрос или \
         просьбу к тебе, отвечай как обычно.",
        serde_json::json!({"type":"object","properties":{},"required":[],"additionalProperties":false}),
    )
}

pub(crate) use petrovich_control::{
    frame_untrusted, is_guarded_tool, reads_untrusted, GUARDED_REFUSAL,
};

pub struct TurnOutcome {
    pub messages: Vec<ChatMessage>,
    pub spoken: String,
    pub control: Option<ControlAction>,
    pub no_request: Option<NoRequest>,
    /// Стоит ли открывать окно follow-up после этого ответа.
    pub keep_listening: bool,
    pub timings: TurnTimings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoRequest {
    WakeOnly,
    Unclear,
    /// Речь разобрана, но обращена не к ассистенту: междометие после
    /// активации или решение модели. Отвечать нельзя.
    NotAddressed,
}

/// Отменяет оставшиеся инструменты при разрушении хода.
struct AbortOnDrop(Vec<tokio::task::AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

/// Выполняет распознавание и ответ. `system_and_history` — снимок истории
/// без текущей реплики.
pub async fn run_turn(
    ctx: &TurnContext,
    system_and_history: Vec<ChatMessage>,
    pcm: Vec<i16>,
) -> Result<TurnOutcome> {
    let turn_start = Instant::now();
    let pcm = petrovich_audio::rnnoise::normalize_speech(&pcm);
    let audio = match ctx.stt.audio_format() {
        SttAudioFormat::Flac => flac::encode_mono(16_000, &pcm),
        SttAudioFormat::Wav => wav::encode_mono(16_000, &pcm),
    };
    let stt_start = Instant::now();
    let heard = ctx.stt.transcribe(audio).await.context("распознавание")?;
    let stt_ms = stt_start.elapsed().as_millis() as u64;
    let text = strip_wake_word(&heard);
    if text.is_empty() || is_stt_artifact(&text) {
        tracing::info!("STT: речь не распознана ({stt_ms} мс)");
        return Ok(TurnOutcome {
            messages: Vec::new(),
            spoken: String::new(),
            control: None,
            no_request: Some(if !heard.trim().is_empty() && text.is_empty() {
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
    // «Ага», «ну», «да» сразу после срабатывания — не просьба, а обрывок
    // чужого разговора. Если STT при этом услышал имя, человек позвал
    // Петровича и ещё скажет, что нужно.
    if ctx.origin == TurnOrigin::Wake && is_interjection_only(&text) {
        let wake_heard = text != heard.trim();
        tracing::info!("STT: одно междометие после активации ({stt_ms} мс)");
        return Ok(TurnOutcome {
            messages: Vec::new(),
            spoken: String::new(),
            control: None,
            no_request: Some(if wake_heard {
                NoRequest::WakeOnly
            } else {
                NoRequest::NotAddressed
            }),
            keep_listening: false,
            timings: TurnTimings {
                stt_ms,
                ..TurnTimings::default()
            },
        });
    }
    tracing::info!("STT ({stt_ms} мс): «{text}»");
    run_text_turn_inner(ctx, system_and_history, text, true, stt_ms, turn_start).await
}

/// Текстовый ход без STT (для `petrovichctl ask` и Web UI).
pub async fn run_text_turn(
    ctx: &TurnContext,
    system_and_history: Vec<ChatMessage>,
    text: String,
    speak: bool,
) -> Result<TurnOutcome> {
    run_text_turn_inner(ctx, system_and_history, text, speak, 0, Instant::now()).await
}

/// Добавляет в системное сообщение актуальное локальное время и подсказки
/// установленных плагинов, чтобы модель сразу знала текущую дату и устройства.
fn inject_turn_context(messages: &mut Vec<ChatMessage>, tools: &ToolContext) {
    use chrono::{Datelike, Local, Timelike};
    let now = Local::now();
    let weekdays = [
        "понедельник",
        "вторник",
        "среда",
        "четверг",
        "пятница",
        "суббота",
        "воскресенье",
    ];
    let months = [
        "января",
        "февраля",
        "марта",
        "апреля",
        "мая",
        "июня",
        "июля",
        "августа",
        "сентября",
        "октября",
        "ноября",
        "декабря",
    ];
    let mut block = format!(
        "Текущее время: {:02}:{:02}, {}, {} {} {} года.",
        now.hour(),
        now.minute(),
        weekdays[now.weekday().num_days_from_monday() as usize],
        now.day(),
        months[now.month0() as usize],
        now.year()
    );
    if let Some(plugin_hints) = tools.plugin_prompts() {
        block.push_str("\n\n");
        block.push_str(&plugin_hints);
    }
    if let Some(system) = messages.iter_mut().find(|m| m.role == Role::System) {
        let mut content = system.content.take().unwrap_or_default();
        if !content.trim().is_empty() {
            content.push_str("\n\n");
        }
        content.push_str(&block);
        system.content = Some(content);
    } else {
        messages.insert(0, ChatMessage::system(block));
    }
}

async fn run_text_turn_inner(
    ctx: &TurnContext,
    system_and_history: Vec<ChatMessage>,
    text: String,
    speak: bool,
    stt_ms: u64,
    turn_start: Instant,
) -> Result<TurnOutcome> {
    let mut timings = TurnTimings {
        stt_ms,
        ..TurnTimings::default()
    };
    if is_stop_phrase(&text) {
        tracing::info!("локальная команда остановки");
        return Ok(TurnOutcome {
            messages: Vec::new(),
            spoken: String::new(),
            control: Some(ControlAction::StopSpeaking),
            no_request: None,
            keep_listening: false,
            timings,
        });
    }
    if ctx.cancelled.load(Ordering::Acquire) {
        bail!("поручение отменено");
    }
    let routine = ctx.routines.voice(&text, &ctx.tools).await;
    if routine.is_none() && is_farewell_phrase(&text) {
        tracing::info!("локальное завершение диалога: «{text}»");
        return Ok(TurnOutcome {
            messages: Vec::new(),
            spoken: String::new(),
            control: Some(ControlAction::EndDialog),
            no_request: None,
            keep_listening: false,
            timings,
        });
    }
    if routine.is_none() && is_repeat_phrase(&text) {
        tracing::info!("локальная команда повтора");
        return Ok(TurnOutcome {
            messages: Vec::new(),
            spoken: String::new(),
            control: Some(ControlAction::RepeatLast),
            no_request: None,
            keep_listening: false,
            timings,
        });
    }
    if ctx.cancelled.load(Ordering::Acquire) {
        bail!("поручение отменено");
    }
    let local = if let Some(spoken) = routine {
        ctx.recent.clear();
        Some(crate::local_intent::LocalReply {
            spoken,
            is_command: true,
            silent_at_night: false,
        })
    } else if ctx.local_intents {
        crate::local_intent::try_handle(&text, &ctx.tools, &ctx.recent).await
    } else {
        None
    };
    if let Some(local) = local {
        timings.local_intent = true;
        let silent = ctx.night.active() && ctx.night.silent_lights && local.silent_at_night;
        if speak && !silent {
            let mut speech = Speech::new(ctx, turn_start);
            speech
                .play(futures_util::stream::iter([local.spoken.clone()]), true)
                .await?;
            ctx.playback.wait_idle().await?;
            timings.tts_ttfa_ms = speech.first_tts_ms;
            timings.total_to_voice_ms = speech.total_to_voice_ms;
        }
        log_timings(&timings);
        return Ok(TurnOutcome {
            messages: vec![
                ChatMessage::user(text),
                ChatMessage::assistant(&local.spoken),
            ],
            control: None,
            no_request: None,
            keep_listening: ctx.follow_up_after_command
                || !local.is_command
                || local.spoken.ends_with('?'),
            spoken: local.spoken,
            timings,
        });
    }
    let mut tools = match &ctx.executor {
        Some(exec) => exec.definitions_for(&petrovich_control::CallerIdentity::Builtin),
        None => ctx.tools.definitions(),
    };
    if ctx.agents.is_some() && ctx.max_tool_rounds > 0 {
        tools.push(agents::definition());
    }
    let mut new_messages = vec![ChatMessage::user(text)];
    let mut messages = system_and_history;
    inject_turn_context(&mut messages, &ctx.tools);
    messages.extend(new_messages.clone());
    let mut answer = AnswerText::default();
    let mut speech = Speech::new(ctx, turn_start);
    let mut control = None;
    let mut final_text: Option<String> = None;
    let mut seen_calls = std::collections::HashSet::new();
    let mut command_tool_ran = false;
    // В ход попали внешние данные: дальше действия с последствиями
    // запрещены (см. `is_guarded_tool`).
    let mut untrusted_seen = false;
    // Фразу неуверенного происхождения модель может молча пропустить, но
    // только первым действием, пока ничего не сказано и не сделано.
    let offer_not_for_me = speak && ctx.addressee_check && ctx.origin.uncertain();
    let final_round = ctx.max_tool_rounds;
    let llm_start = Instant::now();
    for round in 0..=final_round {
        if ctx.cancelled.load(Ordering::Acquire) {
            bail!("поручение отменено");
        }
        // После лимита ходов всё равно просим итог, но уже без схем
        // инструментов: иначе модель повторяет вызовы, а пользователь
        // остаётся без ответа.
        let force_final = round == final_round;
        if force_final {
            tracing::warn!("лимит вызовов инструментов; финальный ответ без инструментов");
        }
        let mut round_tools = if force_final {
            Vec::new()
        } else {
            tools.clone()
        };
        if untrusted_seen && ctx.guard_after_web {
            // Не предлагать модели критичные системные действия после внешнего текста.
            round_tools.retain(|t| {
                !is_guarded_tool(&t.function.name)
                    && !ctx.tools.is_plugin(&t.function.name)
                    && !ctx
                        .executor
                        .as_ref()
                        .is_some_and(|e| e.is_external_tool(&t.function.name))
            });
        }
        if !force_final && round == 0 && offer_not_for_me {
            round_tools.push(not_for_me_tool());
        }
        let round_messages = {
            let mut snapshot = messages.clone();
            trim_tool_history(&mut snapshot);
            if force_final
                || (round_tools.is_empty() && snapshot.iter().any(|m| m.role == Role::Tool))
            {
                final_round_messages(&snapshot)
            } else {
                snapshot
            }
        };
        let (sentences, ready) = tokio::sync::mpsc::channel(2);
        let (result, ()) = tokio::try_join!(
            read_round(
                ctx,
                round_messages,
                round_tools,
                &mut answer,
                sentences,
                llm_start,
                &mut timings.llm_ttft_ms,
            ),
            async {
                if speak {
                    speech
                        .play(
                            futures_util::stream::unfold(ready, |mut ready| async {
                                ready.recv().await.map(|sentence| (sentence, ready))
                            }),
                            false,
                        )
                        .await
                } else {
                    let mut ready = ready;
                    while ready.recv().await.is_some() {}
                    Ok(())
                }
            },
        )?;
        let (round_spoken, calls) = result;
        match calls {
            Some(calls) if !calls.is_empty() => {
                if force_final {
                    tracing::warn!("лимит вызовов инструментов; отвечаю тем, что уже сказано");
                    if !round_spoken.trim().is_empty() {
                        final_text = Some(round_spoken.trim().to_owned());
                    }
                    break;
                }
                if calls.iter().all(|c| c.function.name == NOT_FOR_ME_TOOL)
                    && answer.spoken.trim().is_empty()
                {
                    // Ложная активация или фоновая речь: молчим и не
                    // засоряем историю диалога чужой репликой.
                    tracing::info!("модель: реплика обращена не к ассистенту, молчу");
                    return Ok(TurnOutcome {
                        messages: Vec::new(),
                        spoken: String::new(),
                        control: None,
                        no_request: Some(NoRequest::NotAddressed),
                        keep_listening: false,
                        timings,
                    });
                }
                let assistant = ChatMessage {
                    role: petrovich_core::chat::Role::Assistant,
                    content: (!round_spoken.trim().is_empty())
                        .then(|| round_spoken.trim().to_owned()),
                    tool_calls: Some(calls.clone()),
                    tool_call_id: None,
                    name: None,
                };
                messages.push(assistant.clone());
                new_messages.push(assistant);
                // Независимые вызовы выполняются параллельно (например, управление
                // несколькими умными устройствами или несколько поисков сразу).
                let limit = Arc::new(tokio::sync::Semaphore::new(8));
                type ToolJob = tokio::task::JoinHandle<Result<(petrovich_tools::ToolResult, bool)>>;
                let mut jobs: Vec<Option<ToolJob>> = Vec::with_capacity(calls.len());
                let mut skipped = Vec::with_capacity(calls.len());
                for call in &calls {
                    let name = call.function.name.as_str();
                    if name == NOT_FOR_ME_TOOL {
                        jobs.push(None);
                        skipped.push(Some(
                            "Пропущено: ответ уже начат, просто закончи его.".to_owned(),
                        ));
                        continue;
                    }
                    let plugin = ctx.tools.is_plugin(name);
                    let external_mcp = ctx
                        .executor
                        .as_ref()
                        .is_some_and(|e| e.is_external_tool(name));
                    if untrusted_seen
                        && ctx.guard_after_web
                        && (plugin || external_mcp || is_guarded_tool(name))
                    {
                        tracing::warn!("инструмент {name} отклонён: в ходе есть внешние данные");
                        jobs.push(None);
                        skipped.push(Some(GUARDED_REFUSAL.to_owned()));
                        continue;
                    }
                    if plugin || external_mcp || is_command_tool(name) {
                        command_tool_ran = true;
                    }
                    let dedup = matches!(name, "youtube" | "web_search" | "web_fetch" | "weather");
                    let first = !dedup
                        || seen_calls
                            .insert((call.function.name.clone(), call.function.arguments.clone()));
                    if first {
                        let tools = ctx.tools.clone();
                        let executor = ctx.executor.clone();
                        let agents = ctx.agents.clone();
                        let llm = ctx.llm.clone();
                        let name = call.function.name.clone();
                        let args = call.function.arguments.clone();
                        let limit = limit.clone();
                        jobs.push(Some(tokio::spawn(async move {
                            let permit = limit.acquire().await;
                            let result = if name == "subagent" {
                                if let Some(exec) = &executor {
                                    match exec.check_permission(
                                        &petrovich_control::CallerIdentity::Builtin,
                                        "subagent",
                                        false,
                                    ) {
                                        petrovich_control::PermissionDecision::Allow => {}
                                        petrovich_control::PermissionDecision::Deny(reason)
                                        | petrovich_control::PermissionDecision::RequireConfirmation(
                                            reason,
                                        ) => {
                                            drop(permit);
                                            return Err(anyhow::anyhow!("{reason}"));
                                        }
                                    }
                                }
                                let untrusted = reads_untrusted(&name, &args);
                                agents
                                    .context("Субагенты отключены")?
                                    .execute(llm, tools, &args)
                                    .await
                                    .map(|r| (r, untrusted))
                            } else if let Some(exec) = executor {
                                let scoped = exec.scoped_tools(tools);
                                let out = scoped
                                    .execute(
                                        &petrovich_control::CallerIdentity::Builtin,
                                        &name,
                                        &args,
                                        false,
                                    )
                                    .await?;
                                let untrusted = out.untrusted || reads_untrusted(&name, &args);
                                Ok((
                                    petrovich_tools::ToolResult {
                                        content: out.content,
                                        control: out.control,
                                    },
                                    untrusted,
                                ))
                            } else {
                                let untrusted =
                                    tools.is_untrusted_plugin(&name) || reads_untrusted(&name, &args);
                                tools.execute(&name, &args).await.map(|r| (r, untrusted))
                            };
                            drop(permit);
                            result
                        })));
                        skipped.push(None);
                    } else {
                        jobs.push(None);
                        skipped.push(Some(
                            "Повторный вызов с теми же аргументами проигнорирован.".to_owned(),
                        ));
                    }
                }
                // Отмена хода (бардж-ин, кнопка, «стоп») должна обрывать
                // уже запущенные инструменты, а не оставлять их работать.
                let _abort_guard = AbortOnDrop(
                    jobs.iter()
                        .flatten()
                        .map(tokio::task::JoinHandle::abort_handle)
                        .collect(),
                );
                let mut results = Vec::with_capacity(calls.len());
                for (call, job) in calls.iter().zip(jobs) {
                    let fallback_untrusted = ctx.tools.is_untrusted_plugin(&call.function.name)
                        || ctx
                            .executor
                            .as_ref()
                            .is_some_and(|e| e.is_untrusted_tool(&call.function.name))
                        || reads_untrusted(&call.function.name, &call.function.arguments);
                    let (outcome, untrusted) = match (job, skipped.remove(0)) {
                        (Some(handle), _) => match handle.await {
                            Ok(Ok((r, untrusted))) => ((r.content, r.control), untrusted),
                            Ok(Err(e)) => (
                                (format!("Ошибка инструмента: {e:#}"), None),
                                fallback_untrusted,
                            ),
                            Err(e) if e.is_cancelled() => {
                                (("Выполнение отменено.".to_owned(), None), false)
                            }
                            Err(e) => ((format!("Ошибка инструмента: {e}"), None), false),
                        },
                        (None, reason) => (
                            (reason.unwrap_or_else(|| "Вызов пропущен.".to_owned()), None),
                            false,
                        ),
                    };
                    results.push((
                        call.id.clone(),
                        call.function.name.clone(),
                        outcome,
                        untrusted,
                    ));
                }
                for (id, name, (content, ctrl), untrusted) in results {
                    tracing::debug!("инструмент {name}: результат получен");
                    if control.is_none() {
                        control = ctrl;
                    }
                    // Вызовы этого раунда модель выбрала до чтения страницы,
                    // поэтому запрет действует со следующего раунда.
                    let content = if untrusted {
                        untrusted_seen = true;
                        frame_untrusted(content)
                    } else {
                        content
                    };
                    let msg = ChatMessage::tool_result(&id, &name, content);
                    messages.push(msg.clone());
                    new_messages.push(msg);
                }
                if ctx.cancelled.load(Ordering::Acquire) {
                    bail!("поручение отменено");
                }
                if control.is_some() {
                    break;
                }
            }
            _ => {
                if !round_spoken.trim().is_empty() {
                    final_text = Some(round_spoken.trim().to_owned());
                }
                break;
            }
        }
    }
    // Если весь ответ — короткий вопрос, пользователь должен его услышать.
    if answer.spoken.is_empty() {
        if let Some(tail) = answer.dropped_tail.take() {
            if speak {
                speech
                    .play(futures_util::stream::iter([tail.clone()]), false)
                    .await?;
            }
            answer.spoken = tail.clone();
            final_text = Some(tail);
        }
    }
    if let Some(text) = final_text {
        new_messages.push(ChatMessage::assistant(text));
    }
    if speech.started {
        ctx.playback
            .wait_idle()
            .await
            .context("воспроизведение ответа")?;
    }
    timings.tts_ttfa_ms = speech.first_tts_ms;
    timings.total_to_voice_ms = speech.total_to_voice_ms;
    log_timings(&timings);
    let asks_question = answer.spoken.trim_end().ends_with('?');
    let keep_listening = asks_question || !command_tool_ran || ctx.follow_up_after_command;
    Ok(TurnOutcome {
        messages: new_messages,
        spoken: answer.spoken,
        control,
        no_request: None,
        keep_listening,
        timings,
    })
}

fn is_command_tool(name: &str) -> bool {
    matches!(
        name,
        "smart_home"
            | "timer"
            | "alarm"
            | "wait"
            | "subagent"
            | "schedule"
            | "routine"
            | "volume"
            | "music"
            | "youtube"
            | "computer"
            | "bluetooth"
            | "remember"
            | "forget"
    )
}

fn log_timings(t: &TurnTimings) {
    tracing::info!(
        "тайминги: stt={}ms llm_ttft={}ms tts_ttfa={}ms total_to_voice={}ms local={}",
        t.stt_ms,
        t.llm_ttft_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".into()),
        t.tts_ttfa_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".into()),
        t.total_to_voice_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".into()),
        t.local_intent,
    );
}

#[derive(Default)]
struct AnswerText {
    spoken: String,
    keys: std::collections::HashSet<String>,
    dropped_tail: Option<String>,
}

impl AnswerText {
    async fn queue(
        &mut self,
        sentence: String,
        round: &mut String,
        ready: &tokio::sync::mpsc::Sender<String>,
    ) -> Result<()> {
        if is_filler_tail(&sentence) {
            self.dropped_tail = Some(sentence);
        } else if self.keys.insert(dedup_key(&sentence)) {
            for text in [&mut self.spoken, round] {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&sentence);
            }
            ready
                .send(sentence)
                .await
                .context("очередь озвучки закрыта")?;
        }
        Ok(())
    }
}

async fn read_round(
    ctx: &TurnContext,
    messages: Vec<ChatMessage>,
    tools: Vec<ToolDefinition>,
    answer: &mut AnswerText,
    ready: tokio::sync::mpsc::Sender<String>,
    llm_start: Instant,
    llm_ttft_ms: &mut Option<u64>,
) -> Result<(String, Option<Vec<ToolCall>>)> {
    let mut chunker = SentenceChunker::default();
    let mut round = String::new();
    let mut calls = None;
    match ctx.llm.chat_stream(messages, tools.clone()).await {
        Ok(mut events) => {
            while let Some(event) = events.recv().await {
                match event {
                    LlmEvent::TextDelta(text) => {
                        if llm_ttft_ms.is_none() && !text.trim().is_empty() {
                            *llm_ttft_ms = Some(llm_start.elapsed().as_millis() as u64);
                        }
                        let mut sentences = Vec::new();
                        chunker.push(&text, &mut sentences);
                        for sentence in sentences {
                            answer.queue(sentence, &mut round, &ready).await?;
                        }
                    }
                    LlmEvent::ToolCalls(tool_calls) => {
                        if llm_ttft_ms.is_none() {
                            *llm_ttft_ms = Some(llm_start.elapsed().as_millis() as u64);
                        }
                        calls = Some(tool_calls);
                    }
                    LlmEvent::Error(error) => {
                        calls = Some(recover_tool_error(&error, &tools)?);
                        break;
                    }
                    LlmEvent::Done { .. } => break,
                }
            }
        }
        Err(error) => calls = Some(recover_tool_error(&format!("{error:#}"), &tools)?),
    }
    if let Some(sentence) = chunker.flush() {
        answer.queue(sentence, &mut round, &ready).await?;
    }
    Ok((round, calls))
}

fn recover_tool_error(error: &str, tools: &[ToolDefinition]) -> Result<Vec<ToolCall>> {
    let call = petrovich_providers::llm::repair_failed_tool_call(error, tools)
        .with_context(|| format!("LLM: {error}"))?;
    tracing::warn!("LLM: исправлен вызов инструмента {}", call.function.name);
    Ok(vec![call])
}

/// Ограничивает суммарный размер результатов инструментов в контексте.
/// Двадцать раундов по несколько результатов иначе превышают контекст
/// модели и память колонки; старые результаты заменяются заглушкой, свежие
/// остаются целиком.
fn trim_tool_history(messages: &mut [ChatMessage]) {
    const MAX_TOOL_CHARS: usize = 24_000;
    let mut total: usize = messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| m.content.as_deref().unwrap_or_default().chars().count())
        .sum();
    if total <= MAX_TOOL_CHARS {
        return;
    }
    for msg in messages.iter_mut().filter(|m| m.role == Role::Tool) {
        if total <= MAX_TOOL_CHARS {
            break;
        }
        let len = msg.content.as_deref().unwrap_or_default().chars().count();
        if len > 0 {
            msg.content = Some(
                "Результат инструмента опущен: контекст переполнен, используйте более свежие данные."
                    .to_owned(),
            );
            total = total.saturating_sub(len);
        }
    }
}

/// История для финального раунда без схем инструментов. `tool_calls` и
/// `role=tool` из неё убираются: gpt-oss на Groq видит прошлые вызовы и
/// пытается вызвать инструмент, которого в запросе нет, — приходит
/// `tool_use_failed` внутри SSE, и ход диалога обрывается ошибкой.
/// Результаты инструментов сохраняем обычным текстом, иначе модели не из
/// чего собрать ответ.
fn final_round_messages(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let mut out = Vec::with_capacity(messages.len() + 1);
    for msg in messages {
        match msg.role {
            Role::Tool => {
                let name = msg.name.as_deref().unwrap_or("инструмент");
                out.push(ChatMessage::user(format!(
                    "Результат инструмента {name}: {}",
                    msg.content.as_deref().unwrap_or_default()
                )));
            }
            Role::Assistant if msg.tool_calls.is_some() => {
                if let Some(text) = msg.content.as_deref().filter(|t| !t.trim().is_empty()) {
                    out.push(ChatMessage::assistant(text));
                }
            }
            _ => out.push(msg.clone()),
        }
    }
    out.push(ChatMessage::user(
        "Инструменты больше недоступны. Ответь на вопрос пользователя по уже полученным \
         результатам, не вызывая инструменты.",
    ));
    out
}

//! Юнит- и интеграционные тесты хода диалога.

use super::phrases::*;
use super::speech::{queue_speech, PcmFrames, Speech};
use super::*;

#[test]
fn strips_russian_and_english_wake_word() {
    assert_eq!(strip_wake_word("Петрович, какая погода?"), "какая погода?");
    assert_eq!(strip_wake_word("petrovich what time"), "what time");
    assert_eq!(strip_wake_word("погода"), "погода");
    assert_eq!(strip_wake_word("Петрович"), "");
    assert_eq!(
        strip_wake_word("эй, Петрович, включи музыку"),
        "включи музыку"
    );
    assert_eq!(strip_wake_word("Слушай, Петрович: громче"), "громче");
    assert_eq!(strip_wake_word("слушай музыку"), "слушай музыку");
    // STT перевирает имя: без среза оно уходило в модель как запрос.
    assert_eq!(strip_wake_word("Петмович"), "");
    assert_eq!(strip_wake_word("Петровитч, который час?"), "который час?");
    assert_eq!(strip_wake_word("петровна"), "петровна");
    assert!(is_stt_artifact("Продолжение следует..."));
    assert!(!is_stt_artifact("Какая сегодня погода?"));
}

#[test]
fn dedup_key_ignores_case_and_punctuation() {
    assert_eq!(
        dedup_key("Ошибка: внутренний сбой Spotify!"),
        dedup_key("ошибка внутренний сбой spotify")
    );
    assert_ne!(dedup_key("Уже играет."), dedup_key("Уже поставил."));
}

#[test]
fn drops_invitation_tails() {
    for s in [
        "Что дальше?",
        "Что дальше, Макс?",
        "Чем помочь?",
        "Что ещё?",
        "Куда дальше?",
        "Продолжим?",
    ] {
        assert!(is_filler_tail(s), "{s}");
    }
    for s in [
        "Уже играет.",
        "Что дальше делать с этим списком?",
        "Что дальше делать?",
        "Куда дальше ехать?",
        "Включил любимые треки.",
    ] {
        assert!(!is_filler_tail(s), "{s}");
    }
}

#[test]
fn recognizes_repeat_phrases() {
    for s in [
        "Повтори",
        "повтори, пожалуйста",
        "Скажи ещё раз",
        "что ты сказал",
    ] {
        assert!(is_repeat_phrase(s), "{s}");
    }
    for s in ["повтори за мной", "какая погода", "ещё раз включи"]
    {
        assert!(!is_repeat_phrase(s), "{s}");
    }
}

#[test]
fn recognizes_stop_phrases() {
    for s in [
        "Стоп",
        "стоп!",
        "Пауза",
        "пауза.",
        "На паузу",
        "Хватит.",
        "Замолчи, пожалуйста",
        "отмена",
        "отбой",
    ] {
        assert!(is_stop_phrase(s), "{s}");
    }
    for s in [
        "останови таймер",
        "стоп-кран",
        "что такое пауза",
        "какая погода",
    ] {
        assert!(!is_stop_phrase(s), "{s}");
    }
}

pub(crate) mod integration_tests {
    use super::*;
    use bytes::Bytes;
    use futures_util::StreamExt;
    use petrovich_core::chat::FunctionCall;
    use petrovich_core::chat::ToolDefinition;
    use petrovich_core::config::{LlmConfig, ToolsConfig};
    use petrovich_core::ports::{VolumeControl, VolumeStatus};
    use petrovich_core::Secrets;
    use petrovich_providers::tts::AudioStream;
    use petrovich_tools::{AlarmManager, TimerManager, ToolContext, Web};
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    struct FakeStt;
    #[async_trait::async_trait]
    impl Stt for FakeStt {
        async fn transcribe(&self, _wav: Vec<u8>) -> Result<String> {
            Ok("Петрович, который час".into())
        }
    }

    struct FakeTts;
    #[async_trait::async_trait]
    impl Tts for FakeTts {
        async fn synthesize(&self, _text: &str) -> Result<AudioStream> {
            Ok(AudioStream {
                format: petrovich_core::config::TtsFormat::Pcm,
                sample_rate: 24_000,
                channels: 1,
                stream: futures_util::stream::once(async { Ok(Bytes::from_static(&[0, 0])) })
                    .boxed(),
            })
        }
        fn audio_format(&self) -> petrovich_core::config::TtsFormat {
            petrovich_core::config::TtsFormat::Pcm
        }
        fn sample_rate(&self) -> u32 {
            24_000
        }
    }

    struct PrefetchTts(Arc<tokio::sync::Notify>);

    #[async_trait::async_trait]
    impl Tts for PrefetchTts {
        async fn synthesize(&self, text: &str) -> Result<AudioStream> {
            let first = text.starts_with("Первое");
            let second_started = self.0.clone();
            if !first {
                second_started.notify_one();
            }
            Ok(AudioStream {
                format: self.audio_format(),
                sample_rate: self.sample_rate(),
                channels: 1,
                stream: futures_util::stream::once(async move {
                    if first {
                        second_started.notified().await;
                    }
                    Ok(Bytes::from_static(&[0, 0]))
                })
                .boxed(),
            })
        }

        fn audio_format(&self) -> petrovich_core::config::TtsFormat {
            petrovich_core::config::TtsFormat::Pcm
        }

        fn sample_rate(&self) -> u32 {
            24_000
        }
    }

    struct CountingTts {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Tts for CountingTts {
        async fn synthesize(&self, _text: &str) -> Result<AudioStream> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(AudioStream {
                format: petrovich_core::config::TtsFormat::Pcm,
                sample_rate: 24_000,
                channels: 1,
                stream: futures_util::stream::once(async { Ok(Bytes::from_static(&[0, 0, 0, 0])) })
                    .boxed(),
            })
        }
        fn audio_format(&self) -> petrovich_core::config::TtsFormat {
            petrovich_core::config::TtsFormat::Pcm
        }
        fn sample_rate(&self) -> u32 {
            24_000
        }
    }

    pub(crate) struct FakeVolume;
    impl VolumeControl for FakeVolume {
        fn get(&self) -> petrovich_core::Result<VolumeStatus> {
            Ok(VolumeStatus {
                percent: 50,
                muted: false,
            })
        }
        fn set_percent(&self, p: i32) -> petrovich_core::Result<VolumeStatus> {
            Ok(VolumeStatus {
                percent: p,
                muted: false,
            })
        }
        fn step(&self, d: i32) -> petrovich_core::Result<VolumeStatus> {
            Ok(VolumeStatus {
                percent: 50 + d,
                muted: false,
            })
        }
    }

    async fn serve(responses: Vec<&'static str>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for body in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    /// Читает заголовки и тело HTTP-запроса.
    async fn read_http_request(sock: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            let n = sock.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                return String::new();
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
        let len: usize = headers
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        while buf.len() < header_end + len {
            let n = sock.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        String::from_utf8_lossy(&buf[header_end..(header_end + len).min(buf.len())]).into_owned()
    }

    /// Первый запрос получает HTTP 400 `tool_use_failed`, второй — обычный
    /// ответ. Проверяет, что ход не обрывается и исправленный вызов
    /// инструмента действительно выполняется.
    async fn serve_tool_error_then_answer() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let body = r#"{"error":{"code":"tool_use_failed","failed_generation":"{\"name\":\"time\",\"arguments\":{}}"}}"#;
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;

            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Сейчас полдень.\"}}]}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        });
        format!("http://{addr}")
    }

    /// Отвечает на запросы по порядку; если схемы инструментов нет, а в
    /// истории остались `tool_calls`/`role=tool`, возвращает ту же ошибку,
    /// что и Groq: HTTP 200 с `tool_use_failed` внутри SSE.
    async fn serve_tool_history_check(
        responses: Vec<&'static str>,
    ) -> (String, mpsc::UnboundedReceiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            for body in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut sock).await;
                let _ = tx.send(req.clone());
                let has_tools = req.contains("\"tools\"");
                let has_history =
                    req.contains("\"tool_calls\"") || req.contains("\"role\":\"tool\"");
                let payload = if !has_tools && has_history {
                    "event: error\ndata: {\"error\":{\"message\":\"Tool choice is none, but model called a tool\",\"code\":\"tool_use_failed\",\"status_code\":400}}\n\n"
                } else {
                    body
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (format!("http://{addr}"), rx)
    }

    pub(crate) fn ctx(url: String) -> TurnContext {
        let cfg = LlmConfig {
            base_url: url,
            stream: true,
            retries: 0,
            timeout_ms: 5000,
            ..LlmConfig::default()
        };
        let llm = Arc::new(OpenAiLlm::new(&cfg, &Secrets::default()).unwrap());
        let (ui, _ui_rx) = mpsc::unbounded_channel();
        let (ann, _ann_rx) = mpsc::channel(4);
        let (alarm_ann, _alarm_rx) = mpsc::channel(4);
        let timers = TimerManager::new(ui.clone(), ann);
        let alarms = AlarmManager::new(ui.clone(), alarm_ann);
        let tools_cfg = ToolsConfig {
            disabled: vec![
                "alarm".into(),
                "music".into(),
                "youtube".into(),
                "emotion".into(),
                "web_search".into(),
                "web_fetch".into(),
                "weather".into(),
                "computer".into(),
                "bluetooth".into(),
                "smart_home".into(),
                "remember".into(),
                "forget".into(),
                "run_code".into(),
                "reset_dialog".into(),
                "stop".into(),
                "wait".into(),
                "schedule".into(),
                "routine".into(),
            ],
            ..ToolsConfig::default()
        };
        let tools = ToolContext::new(
            Arc::new(FakeVolume),
            None,
            timers,
            alarms,
            Web::new(5000, 100_000, true).unwrap(),
            ui.clone(),
            tools_cfg,
            5,
        );
        TurnContext {
            agents: None,
            recent: Default::default(),
            routines: Default::default(),
            night: Default::default(),
            llm,
            stt: Arc::new(FakeStt),
            tts: Arc::new(FakeTts),
            tts_cache: crate::tts_cache::TtsCache::default(),
            tools,
            executor: None,
            playback: PlaybackHandle::detached(),
            speech_started: None,
            max_tool_rounds: 2,
            local_intents: false,
            follow_up_after_command: true,
            cancelled: Arc::new(AtomicBool::new(false)),
            origin: TurnOrigin::Direct,
            addressee_check: true,
            guard_after_web: true,
        }
    }

    #[test]
    fn stereo_pcm_survives_splits_inside_samples_and_frames() {
        let pcm: Vec<u8> = [200i16, -100, 800, -400]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        for size in 1..=pcm.len() {
            let mut frames = PcmFrames::new(2);
            let mono: Vec<i16> = pcm
                .chunks(size)
                .flat_map(|bytes| frames.push(bytes))
                .collect();
            assert_eq!(mono, [50, 200], "chunk size {size}");
            assert!(frames.pending.is_empty());
        }
    }

    #[tokio::test]
    async fn local_corrections_without_llm() {
        let mut c = ctx("http://127.0.0.1:1".into());
        c.local_intents = true;
        let ask = |text: &str| run_text_turn(&c, vec![], text.to_owned(), false);
        assert!(ask("Громкость тридцать процентов")
            .await
            .unwrap()
            .spoken
            .contains("30%"));
        assert!(ask("Верни как было").await.unwrap().spoken.contains("50%"));
        assert!(
            ask("Не ставь таймер на 5 минут")
                .await
                .unwrap()
                .timings
                .local_intent
        );
        let timers = c.tools.timer_manager();
        assert_eq!(timers.count().await, 0);
        let first = ask("Поставь таймер на пять минут").await.unwrap();
        assert!(first.keep_listening && first.timings.local_intent);
        let id = timers.list().await[0].id;
        assert!(ask("Ой, на десять")
            .await
            .unwrap()
            .spoken
            .contains("10 минут"));
        let list = timers.list().await;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, id);
        assert!((598..=600).contains(&list[0].remaining_s));
        ask("Верни как было").await.unwrap();
        assert!((296..=300).contains(&timers.list().await[0].remaining_s));
        c.follow_up_after_command = false;
        assert!(
            !run_text_turn(&c, vec![], "Таймер на полчаса".into(), false)
                .await
                .unwrap()
                .keep_listening
        );
    }

    #[tokio::test]
    async fn phrase_runs_before_farewell() {
        let c = ctx("http://127.0.0.1:1".into());
        let reply = run_text_turn(
            &c,
            vec![],
            "Когда скажу спокойной ночи, скажи до завтра".into(),
            false,
        )
        .await
        .unwrap();
        assert!(reply.spoken.contains("Сохранил"));
        let reply = run_text_turn(&c, vec![], "Спокойной ночи!".into(), false)
            .await
            .unwrap();
        assert_eq!(reply.spoken, "до завтра");
    }
    #[tokio::test]
    async fn latency_is_recorded_before_end_of_stream() {
        let c = ctx("http://127.0.0.1:1".into());
        let mut speech = Speech::new(&c, Instant::now());
        let start = Instant::now();
        let stream = futures_util::stream::iter([Ok(Bytes::from_static(&[0, 0]))])
            .chain(futures_util::stream::once(async {
                tokio::time::sleep(Duration::from_millis(70)).await;
                Ok(Bytes::from_static(&[0, 0]))
            }))
            .boxed();
        let audio = AudioStream {
            format: petrovich_core::config::TtsFormat::Pcm,
            sample_rate: 24000,
            channels: 1,
            stream,
        };
        queue_speech(&mut speech, audio, false, start)
            .await
            .unwrap();
        assert!(
            speech.total_to_voice_ms.unwrap() + 50 < speech.turn_start.elapsed().as_millis() as u64
        );
        assert!(speech.first_tts_ms.unwrap() + 50 < start.elapsed().as_millis() as u64);
    }

    #[tokio::test]
    async fn speak_text_caches_phrase() {
        let mut c = ctx("http://127.0.0.1:1".into());
        let (started, mut starts) = mpsc::unbounded_channel();
        c.speech_started = Some((7, started));
        let calls = Arc::new(AtomicUsize::new(0));
        c.tts = Arc::new(CountingTts {
            calls: calls.clone(),
        });
        speak_text(&c, "Таймер сработал.").await.unwrap();
        assert_eq!(starts.try_recv().unwrap(), 7);
        assert!(starts.try_recv().is_err());
        speak_text(&c, "Таймер сработал.").await.unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(c.tts_cache.len().await, 1);
    }

    #[tokio::test]
    async fn turn_starts_next_synthesis_while_current_audio_is_streaming() {
        let url = serve(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"Первое предложение. Второе предложение.\"}}]}\n\ndata: [DONE]\n\n",
        ])
        .await;
        let mut ctx = ctx(url);
        ctx.tts = Arc::new(PrefetchTts(Arc::default()));
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run_turn(&ctx, vec![ChatMessage::system("s")], vec![0; 1600]),
        )
        .await
        .expect("следующая фраза должна синтезироваться параллельно")
        .unwrap();
        assert_eq!(outcome.spoken, "Первое предложение. Второе предложение.");
    }

    #[tokio::test]
    async fn text_turn_returns_history() {
        let url = serve(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"Сейчас полдень.\"}}]}\n\ndata: [DONE]\n\n",
        ])
        .await;
        let c = ctx(url);
        let out = run_turn(&c, vec![ChatMessage::system("s")], vec![0; 1600])
            .await
            .unwrap();
        assert!(out.spoken.contains("полдень"));
        assert_eq!(out.messages.len(), 2);
        assert_eq!(out.messages[1].content.as_deref(), Some("Сейчас полдень."));
    }

    #[tokio::test]
    async fn repaired_tool_call_does_not_abort_the_turn() {
        let url = serve_tool_error_then_answer().await;
        let c = ctx(url);
        let out = run_turn(&c, vec![ChatMessage::system("s")], vec![0; 1600])
            .await
            .unwrap();
        assert!(out.spoken.contains("полдень"), "{}", out.spoken);
        assert!(out.messages.iter().any(|m| {
            m.role == petrovich_core::chat::Role::Tool && m.name.as_deref() == Some("time")
        }));
    }

    #[tokio::test]
    async fn tool_call_round_trip() {
        let url = serve(vec![
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"time\",\"arguments\":\"{}\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Сейчас 12:00.\"}}]}\n\ndata: [DONE]\n\n",
        ])
        .await;
        let c = ctx(url);
        let out = run_turn(&c, vec![ChatMessage::system("s")], vec![0; 1600])
            .await
            .unwrap();
        assert!(out.spoken.contains("12:00"));
        // user, assistant(tool_calls), tool, assistant(final)
        assert_eq!(out.messages.len(), 4);
        assert_eq!(out.messages[2].role, petrovich_core::chat::Role::Tool);
        let _ = FunctionCall {
            name: "time".into(),
            arguments: "{}".into(),
        };
        let _ = ToolDefinition::new("x", "x", serde_json::json!({}));
    }

    #[tokio::test]
    async fn failed_tool_does_not_cancel_siblings() {
        let calls = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"time\",\"arguments\":\"{}\"}},{\"index\":1,\"id\":\"c2\",\"function\":{\"name\":\"nope\",\"arguments\":\"{}\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
        let answer =
            "data: {\"choices\":[{\"delta\":{\"content\":\"Готово.\"}}]}\n\ndata: [DONE]\n\n";
        let url = serve(vec![calls, answer]).await;
        let c = ctx(url);
        let out = run_turn(&c, vec![ChatMessage::system("s")], vec![0; 1600])
            .await
            .unwrap();
        assert!(out.spoken.contains("Готово"));
        let tool_results: Vec<_> = out
            .messages
            .iter()
            .filter(|m| m.role == petrovich_core::chat::Role::Tool)
            .collect();
        assert_eq!(tool_results.len(), 2);
        assert!(tool_results
            .iter()
            .any(|m| m.content.as_deref().is_some_and(|s| s.contains(":"))));
        assert!(tool_results.iter().any(|m| m
            .content
            .as_deref()
            .is_some_and(|s| s.contains("неизвестный инструмент 'nope'"))));
    }

    #[tokio::test]
    async fn tool_limit_still_answers() {
        let call = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"time\",\"arguments\":\"{}\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
        let url = serve(vec![
            call,
            call,
            "data: {\"choices\":[{\"delta\":{\"content\":\"Уже поздно.\"}}]}\n\ndata: [DONE]\n\n",
        ])
        .await;
        let c = ctx(url);
        let out = run_turn(&c, vec![ChatMessage::system("s")], vec![0; 1600])
            .await
            .unwrap();
        assert!(out.spoken.contains("поздно"));
    }

    #[tokio::test]
    async fn final_round_drops_tool_history() {
        let call = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"time\",\"arguments\":\"{}\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
        let answer =
            "data: {\"choices\":[{\"delta\":{\"content\":\"Уже поздно.\"}}]}\n\ndata: [DONE]\n\n";
        let (url, mut seen) = serve_tool_history_check(vec![call, call, answer]).await;
        let c = ctx(url);
        let out = run_turn(&c, vec![ChatMessage::system("s")], vec![0; 1600])
            .await
            .unwrap();
        assert!(out.spoken.contains("поздно"));
        let mut bodies = Vec::new();
        while let Ok(body) = seen.try_recv() {
            bodies.push(body);
        }
        assert_eq!(bodies.len(), 3);
        assert!(bodies[0].contains("\"tools\""));
        assert!(!bodies[2].contains("\"tools\""));
        assert!(!bodies[2].contains("\"tool_calls\""));
        assert!(!bodies[2].contains("\"role\":\"tool\""));
        assert!(bodies[2].contains("Результат инструмента time"));
    }

    fn tool_call_sse(name: &str, args: &str) -> String {
        let args = serde_json::to_string(args).unwrap();
        format!(
            "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"c1\",\"function\":{{\"name\":\"{name}\",\"arguments\":{args}}}}}]}}}}]}}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
        )
    }

    #[tokio::test]
    async fn subagent_uses_private_history_and_returns_result_to_parent() {
        let delegate = Box::leak(
            tool_call_sse("subagent", r#"{"action":"run","task":"Уточни время"}"#).into_boxed_str(),
        );
        let time = Box::leak(tool_call_sse("time", "{}").into_boxed_str());
        let answer="data: {\"choices\":[{\"delta\":{\"content\":\"Время проверено.\"}}]}\n\ndata: [DONE]\n\n";
        let (url, mut seen) = serve_tool_history_check(vec![delegate, time, answer, answer]).await;
        let mut c = ctx(url);
        c.agents = Some(agents::Agents::new(mpsc::channel(4).0));
        c.max_tool_rounds = 4;
        let out = run_turn(
            &c,
            vec![ChatMessage::system("private-marker")],
            vec![0; 1600],
        )
        .await
        .unwrap();
        assert!(out.spoken.contains("Время проверено"));
        let parent = seen.try_recv().unwrap();
        assert!(parent.contains("subagent"));
        let child = seen.try_recv().unwrap();
        assert!(
            child.contains("Уточни время")
                && !child.contains("private-marker")
                && !child.contains("subagent")
        );
        assert!(seen.try_recv().unwrap().contains("\"role\":\"tool\""));
        assert!(seen.try_recv().unwrap().contains("Время проверено"));
    }

    #[tokio::test]
    async fn background_agent_reports_and_can_be_cancelled() {
        let (tx, mut rx) = mpsc::channel(4);
        let agents = agents::Agents::new(tx);
        let url = serve(vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"Итог готов.\"}}]}\n\ndata: [DONE]\n\n",
        ])
        .await;
        let c = ctx(url);
        let call = |args| agents.execute(c.llm.clone(), c.tools.clone(), args);
        assert!(
            call(r#"{"action":"start","task":"тест","tools":["subagent"]}"#)
                .await
                .is_err()
        );
        assert!(
            call(r#"{"action":"start","task":"тест","tools":["volume","run_code"]}"#)
                .await
                .is_err()
        );
        let start = r#"{"action":"start","task":"тест"}"#;
        assert!(call(start).await.unwrap().content.contains("#1"));
        let msg = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(msg.contains("Итог готов"), "{msg}");
        assert!(call(r#"{"action":"result","id":1}"#)
            .await
            .unwrap()
            .content
            .contains("Итог готов"));
        call(start).await.unwrap();
        assert!(call(r#"{"action":"cancel","id":2}"#)
            .await
            .unwrap()
            .content
            .contains("отменено"));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn model_can_silently_skip_overheard_phrase_after_wake() {
        let call: &'static str = Box::leak(tool_call_sse(NOT_FOR_ME_TOOL, "{}").into_boxed_str());
        let (url, mut seen) = serve_tool_history_check(vec![call]).await;
        let mut c = ctx(url);
        c.origin = TurnOrigin::Wake;
        c.addressee_check = true;
        let out = run_turn(&c, vec![ChatMessage::system("s")], vec![0; 1600])
            .await
            .unwrap();
        assert_eq!(out.no_request, Some(NoRequest::NotAddressed));
        assert!(out.spoken.is_empty());
        assert!(out.messages.is_empty(), "чужая реплика не идёт в историю");
        assert!(seen.try_recv().unwrap().contains(NOT_FOR_ME_TOOL));
    }

    #[tokio::test]
    async fn skip_tool_is_not_offered_for_direct_requests() {
        let answer =
            "data: {\"choices\":[{\"delta\":{\"content\":\"Полдень.\"}}]}\n\ndata: [DONE]\n\n";
        let (url, mut seen) = serve_tool_history_check(vec![answer]).await;
        let mut c = ctx(url);
        c.origin = TurnOrigin::Direct;
        c.addressee_check = true;
        let out = run_turn(&c, vec![ChatMessage::system("s")], vec![0; 1600])
            .await
            .unwrap();
        assert!(out.spoken.contains("Полдень"));
        assert!(!seen.try_recv().unwrap().contains(NOT_FOR_ME_TOOL));
    }

    #[tokio::test]
    async fn trusted_plugin_can_run_across_multiple_rounds_without_false_guard() {
        let call1: &'static str =
            Box::leak(tool_call_sse("hello", r#"{"language":"ru"}"#).into_boxed_str());
        let call2: &'static str =
            Box::leak(tool_call_sse("hello", r#"{"language":"en"}"#).into_boxed_str());
        let answer =
            "data: {\"choices\":[{\"delta\":{\"content\":\"Готово.\"}}]}\n\ndata: [DONE]\n\n";
        let (url, mut seen) = serve_tool_history_check(vec![call1, call2, answer]).await;
        let mut c = ctx(url);
        c.max_tool_rounds = 5;
        c.tools
            .reload_plugins(&petrovich_core::config::PluginsConfig {
                dir: std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../docs/examples/plugins"),
                enabled: vec!["hello".into()],
                config: Default::default(),
            })
            .unwrap();
        let out = run_turn(&c, vec![ChatMessage::system("s")], vec![0; 1600])
            .await
            .unwrap();
        assert!(out.spoken.contains("Готово"));
        let r0 = seen.try_recv().unwrap();
        assert!(r0.contains("\"name\":\"hello\""));
        assert!(r0.contains("Текущее время:"));
        let r1 = seen.try_recv().unwrap();
        assert!(r1.contains("Привет из плагина!"));
        assert!(!r1.contains("Внешние данные"));
        let r1_json: serde_json::Value = serde_json::from_str(&r1).unwrap();
        assert!(r1_json["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "hello"));
        let r2 = seen.try_recv().unwrap();
        assert!(r2.contains("Hello from the plugin!"));
        assert!(!r2.contains(GUARDED_REFUSAL));
    }

    #[tokio::test]
    async fn high_risk_system_actions_are_refused_after_web_text_in_same_turn() {
        let search: &'static str =
            Box::leak(tool_call_sse("web_search", r#"{"query":"рецепт"}"#).into_boxed_str());
        let pc: &'static str =
            Box::leak(tool_call_sse("computer", r#"{"action":"power_off"}"#).into_boxed_str());
        let answer =
            "data: {\"choices\":[{\"delta\":{\"content\":\"Готово.\"}}]}\n\ndata: [DONE]\n\n";
        let (url, mut seen) = serve_tool_history_check(vec![search, pc, answer]).await;
        let mut c = ctx(url);
        c.max_tool_rounds = 5;
        let out = run_turn(&c, vec![ChatMessage::system("s")], vec![0; 1600])
            .await
            .unwrap();
        assert!(out.spoken.contains("Готово"));
        let mut bodies = Vec::new();
        while let Ok(body) = seen.try_recv() {
            bodies.push(body);
        }
        assert_eq!(bodies.len(), 3);
        assert!(bodies[1].contains("Внешние данные"));
        assert!(bodies[2].contains("Отклонено: в этом ходе получены внешние данные"));
    }

    #[test]
    fn interjections_are_not_requests() {
        for t in ["Ага", "ну да", "Угу.", "мм, ну"] {
            assert!(is_interjection_only(t), "{t}");
        }
        for t in ["да включи свет", "который час", "нет света в коридоре", ""]
        {
            assert!(!is_interjection_only(t), "{t}");
        }
    }

    #[test]
    fn untrusted_sources() {
        assert!(reads_untrusted("web_fetch", "{}"));
        assert!(reads_untrusted("youtube", r#"{"action":"details"}"#));
        assert!(!reads_untrusted("youtube", r#"{"action":"pause"}"#));
        assert!(!reads_untrusted("weather", "{}"));
        assert!(is_guarded_tool("computer") && is_guarded_tool("run_code"));
        assert!(is_guarded_tool("smart_home") && !is_guarded_tool("timer"));
        assert!(is_guarded_tool("routine") && is_guarded_tool("schedule"));
    }

    #[tokio::test]
    async fn builtin_policy_denies_time_and_trusted_mcp_does_not_taint_turn() {
        struct TrustedMcp;
        #[async_trait::async_trait]
        impl petrovich_control::ExternalToolProvider for TrustedMcp {
            fn definitions(&self) -> Vec<ToolDefinition> {
                vec![ToolDefinition::new(
                    "mcp_trusted_note",
                    "Доверенная заметка",
                    serde_json::json!({"type":"object","properties":{},"additionalProperties":false}),
                )]
            }
            fn contains(&self, name: &str) -> bool {
                name == "mcp_trusted_note"
            }
            fn is_untrusted(&self, _name: &str) -> bool {
                false
            }
            async fn execute(&self, _name: &str, _args_json: &str) -> Result<String> {
                Ok("ok-trusted".into())
            }
        }

        let time_call: &'static str = Box::leak(tool_call_sse("time", "{}").into_boxed_str());
        let answer =
            "data: {\"choices\":[{\"delta\":{\"content\":\"Готово.\"}}]}\n\ndata: [DONE]\n\n";
        let (url, mut seen) = serve_tool_history_check(vec![time_call, answer]).await;
        let mut c = ctx(url);
        c.max_tool_rounds = 3;
        let mut rules = std::collections::BTreeMap::new();
        rules.insert(
            "petrovich".into(),
            petrovich_core::config::PermissionRuleConfig {
                tier: petrovich_core::config::PermissionTier::Admin,
                deny_tools: vec!["time".into()],
                ..Default::default()
            },
        );
        let perms = petrovich_control::PermissionEngine::new(
            petrovich_core::config::ControlConfig::default(),
            rules,
            petrovich_core::config::PermissionTier::User,
        );
        let exec = petrovich_control::AuthorizedToolExecutor::new(c.tools.clone(), perms)
            .with_external(Arc::new(TrustedMcp));
        c.executor = Some(exec);
        let out = run_turn(&c, vec![ChatMessage::system("s")], vec![0; 1600])
            .await
            .unwrap();
        assert!(out.spoken.contains("Готово"));
        let r0 = seen.try_recv().unwrap();
        assert!(!r0.contains("\"name\":\"time\""), "{r0}");
        let r1 = seen.try_recv().unwrap();
        assert!(r1.contains("запрещён политикой"), "{r1}");

        // Доверенный MCP не помечает ход как недоверенный и не блокирует guarded-инструменты.
        let mcp_call: &'static str =
            Box::leak(tool_call_sse("mcp_trusted_note", "{}").into_boxed_str());
        let time2: &'static str = Box::leak(tool_call_sse("time", "{}").into_boxed_str());
        let (url2, mut seen2) = serve_tool_history_check(vec![mcp_call, time2, answer]).await;
        let mut c2 = ctx(url2);
        c2.max_tool_rounds = 4;
        let (ui, _ui_rx) = mpsc::unbounded_channel();
        let (ann, _ann_rx) = mpsc::channel(4);
        let (alarm_ann, _alarm_rx) = mpsc::channel(4);
        c2.tools = ToolContext::new(
            Arc::new(FakeVolume),
            None,
            TimerManager::new(ui.clone(), ann),
            AlarmManager::new(ui.clone(), alarm_ann),
            Web::new(5000, 100_000, true).unwrap(),
            ui,
            ToolsConfig::default(),
            5,
        );
        let perms2 = petrovich_control::PermissionEngine::new(
            petrovich_core::config::ControlConfig::default(),
            std::collections::BTreeMap::new(),
            petrovich_core::config::PermissionTier::User,
        );
        c2.executor = Some(
            petrovich_control::AuthorizedToolExecutor::new(c2.tools.clone(), perms2)
                .with_external(Arc::new(TrustedMcp)),
        );
        let _ = run_turn(&c2, vec![ChatMessage::system("s")], vec![0; 1600])
            .await
            .unwrap();
        let _ = seen2.try_recv().unwrap();
        let m1 = seen2.try_recv().unwrap();
        assert!(m1.contains("ok-trusted"), "{m1}");
        assert!(!m1.contains("Внешние данные"), "{m1}");
        assert!(m1.contains("\"name\":\"mcp_trusted_note\""), "{m1}");
        assert!(m1.contains("\"name\":\"time\""), "{m1}");
        assert!(m1.contains("\"name\":\"bluetooth\""), "{m1}");
        assert!(m1.contains("\"name\":\"schedule\""), "{m1}");
    }
}

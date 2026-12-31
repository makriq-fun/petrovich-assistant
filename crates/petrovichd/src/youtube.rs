//! YouTube только звуком: без yt-dlp и mpv.
//!
//! Плеер просит у InnerTube HLS-манифест через клиент IOS, забирает
//! аудиодорожку AAC и декодирует её Symphonia. Если HLS у видео нет
//! (подкасты, часть роликов), берётся DASH-аудио MP4 и читается range-
//! запросами, поэтому целый файл в память не грузится. Сеть может идти через
//! byedpi (`tools.youtube_proxy`), а звук — в отдельный клиент `default`
//! (dmix), чтобы не занимать очередь TTS.

use std::collections::VecDeque;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use petrovich_audio::alsa::Pcm;
use petrovich_audio::resample::LinearResampler;
use petrovich_audio::volume::MediaGain;
use petrovich_core::config::ToolsConfig;
use petrovich_core::ports::{YouTubeControl, YouTubeDetails, YouTubeHit, YouTubeSearchResult};
use serde_json::{json, Value};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use tokio::sync::mpsc;

/// Всё, что нужно для управления одним воспроизведением YouTube.
type AudioSession = (
    mpsc::Sender<(u32, Vec<i16>)>,
    Arc<AtomicBool>,
    Arc<AtomicBool>,
    Arc<AtomicBool>,
    Arc<AtomicU64>,
);

/// Открытый DASH-контейнер, декодер и индекс аудиодорожки.
type DashReader = (
    Box<dyn symphonia::core::formats::FormatReader>,
    Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
    u32,
);

const IOS_CLIENT_NAME: &str = "5";
const IOS_CLIENT_VERSION: &str = "20.49.6";
const IOS_UA: &str =
    "com.google.ios.youtube/20.49.6 (iPhone16,2; U; CPU iOS 18_1_0 like Mac OS X;)";
/// Клиент visionOS (id 101): единственный из проверенных, который отдаёт
/// HLS и длинным роликам. Без него DASH-файл открыт только на первые
/// ~60 секунд — это и обрывало ролики.
const VISIONOS_CLIENT_NAME: &str = "101";
const VISIONOS_CLIENT_VERSION: &str = "1.02";
const VISIONOS_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const WEB_CLIENT_NAME: &str = "1";
const WEB_CLIENT_VERSION: &str = "2.20260114.08.00";
const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
const API: &str = "https://youtubei.googleapis.com/youtubei/v1";
/// Фронт для media-хостов googlevideo.com: их SNI режут чаще, чем
/// youtubei.googleapis.com. Заголовок Host сохраняет исходный хост.
const FRONT_HOST: &str = "youtubei.googleapis.com";
const MAX_JSON: usize = 8 * 1024 * 1024;
const MAX_SEGMENT: usize = 4 * 1024 * 1024;
/// 100 мс PCM: пауза срабатывает быстро, а очередь остаётся короткой.
const CHUNK_MS: u32 = 100;
const OUT_RATE: u32 = 48_000;
const OUT_PERIOD_MS: u32 = 20;
const MEDIA_TIMEOUT: Duration = Duration::from_secs(6);
/// Длинные ролики приходят без HLS, а их DASH-URL отдаёт только первый
/// мегабайт файла: дальше gvs отвечает 403/416. Дальше этой границы
/// проверять бессмысленно, до неё — ищем точное окно.
const DASH_PROBE_AT: u64 = 2 * 1024 * 1024;

fn build_client(cfg: &ToolsConfig, tls12_only: bool) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(IOS_UA)
        .http1_only()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30));
    if tls12_only {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls = rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS12])
            .with_root_certificates(roots)
            .with_no_client_auth();
        builder = builder.use_preconfigured_tls(tls);
    }
    let proxy = cfg.youtube.proxy.trim();
    if !proxy.is_empty() {
        builder = builder.proxy(reqwest::Proxy::all(proxy).with_context(|| {
            format!(
                "youtube.proxy {}",
                petrovich_core::config::redact_proxy(proxy)
            )
        })?);
    }
    builder.build().context("HTTP-клиент YouTube")
}

fn core_err(e: anyhow::Error) -> petrovich_core::Error {
    petrovich_core::Error::Hardware(format!("{e:#}"))
}

struct Session {
    title: String,
    video_id: String,
    query: String,
    /// Задача потока; при замене трека её abort() освобождает сеть.
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    user_paused: bool,
    /// Сколько ролика реально отдаёт сервер: 0 — целиком.
    limit_ms: u64,
    /// Поток прервался ошибкой, а не дошёл до конца.
    failed: Arc<AtomicBool>,
    /// Позиция и длительность в миллисекундах: обновляются потоком вывода.
    position_ms: Arc<AtomicU64>,
    duration_ms: Arc<AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

/// Сохранённая позиция, чтобы продолжить после перезапуска.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct SavedPosition {
    #[serde(default)]
    video_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    position_ms: u64,
    #[serde(default)]
    duration_ms: u64,
}

pub struct YouTubePlayer {
    client: reqwest::Client,
    /// Запасной клиент только с TLS 1.2: ТСПУ иногда режет TLS 1.3
    /// с постквантовым Kyber в ClientHello.
    tls12: reqwest::Client,
    playback_pcm: String,
    /// Прокси для DASH range-запросов; blocking-клиент создаётся
    /// в потоке декодера, а не в async-рантайме.
    proxy: String,
    /// Демон приглушает звук на время хода/объявления; новые сессии
    /// стартуют уже приглушёнными.
    ducked: Arc<AtomicBool>,
    session: Mutex<Option<Session>>,
    queue: Mutex<VecDeque<String>>,
    /// Выполняющаяся задача таймера сна: повторный вызов отменяет её.
    sleep_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    state_path: Option<PathBuf>,
    /// `visitorData` со страницы YouTube и время получения: без него
    /// клиент visionOS отвечает LOGIN_REQUIRED.
    visitor: Mutex<Option<(String, Instant)>>,
    me: OnceLock<Weak<YouTubePlayer>>,
}

impl YouTubePlayer {
    pub fn new(cfg: &ToolsConfig, playback_pcm: String) -> Result<Arc<Self>> {
        let player = Arc::new(Self {
            client: build_client(cfg, false)?,
            tls12: build_client(cfg, true)?,
            playback_pcm,
            proxy: cfg.youtube.proxy.trim().to_owned(),
            ducked: Arc::new(AtomicBool::new(false)),
            session: Mutex::new(None),
            queue: Mutex::new(VecDeque::new()),
            sleep_task: Mutex::new(None),
            state_path: None,
            visitor: Mutex::new(None),
            me: OnceLock::new(),
        });
        let _ = player.me.set(Arc::downgrade(&player));
        Ok(player)
    }

    /// Включает сохранение позиции между перезапусками.
    pub fn with_state_path(mut self: Arc<Self>, path: PathBuf) -> Arc<Self> {
        if let Some(this) = Arc::get_mut(&mut self) {
            this.state_path = Some(path);
        }
        self
    }

    /// Приглушить на время ответа или объявления. Не отменяет паузу,
    /// поставленную пользователем: звук продолжает идти тише.
    pub fn duck(&self) {
        self.ducked.store(true, Ordering::Release);
    }

    pub fn unduck(&self) {
        self.ducked.store(false, Ordering::Release);
    }

    fn drop_session(&self) {
        if let Ok(mut guard) = self.session.lock() {
            if let Some(old) = guard.take() {
                old.stop.store(true, Ordering::Release);
                old.task.abort();
            }
        }
    }

    /// `visitorData` с главной страницы YouTube. Держим в памяти шесть
    /// часов: страница весит около мегабайта.
    async fn visitor_data(&self, client: &reqwest::Client) -> Option<String> {
        const TTL: Duration = Duration::from_secs(6 * 60 * 60);
        if let Ok(guard) = self.visitor.lock() {
            if let Some((value, at)) = guard.as_ref() {
                if at.elapsed() < TTL {
                    return Some(value.clone());
                }
            }
        }
        let body = client
            .get("https://www.youtube.com/")
            .header(reqwest::header::USER_AGENT, VISIONOS_UA)
            .header(reqwest::header::ACCEPT_LANGUAGE, "ru,en;q=0.8")
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .text()
            .await
            .ok()?;
        let value = find_visitor_data(&body)?;
        if let Ok(mut guard) = self.visitor.lock() {
            *guard = Some((value.clone(), Instant::now()));
        }
        tracing::debug!("youtube: visitorData получен");
        Some(value)
    }

    async fn start_with(
        &self,
        client: &reqwest::Client,
        video_id: &str,
        title: &str,
        author: &str,
        profile: ClientProfile,
        visitor: Option<&str>,
    ) -> Result<(String, String, u64, Media)> {
        let info = video_info(client, video_id, profile, visitor).await?;
        let mut title = if title.is_empty() {
            info.title
        } else {
            title.to_owned()
        };
        let author = if author.is_empty() {
            info.author
        } else {
            author.to_owned()
        };
        if title.is_empty() {
            title = video_id.to_owned();
        }
        let media = match info.stream {
            Stream::Hls(master) => Media::Hls(audio_segments(client, &master).await?),
            Stream::Dash(dash) => Media::Dash(dash),
        };
        Ok((title, author, info.duration_ms, media))
    }

    /// Разрешает ролик: ищет один раз, затем перебирает клиентов (сначала
    /// visionOS с `visitorData`, потом IOS, затем через TLS 1.2).
    /// Предпочитает HLS; DASH сохраняется как резерв, если HLS ни один клиент не дал.
    async fn start(&self, query: &str) -> Result<Resolved> {
        let primary = self.client.clone();
        let fallback = self.tls12.clone();
        let (video_id, search_title, search_author) = match extract_video_id(query) {
            Some(id) => (id, String::new(), String::new()),
            None => match search(&primary, query).await {
                Ok(found) => found,
                Err(e) => {
                    tracing::debug!(
                        "youtube: поиск через primary не удался ({e:#}), пробую TLS 1.2"
                    );
                    search(&fallback, query).await?
                }
            },
        };
        let visitor = self.visitor_data(&primary).await;
        let attempts = [
            (primary.clone(), ClientProfile::VisionOs, visitor.clone()),
            (primary, ClientProfile::Ios, None),
            (fallback.clone(), ClientProfile::VisionOs, visitor),
            (fallback, ClientProfile::Ios, None),
        ];
        let mut last: Option<anyhow::Error> = None;
        let mut dash_fallback: Option<Resolved> = None;
        for (client, profile, visitor) in attempts {
            match self
                .start_with(
                    &client,
                    &video_id,
                    &search_title,
                    &search_author,
                    profile,
                    visitor.as_deref(),
                )
                .await
            {
                Ok((title, author, duration_ms, media)) => {
                    let resolved = Resolved {
                        video_id: video_id.clone(),
                        title,
                        author,
                        duration_ms,
                        media,
                        client,
                        profile,
                        visitor,
                    };
                    if matches!(resolved.media, Media::Hls(_)) {
                        return Ok(resolved);
                    }
                    tracing::debug!(
                        "youtube: {profile:?} вернул DASH, ищу HLS среди оставшихся клиентов"
                    );
                    if dash_fallback.is_none() {
                        dash_fallback = Some(resolved);
                    }
                }
                Err(e) => {
                    tracing::debug!("youtube: {profile:?} не сработал: {e:#}");
                    last = Some(e);
                }
            }
        }
        if let Some(resolved) = dash_fallback {
            return Ok(resolved);
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("YouTube: не удалось разрешить ролик")))
    }
}

impl YouTubePlayer {
    pub async fn play_impl(&self, query: &str) -> Result<String> {
        self.play_impl_at(query, 0).await
    }

    /// Запускает ролик с указанной позиции. Перемотка перезапускает поток:
    /// это надёжнее, чем пытаться подвинуть уже декодируемый HLS, и не
    /// держит в памяти второй декодер.
    async fn play_impl_at(&self, query: &str, start_ms: u64) -> Result<String> {
        self.save_position();
        let Resolved {
            video_id,
            title,
            author,
            duration_ms: reported_duration,
            media,
            client,
            profile,
            visitor,
        } = self.start(query).await?;
        match media {
            Media::Hls(segments) => {
                let start = segments_after(&segments, start_ms);
                let first = segments
                    .get(start)
                    .or_else(|| segments.first())
                    .ok_or_else(|| anyhow::anyhow!("YouTube: пустой HLS-плейлист"))?;
                // Проверяем первый сегмент до обещания «включаю»: иначе при
                // заблокированном googlevideo ассистент говорит это в тишину.
                let first_bytes = fetch_segment(&client, &first.url).await?;
                let rate =
                    tokio::task::spawn_blocking(move || decode_adts(&first_bytes).map(|(r, _)| r))
                        .await
                        .context("youtube: декодер")??;
                tracing::debug!("youtube: первый сегмент декодирован @ {rate} Гц");
                let duration = reported_duration.max(segments.iter().map(|s| s.duration_ms).sum());
                let query = query.to_owned();
                let start_offset = segments
                    .iter()
                    .take(start)
                    .map(|s| s.duration_ms)
                    .sum::<u64>()
                    .max(start_ms.min(duration));
                let stream_id = video_id.clone();
                self.start_track(
                    title,
                    author,
                    video_id,
                    query,
                    start_offset,
                    duration,
                    move |tx, stop, position, failed| {
                        tokio::spawn(async move {
                            stream_hls(
                                client, stream_id, profile, visitor, segments, start, tx, stop,
                                position, failed,
                            )
                            .await;
                        })
                    },
                )
            }
            Media::Dash(dash) => {
                // У роликов без HLS сервер отдаёт только начало файла:
                // узнаём границу заранее, чтобы не обрываться молча. Дольше
                // шести секунд не выясняем: старт важнее точности.
                let window =
                    tokio::time::timeout(Duration::from_secs(6), dash_window(&client, &dash))
                        .await
                        .unwrap_or(0);
                let limit_ms = dash_limit_ms(&dash, reported_duration, window);
                if limit_ms > 0 {
                    tracing::warn!(
                        "youtube: сервер отдаёт только {} из {}",
                        human_limit(limit_ms),
                        human_limit(reported_duration)
                    );
                }
                self.start_dash_track(
                    title,
                    author,
                    video_id,
                    query.to_owned(),
                    reported_duration,
                    limit_ms,
                    window,
                    dash,
                    start_ms,
                )
                .await
            }
        }
    }

    /// Запускает поток вывода и фоновую загрузку/декодирование, затем
    /// публикует сессию. Ошибка до этого места не трогает текущий трек.
    #[allow(clippy::too_many_arguments)]
    fn start_track<F>(
        &self,
        title: String,
        author: String,
        video_id: String,
        query: String,
        start_ms: u64,
        duration_ms: u64,
        spawn: F,
    ) -> Result<String>
    where
        F: FnOnce(
            mpsc::Sender<(u32, Vec<i16>)>,
            Arc<AtomicBool>,
            Arc<AtomicU64>,
            Arc<AtomicBool>,
        ) -> tokio::task::JoinHandle<()>,
    {
        let (tx, paused, stop, ended, position) = self.prepare_audio(start_ms)?;
        self.drop_session();
        let failed = Arc::new(AtomicBool::new(false));
        let task = spawn(
            tx,
            Arc::clone(&stop),
            Arc::clone(&position),
            Arc::clone(&failed),
        );
        paused.store(false, Ordering::Release);
        Ok(self.install_session(
            title,
            author,
            video_id,
            query,
            start_ms,
            duration_ms,
            0,
            paused,
            stop,
            ended,
            failed,
            position,
            task,
        ))
    }

    /// DASH не проверяем отдельным запросом: поток сам сигналит, когда
    /// декодировал первый пакет. Так одна range-сессия, а не две.
    #[allow(clippy::too_many_arguments)]
    async fn start_dash_track(
        &self,
        title: String,
        author: String,
        video_id: String,
        query: String,
        duration_ms: u64,
        limit_ms: u64,
        window: u64,
        dash: DashAudio,
        start_ms: u64,
    ) -> Result<String> {
        let (tx, paused, stop, ended, position) = self.prepare_audio(start_ms)?;
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let proxy = self.proxy.clone();
        let task_stop = Arc::clone(&stop);
        let position_task = Arc::clone(&position);
        let failed = Arc::new(AtomicBool::new(false));
        let task_failed = Arc::clone(&failed);
        let task = tokio::spawn(async move {
            let joined = tokio::task::spawn_blocking(move || {
                decode_dash(
                    &proxy,
                    &dash.url,
                    dash.len,
                    start_ms,
                    window,
                    tx,
                    &task_stop,
                    &position_task,
                    &task_failed,
                    Some(ready_tx),
                )
            })
            .await;
            match joined {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!("youtube: DASH: {e:#}"),
                Err(e) => tracing::warn!("youtube: DASH-поток: {e}"),
            }
        });
        let mut pending = PendingAudio {
            stop: stop.clone(),
            task: Some(task),
        };
        tokio::time::timeout(Duration::from_secs(12), ready_rx)
            .await
            .context("youtube: DASH не начал играть за 12 с")?
            .context("youtube: DASH-поток завершился до запуска")?
            .context("youtube: DASH")?;
        self.drop_session();
        let task = pending.task.take().expect("задача DASH");
        paused.store(false, Ordering::Release);
        Ok(self.install_session(
            title,
            author,
            video_id,
            query,
            start_ms,
            duration_ms,
            limit_ms,
            paused,
            stop,
            ended,
            failed,
            position,
            task,
        ))
    }

    fn prepare_audio(&self, start_ms: u64) -> Result<AudioSession> {
        // Открываем ALSA до подтверждения запуска. Новый поток ждёт,
        // пока пройдёт проверка декодера и остановится текущая сессия.
        let pcm = Pcm::open(None, &self.playback_pcm, OUT_RATE, 2, OUT_PERIOD_MS, false)
            .context("youtube: открытие ALSA")?;
        let paused = Arc::new(AtomicBool::new(true));
        let ducked = Arc::clone(&self.ducked);
        let stop = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(AtomicBool::new(false));
        let position = Arc::new(AtomicU64::new(start_ms));
        let (tx, rx) = mpsc::channel::<(u32, Vec<i16>)>(8);
        let audio_paused = Arc::clone(&paused);
        let audio_ducked = Arc::clone(&ducked);
        let audio_stop = Arc::clone(&stop);
        let audio_position = Arc::clone(&position);
        let audio_ended = Arc::clone(&ended);
        thread::Builder::new()
            .name("petrovich-youtube".into())
            .spawn(move || {
                audio_thread(
                    rx,
                    audio_paused,
                    audio_ducked,
                    audio_stop,
                    audio_position,
                    pcm,
                );
                audio_ended.store(true, Ordering::Release);
            })
            .context("поток вывода YouTube")?;
        Ok((tx, paused, stop, ended, position))
    }

    #[allow(clippy::too_many_arguments)]
    fn install_session(
        &self,
        title: String,
        author: String,
        video_id: String,
        query: String,
        start_ms: u64,
        duration_ms: u64,
        limit_ms: u64,
        paused: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        ended: Arc<AtomicBool>,
        failed: Arc<AtomicBool>,
        position_ms: Arc<AtomicU64>,
        task: tokio::task::JoinHandle<()>,
    ) -> String {
        if let Ok(mut guard) = self.session.lock() {
            *guard = Some(Session {
                title: title.clone(),
                video_id: video_id.clone(),
                query,
                paused,
                stop,
                ended: ended.clone(),
                user_paused: false,
                limit_ms,
                failed: failed.clone(),
                position_ms,
                duration_ms: Arc::new(AtomicU64::new(duration_ms)),
                task,
            });
        }
        self.watch_end(ended);
        let mut out = format!("Включаю: {title}");
        if !author.is_empty() {
            out.push_str(&format!(" — {author}"));
        }
        if start_ms > 0 {
            out.push_str(&format!(
                " с {}:{:02}",
                start_ms / 60_000,
                start_ms / 1000 % 60
            ));
        }
        if limit_ms > 0 {
            out.push_str(&format!(
                ". Сервер отдаёт только первые {} — дальше ролик оборвётся",
                human_limit(limit_ms)
            ));
        }
        out
    }

    /// Следит за концом трека и запускает очередь. Слабый указатель не
    /// создаёт цикл: плеер может быть выгружен вместе с демоном.
    fn watch_end(&self, audio_ended: Arc<AtomicBool>) {
        let Some(me) = self.me.get().cloned() else {
            return;
        };
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let Some(player) = me.upgrade() else { return };
                let (ended, stopped, failed) = {
                    let Ok(guard) = player.session.lock() else {
                        return;
                    };
                    let Some(s) = guard.as_ref() else { return };
                    if !Arc::ptr_eq(&s.ended, &audio_ended) {
                        return;
                    }
                    (
                        s.ended.load(Ordering::Acquire),
                        s.stop.load(Ordering::Acquire),
                        s.failed.load(Ordering::Acquire),
                    )
                };
                if stopped {
                    return;
                }
                if !ended {
                    continue;
                }
                if failed {
                    player.on_track_failed();
                } else {
                    player.on_track_end().await;
                }
                return;
            }
        });
    }

    async fn on_track_end(&self) {
        let at_limit = self.ended_at_limit();
        if !at_limit {
            self.save_position();
        }
        let next = self.queue.lock().ok().and_then(|mut q| q.pop_front());
        if let Some(next) = next {
            tracing::info!("youtube: очередь: {next}");
            if let Err(e) = self.play_impl(&next).await {
                tracing::warn!("youtube: очередь: {e:#}");
            }
        } else if at_limit {
            self.drop_session();
        } else {
            self.stop_playback();
        }
    }

    /// Трек кончился там, где кончается серверное окно: сохранять такую
    /// позицию нельзя, иначе «продолжи» сразу упрётся в тот же обрыв.
    fn ended_at_limit(&self) -> bool {
        let Ok(guard) = self.session.lock() else {
            return false;
        };
        guard.as_ref().is_some_and(|s| {
            s.limit_ms > 0
                && s.position_ms.load(Ordering::Relaxed).saturating_add(2_000) >= s.limit_ms
        })
    }

    /// Поток оборвался ошибкой. Позицию не сохраняем: иначе следующий
    /// запуск начнётся ровно с битого места и оборвётся сразу же.
    fn on_track_failed(&self) {
        tracing::warn!("youtube: воспроизведение прервано, позиция не сохранена");
        self.drop_session();
    }

    /// Играет ли видео прямо сейчас (не пауза и не конец). Нужно глобальной
    /// «паузе», чтобы не останавливать ассистента поверх YouTube.
    pub fn is_playing(&self) -> bool {
        let Ok(guard) = self.session.lock() else {
            return false;
        };
        guard
            .as_ref()
            .is_some_and(|s| !s.ended.load(Ordering::Acquire) && !s.paused.load(Ordering::Acquire))
    }

    pub fn is_paused(&self) -> bool {
        self.session.lock().ok().is_some_and(|session| {
            session
                .as_ref()
                .is_some_and(|s| s.user_paused && !s.ended.load(Ordering::Acquire))
        })
    }

    /// Сохраняет текущую позицию на диск. Ошибки не фатальны: при
    /// следующем запуске позиции просто не будет.
    fn save_position(&self) {
        let Some(path) = &self.state_path else { return };
        let saved = {
            let Ok(guard) = self.session.lock() else {
                return;
            };
            let Some(s) = guard.as_ref() else { return };
            SavedPosition {
                video_id: s.video_id.clone(),
                title: s.title.clone(),
                position_ms: s.position_ms.load(Ordering::Relaxed),
                duration_ms: s.duration_ms.load(Ordering::Relaxed),
            }
        };
        if let Err(e) = petrovich_core::jsonfile::write_atomic(path, &saved) {
            tracing::warn!("youtube: позиция: {e:#}");
        }
    }

    fn load_saved(&self) -> Option<SavedPosition> {
        let path = self.state_path.as_ref()?;
        let bytes = std::fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Перезапускает текущий ролик с новой позиции. Делается в фоне: trait
    /// управления синхронный, а разрешение потока требует сети.
    fn restart_at(&self, target_ms: u64) -> Result<()> {
        let (query, title) = {
            let guard = self
                .session
                .lock()
                .map_err(|_| anyhow::anyhow!("youtube: lock"))?;
            let Some(s) = guard.as_ref() else {
                bail!("YouTube: ничего не играет");
            };
            (s.query.clone(), s.title.clone())
        };
        let target = target_ms.min(86_400_000);
        tracing::info!("youtube: перемотка «{title}» на {target} мс");
        let Some(me) = self.me.get().cloned() else {
            bail!("youtube: плеер недоступен");
        };
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some(player) = me.upgrade() {
                if let Err(e) = player.play_impl_at(&query, target).await {
                    tracing::warn!("youtube: перемотка: {e:#}");
                }
            }
        });
        Ok(())
    }

    fn queue_impl(&self, query: &str) -> String {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back(query.to_owned());
        format!("Добавил в очередь: {query}. Всего в очереди: {}.", q.len())
    }

    fn sleep_impl(&self, minutes: u64) -> Result<()> {
        let Some(me) = self.me.get().cloned() else {
            bail!("youtube: плеер недоступен");
        };
        let minutes = minutes.clamp(1, 24 * 60);
        // Повторный таймер заменяет предыдущий, а не копится.
        if let Ok(mut task) = self.sleep_task.lock() {
            if let Some(old) = task.take() {
                old.abort();
                tracing::info!("youtube: прежний таймер сна отменён");
            }
            let handle = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(minutes * 60)).await;
                if let Some(player) = me.upgrade() {
                    tracing::info!("youtube: таймер сна на {minutes} мин");
                    player.stop_playback();
                    if let Ok(mut q) = player.queue.lock() {
                        q.clear();
                    }
                }
            });
            *task = Some(handle);
        }
        Ok(())
    }

    pub fn pause_playback(&self) -> Result<()> {
        let mut guard = self
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("youtube: lock"))?;
        if let Some(s) = guard.as_mut() {
            s.user_paused = true;
            s.paused.store(true, Ordering::Release);
        }
        drop(guard);
        self.save_position();
        Ok(())
    }

    pub fn resume_playback(&self) -> Result<()> {
        let mut guard = self
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("youtube: lock"))?;
        let session = guard
            .as_mut()
            .filter(|s| !s.ended.load(Ordering::Acquire))
            .context("YouTube: нет видео для продолжения")?;
        session.user_paused = false;
        session.paused.store(false, Ordering::Release);
        Ok(())
    }

    pub fn stop_playback(&self) {
        self.save_position();
        self.drop_session();
    }

    pub fn status_text(&self) -> Result<String> {
        let guard = self
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("youtube: lock"))?;
        let Some(s) = guard.as_ref() else {
            return Ok("Ничего не играет.".into());
        };
        if s.ended.load(Ordering::Acquire) {
            return Ok("Ничего не играет.".into());
        }
        let pos = s.position_ms.load(Ordering::Relaxed) / 1000;
        let dur = s.duration_ms.load(Ordering::Relaxed) / 1000;
        let at = if dur > 0 {
            format!(", {pos}:{:02} из {}:{:02}", pos % 60, dur / 60, dur % 60)
        } else {
            String::new()
        };
        let limit = if s.limit_ms > 0 {
            format!(", сервер отдаёт только {}", human_limit(s.limit_ms))
        } else {
            String::new()
        };
        if s.paused.load(Ordering::Acquire) {
            Ok(format!("Пауза: {}{at}{limit}", s.title))
        } else {
            Ok(format!("Играет: {}{at}{limit}", s.title))
        }
    }

    /// Текущая позиция для экрана.
    pub fn position_now(&self) -> Option<(u64, u64)> {
        let guard = self.session.lock().ok()?;
        let s = guard.as_ref()?;
        if s.ended.load(Ordering::Acquire) {
            return None;
        }
        Some((
            s.position_ms.load(Ordering::Relaxed) / 1000,
            s.duration_ms.load(Ordering::Relaxed) / 1000,
        ))
    }
}

#[async_trait::async_trait]
impl YouTubeControl for YouTubePlayer {
    async fn play(&self, query: &str) -> petrovich_core::Result<String> {
        self.play_impl(query).await.map_err(core_err)
    }

    async fn play_video(&self, video_id: &str) -> petrovich_core::Result<String> {
        self.play_impl(video_id).await.map_err(core_err)
    }

    async fn search(
        &self,
        query: &str,
        limit: usize,
        page: Option<&str>,
    ) -> petrovich_core::Result<YouTubeSearchResult> {
        let client = self.client.clone();
        search_page(&client, query, limit, page)
            .await
            .map_err(core_err)
    }

    async fn details(&self, video_id: &str) -> petrovich_core::Result<YouTubeDetails> {
        let client = self.client.clone();
        fetch_details(&client, video_id).await.map_err(core_err)
    }

    fn pause(&self) -> petrovich_core::Result<()> {
        self.pause_playback().map_err(core_err)
    }

    fn resume(&self) -> petrovich_core::Result<()> {
        self.resume_playback().map_err(core_err)
    }

    fn stop(&self) -> petrovich_core::Result<()> {
        self.stop_playback();
        Ok(())
    }

    fn status(&self) -> petrovich_core::Result<String> {
        self.status_text().map_err(core_err)
    }

    fn seek_by(&self, delta_ms: i64) -> petrovich_core::Result<()> {
        let current = self.position_now().map(|(pos, _)| pos * 1000).unwrap_or(0);
        let target = if delta_ms < 0 {
            current.saturating_sub(delta_ms.unsigned_abs())
        } else {
            current.saturating_add(delta_ms as u64)
        };
        self.restart_at(target).map(|_| ()).map_err(core_err)
    }

    fn seek_to(&self, position_ms: u64) -> petrovich_core::Result<()> {
        self.restart_at(position_ms).map(|_| ()).map_err(core_err)
    }

    async fn queue(&self, query: &str) -> petrovich_core::Result<String> {
        Ok(self.queue_impl(query))
    }

    fn sleep_timer(&self, minutes: u64) -> petrovich_core::Result<()> {
        self.sleep_impl(minutes).map_err(core_err)
    }

    fn is_playing(&self) -> bool {
        self.is_playing()
    }

    fn duck(&self) {
        self.duck();
    }

    fn unduck(&self) {
        self.unduck();
    }

    fn position(&self) -> Option<(u64, u64)> {
        self.position_now()
    }

    async fn resume_saved(&self) -> petrovich_core::Result<String> {
        let saved = self
            .load_saved()
            .ok_or_else(|| core_err(anyhow::anyhow!("нет сохранённой позиции YouTube")))?;
        if saved.video_id.is_empty() {
            return Err(core_err(anyhow::anyhow!("нет сохранённой позиции YouTube")));
        }
        self.play_impl_at(&saved.video_id, saved.position_ms)
            .await
            .map_err(core_err)
    }
}

#[derive(Clone)]
struct DashAudio {
    url: String,
    /// Полный размер MP4: нужен Symphonia, чтобы читать диапазоны.
    len: u64,
}

enum Stream {
    Hls(String),
    Dash(DashAudio),
}

#[derive(Clone, Debug)]
struct Segment {
    url: String,
    duration_ms: u64,
}

enum Media {
    Hls(Vec<Segment>),
    Dash(DashAudio),
}

struct VideoInfo {
    title: String,
    author: String,
    duration_ms: u64,
    stream: Stream,
}

/// Разрешённый ролик: чем играть и каким клиентом его добыли (профиль нужен,
/// чтобы перечитать HLS-плейлист тем же клиентом).
struct Resolved {
    video_id: String,
    title: String,
    author: String,
    duration_ms: u64,
    media: Media,
    client: reqwest::Client,
    profile: ClientProfile,
    visitor: Option<String>,
}

/// Кто спрашивает InnerTube. visionOS отдаёт HLS любым роликам, но
/// требует `visitorData` со страницы YouTube, иначе отвечает LOGIN_REQUIRED.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClientProfile {
    Ios,
    VisionOs,
    Web,
}

fn profile_client(profile: ClientProfile) -> (&'static str, &'static str, &'static str) {
    match profile {
        ClientProfile::Ios => (IOS_CLIENT_NAME, IOS_CLIENT_VERSION, IOS_UA),
        ClientProfile::VisionOs => (VISIONOS_CLIENT_NAME, VISIONOS_CLIENT_VERSION, VISIONOS_UA),
        ClientProfile::Web => (WEB_CLIENT_NAME, WEB_CLIENT_VERSION, WEB_UA),
    }
}

async fn innertube(
    client: &reqwest::Client,
    path: &str,
    body: Value,
    profile: ClientProfile,
    visitor: Option<&str>,
) -> Result<Value> {
    let (name, version, ua) = profile_client(profile);
    let url = format!("{API}/{path}?prettyPrint=false");
    let mut req = client
        .post(&url)
        .header("X-YouTube-Client-Name", name)
        .header("X-YouTube-Client-Version", version)
        .header("User-Agent", ua);
    if let Some(visitor) = visitor {
        req = req.header("X-Goog-Visitor-Id", visitor);
    }
    let resp = req
        .json(&body)
        .send()
        .await
        .with_context(|| path.to_owned())?;
    let status = resp.status();
    if !status.is_success() {
        bail!("YouTube {path}: HTTP {status}");
    }
    let bytes = resp.bytes().await.context("тело ответа YouTube")?;
    if bytes.len() > MAX_JSON {
        bail!("YouTube {path}: ответ больше {MAX_JSON} байт");
    }
    serde_json::from_slice(&bytes).with_context(|| format!("YouTube {path}: JSON"))
}

async fn search(client: &reqwest::Client, query: &str) -> Result<(String, String, String)> {
    let body = json!({
        "context": {"client": {
            "clientName": "WEB",
            "clientVersion": WEB_CLIENT_VERSION,
            "hl": "ru",
            "gl": "RU"
        }},
        "query": query
    });
    let v = innertube(client, "search", body, ClientProfile::Web, None).await?;
    first_video(&v).ok_or_else(|| anyhow::anyhow!("YouTube: ничего не найдено"))
}

/// Поиск с метаданными и продолжением. InnerTube отдаёт до 20 роликов на
/// страницу; `page` — токен предыдущего ответа, а не номер.
async fn search_page(
    client: &reqwest::Client,
    query: &str,
    limit: usize,
    page: Option<&str>,
) -> Result<YouTubeSearchResult> {
    let body = if let Some(token) = page {
        json!({
            "context": {"client": {
                "clientName": "WEB",
                "clientVersion": WEB_CLIENT_VERSION,
                "hl": "ru",
                "gl": "RU"
            }},
            "continuation": token
        })
    } else {
        json!({
            "context": {"client": {
                "clientName": "WEB",
                "clientVersion": WEB_CLIENT_VERSION,
                "hl": "ru",
                "gl": "RU"
            }},
            "query": query
        })
    };
    let v = innertube(client, "search", body, ClientProfile::Web, None).await?;
    let mut renderers = Vec::new();
    collect_video_renderers(&v, 0, &mut renderers);
    let mut hits = Vec::with_capacity(renderers.len());
    for r in renderers {
        if hits.len() >= limit.clamp(1, 50) {
            break;
        }
        if let Some(hit) = video_hit(r) {
            if !hits.iter().any(|h: &YouTubeHit| h.id == hit.id) {
                hits.push(hit);
            }
        }
    }
    let estimated_results = v
        .get("estimatedResults")
        .and_then(|x| {
            x.as_str()
                .and_then(|s| s.parse().ok())
                .or_else(|| x.as_u64())
        })
        .unwrap_or(0);
    Ok(YouTubeSearchResult {
        hits,
        continuation: find_continuation(&v).unwrap_or_default(),
        estimated_results,
    })
}

fn collect_video_renderers<'a>(v: &'a Value, depth: u8, out: &mut Vec<&'a Value>) {
    if depth > 14 {
        return;
    }
    if let Some(r) = v.get("videoRenderer") {
        out.push(r);
    }
    match v {
        Value::Array(items) => {
            for x in items {
                collect_video_renderers(x, depth + 1, out);
            }
        }
        Value::Object(map) => {
            for x in map.values() {
                collect_video_renderers(x, depth + 1, out);
            }
        }
        _ => {}
    }
}

fn video_hit(r: &Value) -> Option<YouTubeHit> {
    let id = r.get("videoId")?.as_str()?.to_owned();
    if id.len() != 11 {
        return None;
    }
    let text = |pointer: &str| {
        r.pointer(pointer)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let runs_text = |key: &str| {
        r.get(key)
            .and_then(|x| x.get("runs"))
            .and_then(Value::as_array)
            .map(|runs| {
                runs.iter()
                    .filter_map(|x| x.get("text").and_then(Value::as_str))
                    .collect::<String>()
            })
            .unwrap_or_default()
    };
    let mut description = runs_text("detailedMetadataSnippets");
    if description.is_empty() {
        if let Some(snips) = r.get("detailedMetadataSnippets").and_then(Value::as_array) {
            description = snips
                .iter()
                .filter_map(|s| {
                    s.pointer("/snippetText/runs")
                        .and_then(Value::as_array)
                        .map(|runs| {
                            runs.iter()
                                .filter_map(|x| x.get("text").and_then(Value::as_str))
                                .collect::<String>()
                        })
                })
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    let live = r
        .get("badges")
        .and_then(Value::as_array)
        .is_some_and(|badges| {
            badges.iter().any(|b| {
                b.pointer("/metadataBadgeRenderer/style")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.contains("LIVE"))
            })
        })
        || r.get("lengthText").is_none();
    let title = runs_text("title");
    let title = if title.is_empty() {
        text("/title/simpleText")
    } else {
        title
    };
    let channel = runs_text("ownerText");
    let channel = if channel.is_empty() {
        runs_text("longBylineText")
    } else {
        channel
    };
    Some(YouTubeHit {
        id,
        title: if title.is_empty() {
            "YouTube".into()
        } else {
            title
        },
        channel,
        duration_s: parse_duration(&text("/lengthText/simpleText")),
        published: text("/publishedTimeText/simpleText"),
        description: description.chars().take(500).collect(),
        live,
        views: text("/viewCountText/simpleText"),
    })
}

fn find_continuation(v: &Value) -> Option<String> {
    fn walk(v: &Value, depth: u8, found: &mut Option<String>) {
        if depth > 16 {
            return;
        }
        if let Some(token) = v
            .pointer("/continuationCommand/token")
            .and_then(Value::as_str)
        {
            *found = Some(token.to_owned());
        }
        match v {
            Value::Array(items) => {
                for x in items {
                    walk(x, depth + 1, found);
                }
            }
            Value::Object(map) => {
                for x in map.values() {
                    walk(x, depth + 1, found);
                }
            }
            _ => {}
        }
    }
    let mut found = None;
    walk(v, 0, &mut found);
    found
}

fn parse_duration(text: &str) -> u64 {
    let mut secs = 0u64;
    let mut parts = 0;
    for p in text.trim().split(':') {
        let Ok(n) = p.parse::<u64>() else {
            return 0;
        };
        secs = secs * 60 + n;
        parts += 1;
    }
    if parts == 0 {
        0
    } else {
        secs
    }
}

/// Подробности: описание, субтитры и комментарии (best-effort).
async fn fetch_details(client: &reqwest::Client, video_id: &str) -> Result<YouTubeDetails> {
    let body = json!({
        "context": {"client": {
            "clientName": "IOS",
            "clientVersion": IOS_CLIENT_VERSION,
            "hl": "ru",
            "gl": "RU",
            "userAgent": IOS_UA
        }},
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true
    });
    let v = innertube(client, "player", body, ClientProfile::Ios, None).await?;
    let title = v
        .pointer("/videoDetails/title")
        .and_then(Value::as_str)
        .unwrap_or("YouTube")
        .to_owned();
    let channel = v
        .pointer("/videoDetails/author")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let length = v
        .pointer("/videoDetails/lengthSeconds")
        .and_then(|x| {
            x.as_str()
                .and_then(|s| s.parse().ok())
                .or_else(|| x.as_u64())
        })
        .unwrap_or(0);
    let description = v
        .pointer("/videoDetails/shortDescription")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(2000)
        .collect::<String>();
    let subtitles = fetch_subtitles(client, &v).await.unwrap_or_default();
    let comments = fetch_comments(client, video_id).await.unwrap_or_default();
    Ok(YouTubeDetails {
        hit: YouTubeHit {
            id: video_id.to_owned(),
            title,
            channel,
            duration_s: length,
            description,
            ..YouTubeHit::default()
        },
        subtitles,
        comments,
    })
}

async fn fetch_subtitles(client: &reqwest::Client, v: &Value) -> Result<String> {
    let tracks = v
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("нет субтитров"))?;
    let track = tracks
        .iter()
        .find(|t| t.get("languageCode").and_then(Value::as_str) == Some("ru"))
        .or_else(|| tracks.first())
        .ok_or_else(|| anyhow::anyhow!("нет субтитров"))?;
    let base = track
        .get("baseUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("нет URL субтитров"))?;
    let url = format!("{base}&fmt=json3");
    let text = fetch_text(client, &url, "субтитры").await?;
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let mut out = String::new();
    if let Some(events) = v.get("events").and_then(Value::as_array) {
        for e in events {
            if let Some(segs) = e.get("segs").and_then(Value::as_array) {
                for s in segs {
                    if let Some(t) = s.get("utf8").and_then(Value::as_str) {
                        if out.chars().count() > 3000 {
                            break;
                        }
                        out.push_str(t);
                    }
                }
                out.push(' ');
            }
        }
    }
    Ok(out.split_whitespace().collect::<Vec<_>>().join(" "))
}

async fn fetch_comments(client: &reqwest::Client, video_id: &str) -> Result<String> {
    let body = json!({
        "context": {"client": {
            "clientName": "WEB",
            "clientVersion": WEB_CLIENT_VERSION,
            "hl": "ru",
            "gl": "RU"
        }},
        "videoId": video_id
    });
    let mut v = innertube(client, "next", body, ClientProfile::Web, None).await?;
    let mut out = collect_comments(&v);
    if out.is_empty() {
        if let Some(token) = find_continuation(&v) {
            let body = json!({
                "context": {"client": {
                    "clientName": "WEB",
                    "clientVersion": WEB_CLIENT_VERSION,
                    "hl": "ru",
                    "gl": "RU"
                }},
                "continuation": token
            });
            v = innertube(client, "next", body, ClientProfile::Web, None).await?;
            out = collect_comments(&v);
            if out.is_empty() {
                if let Some(token) = find_continuation(&v) {
                    let body = json!({
                        "context": {"client": {
                            "clientName": "WEB",
                            "clientVersion": WEB_CLIENT_VERSION,
                            "hl": "ru",
                            "gl": "RU"
                        }},
                        "continuation": token
                    });
                    let page = innertube(client, "next", body, ClientProfile::Web, None).await?;
                    out = collect_comments(&page);
                }
            }
        }
    }
    Ok(out)
}

fn collect_comments(v: &Value) -> String {
    fn walk(v: &Value, depth: u8, out: &mut Vec<String>) {
        if depth > 16 || out.len() >= 6 {
            return;
        }
        if let Some(c) = v.get("commentRenderer") {
            let author = c
                .pointer("/authorText/runs/0/text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let text = c
                .pointer("/contentText/runs")
                .and_then(Value::as_array)
                .map(|runs| {
                    runs.iter()
                        .filter_map(|x| x.get("text").and_then(Value::as_str))
                        .collect::<String>()
                })
                .unwrap_or_default();
            if !text.is_empty() {
                out.push(format!(
                    "{author}: {}",
                    text.chars().take(220).collect::<String>()
                ));
            }
        }
        match v {
            Value::Array(items) => {
                for x in items {
                    walk(x, depth + 1, out);
                }
            }
            Value::Object(map) => {
                for x in map.values() {
                    walk(x, depth + 1, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(v, 0, &mut out);
    out.join(" | ")
}

/// Достаёт `visitorData` из HTML страницы YouTube: он лежит в `ytcfg`.
fn find_visitor_data(body: &str) -> Option<String> {
    for key in ["\"VISITOR_DATA\":\"", "\"visitorData\":\""] {
        if let Some(start) = body.find(key) {
            let rest = &body[start + key.len()..];
            if let Some(end) = rest.find('"') {
                let value = &rest[..end];
                if !value.is_empty() {
                    return Some(value.to_owned());
                }
            }
        }
    }
    None
}

/// Контекст клиента для запроса `player`.
fn player_context(profile: ClientProfile, visitor: Option<&str>) -> Value {
    match profile {
        ClientProfile::VisionOs => {
            let mut client = json!({
                "clientName": "VISIONOS",
                "clientVersion": VISIONOS_CLIENT_VERSION,
                "deviceMake": "Apple",
                "deviceModel": "RealityDevice17,1",
                "osName": "visionOS",
                "osVersion": "26.5.23O471",
                "hl": "en",
                "gl": "US",
                "userAgent": VISIONOS_UA
            });
            if let Some(visitor) = visitor {
                client["visitorData"] = json!(visitor);
            }
            client
        }
        ClientProfile::Ios => json!({
            "clientName": "IOS",
            "clientVersion": IOS_CLIENT_VERSION,
            "deviceMake": "Apple",
            "deviceModel": "iPhone16,2",
            "osName": "iPhone",
            "osVersion": "18.1.0.22B83",
            "hl": "en",
            "gl": "US",
            "userAgent": IOS_UA
        }),
        ClientProfile::Web => json!({
            "clientName": "WEB",
            "clientVersion": WEB_CLIENT_VERSION,
            "hl": "en",
            "gl": "US",
            "userAgent": WEB_UA
        }),
    }
}

async fn video_info(
    client: &reqwest::Client,
    video_id: &str,
    profile: ClientProfile,
    visitor: Option<&str>,
) -> Result<VideoInfo> {
    let body = json!({
        "context": {"client": player_context(profile, visitor)},
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true
    });
    let v = innertube(client, "player", body, profile, visitor).await?;
    let status = v
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if status != "OK" {
        let reason = v
            .pointer("/playabilityStatus/reason")
            .and_then(Value::as_str)
            .unwrap_or("видео недоступно");
        bail!("YouTube: {status}: {reason}");
    }
    let title = v
        .pointer("/videoDetails/title")
        .and_then(Value::as_str)
        .unwrap_or("YouTube")
        .trim()
        .to_owned();
    let author = v
        .pointer("/videoDetails/author")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let stream = if let Some(hls) = v
        .pointer("/streamingData/hlsManifestUrl")
        .and_then(Value::as_str)
    {
        Stream::Hls(hls.to_owned())
    } else if let Some(dash) = pick_dash_audio(&v) {
        Stream::Dash(dash)
    } else {
        bail!("YouTube: нет ни HLS, ни DASH-аудио");
    };
    let duration_ms = v
        .pointer("/videoDetails/lengthSeconds")
        .and_then(|x| {
            x.as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .or_else(|| x.as_u64())
        })
        .unwrap_or(0)
        * 1000;
    Ok(VideoInfo {
        title,
        author,
        duration_ms,
        stream,
    })
}

/// Выбирает AAC-LC MP4 (itag 140) из adaptiveFormats, иначе любой AAC.
fn pick_dash_audio(v: &Value) -> Option<DashAudio> {
    let formats = v.pointer("/streamingData/adaptiveFormats")?.as_array()?;
    let mut best: Option<(bool, i64, &Value)> = None;
    for f in formats {
        let mime = f.get("mimeType").and_then(Value::as_str).unwrap_or("");
        if !mime.starts_with("audio/mp4") || f.get("url").and_then(Value::as_str).is_none() {
            continue;
        }
        let lc = mime.contains("mp4a.40.2");
        let bitrate = f.get("bitrate").and_then(Value::as_i64).unwrap_or(0);
        let better = best
            .map(|(blc, bb, _)| (lc && !blc) || (lc == blc && bitrate > bb))
            .unwrap_or(true);
        if better {
            best = Some((lc, bitrate, f));
        }
    }
    let f = best?.2;
    let url = f.get("url")?.as_str()?.to_owned();
    let len = f
        .get("contentLength")
        .and_then(|x| {
            x.as_u64()
                .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0);
    Some(DashAudio { url, len })
}

/// Переписывает media-URL на общий фронт. Возвращает (URL, исходный Host).
fn front_url(url: &str) -> Option<(String, String)> {
    let u = url::Url::parse(url).ok()?;
    let host = u.host_str()?;
    if host != "googlevideo.com" && !host.ends_with(".googlevideo.com") {
        return None;
    }
    let mut target = format!("https://{FRONT_HOST}{}", u.path());
    if let Some(q) = u.query() {
        target.push('?');
        target.push_str(q);
    }
    Some((target, host.to_owned()))
}

/// Пробует direct и общий фронт. Манифесты сначала идут через фронт:
/// на сетях с блокировкой googlevideo он доступен, а direct висит.
async fn fetch_media(
    client: &reqwest::Client,
    url: &str,
    max: usize,
    what: &str,
) -> Result<Vec<u8>> {
    let mut targets = vec![(url.to_owned(), None)];
    // Фронт выручает только для манифестов. Медиасегменты rr*.googlevideo.com
    // через него отдают 421/404, поэтому их пробуем напрямую.
    if let Some((target, host)) = front_url(url) {
        if host == "manifest.googlevideo.com" {
            targets.insert(0, (target, Some(host)));
        }
    }
    let mut errors: Vec<String> = Vec::new();
    for (target, host) in targets {
        let label = if host.is_some() {
            format!("через {FRONT_HOST}")
        } else {
            "напрямую".to_owned()
        };
        let mut req = client.get(&target).header("User-Agent", IOS_UA);
        if let Some(host) = host {
            req = req.header(reqwest::header::HOST, host);
        }
        match tokio::time::timeout(MEDIA_TIMEOUT, req.send()).await {
            Ok(Ok(resp)) => {
                let status = resp.status();
                if status.is_success() {
                    let bytes = resp.bytes().await.with_context(|| what.to_owned())?;
                    if bytes.len() > max {
                        bail!("{what}: ответ больше {max} байт");
                    }
                    if bytes.is_empty() {
                        errors.push(format!("{label}: пустой ответ"));
                        continue;
                    }
                    return Ok(bytes.to_vec());
                }
                errors.push(format!("{label}: HTTP {status}"));
                if status.as_u16() == 403 || status.as_u16() == 410 {
                    break;
                }
            }
            Ok(Err(e)) => errors.push(format!("{label}: {e:#}")),
            Err(_) => errors.push(format!("{label}: тайм-аут")),
        }
    }
    bail!("{what}: {}", errors.join("; "))
}

async fn fetch_text(client: &reqwest::Client, url: &str, what: &str) -> Result<String> {
    let bytes = fetch_media(client, url, MAX_JSON, what).await?;
    String::from_utf8(bytes).with_context(|| format!("{what}: не UTF-8"))
}

async fn audio_segments(client: &reqwest::Client, master: &str) -> Result<Vec<Segment>> {
    let master = fetch_text(client, master, "HLS master").await?;
    let playlist = pick_audio_playlist(&master)
        .ok_or_else(|| anyhow::anyhow!("YouTube: в HLS нет аудиодорожки"))?;
    let body = fetch_text(client, &playlist, "HLS playlist").await?;
    let segments = parse_segments_detailed(&body);
    if segments.is_empty() {
        bail!("YouTube: пустой HLS-плейлист");
    }
    Ok(segments)
}

async fn fetch_segment(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    // DPI-обход иногда срабатывает не с первого раза; один повтор заметно
    // снижает вероятность «включаю» без звука.
    match fetch_media(client, url, MAX_SEGMENT, "HLS сегмент").await {
        Ok(bytes) => Ok(bytes),
        Err(first) => {
            tokio::time::sleep(Duration::from_millis(300)).await;
            fetch_media(client, url, MAX_SEGMENT, "HLS сегмент")
                .await
                .map_err(|second| anyhow::anyhow!("{first:#}; повтор: {second:#}"))
        }
    }
}

/// Один байт по нужному смещению: `Some(true)` — отдают, `Some(false)` —
/// отказ (403/416), `None` — сеть не дала разобраться.
async fn probe_range(client: &reqwest::Client, url: &str, at: u64) -> Option<bool> {
    let req = client
        .get(url)
        .header(reqwest::header::RANGE, format!("bytes={at}-{at}"));
    match tokio::time::timeout(MEDIA_TIMEOUT, req.send()).await {
        Ok(Ok(resp)) => {
            let code = resp.status().as_u16();
            if resp.status().is_success() {
                Some(true)
            } else if code == 403 || code == 416 {
                Some(false)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Сколько байт файла реально отдаёт сервер: 0 — целиком или неизвестно.
async fn dash_window(client: &reqwest::Client, dash: &DashAudio) -> u64 {
    if dash.len <= DASH_PROBE_AT {
        return 0;
    }
    match probe_range(client, &dash.url, DASH_PROBE_AT).await {
        Some(true) => return 0,
        // Не смогли выяснить — считаем, что файл полный: лучше попробовать
        // играть, чем обрезать ролик по ошибке.
        None => return 0,
        Some(false) => {}
    }
    let (mut lo, mut hi) = (0u64, DASH_PROBE_AT);
    // Четыре шага дают точность 128 КиБ — для оценки «сколько минут звука»
    // этого хватает, а старт не ждёт лишних запросов.
    for _ in 0..4 {
        let mid = lo + (hi - lo) / 2;
        match probe_range(client, &dash.url, mid).await {
            Some(true) => lo = mid,
            Some(false) => hi = mid,
            None => return 0,
        }
    }
    lo.max(1)
}

/// Сколько звука помещается в доступное окно файла.
fn dash_limit_ms(dash: &DashAudio, duration_ms: u64, window: u64) -> u64 {
    if window == 0 || duration_ms == 0 || dash.len == 0 || window >= dash.len {
        return 0;
    }
    (window.saturating_mul(duration_ms) / dash.len).max(1_000)
}

/// «2 мин», «75 с» — для ответа ассистента.
fn human_limit(ms: u64) -> String {
    let secs = ms / 1000;
    if secs >= 90 {
        format!("{} мин", (secs + 30) / 60)
    } else {
        format!("{secs} с")
    }
}

/// Свежий манифест того же видео: ссылки на сегменты живут около шести
/// часов, поэтому после обрыва плейлист надо перечитать.
async fn fresh_segments(
    client: &reqwest::Client,
    video_id: &str,
    profile: ClientProfile,
    visitor: Option<&str>,
) -> Option<Vec<Segment>> {
    match video_info(client, video_id, profile, visitor).await {
        Ok(info) => match info.stream {
            Stream::Hls(master) => match audio_segments(client, &master).await {
                Ok(fresh) if !fresh.is_empty() => Some(fresh),
                Ok(_) => None,
                Err(e) => {
                    tracing::warn!("youtube: HLS не обновился: {e:#}");
                    None
                }
            },
            Stream::Dash(_) => None,
        },
        Err(e) => {
            tracing::warn!("youtube: видео не обновилось: {e:#}");
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_hls(
    client: reqwest::Client,
    video_id: String,
    profile: ClientProfile,
    visitor: Option<String>,
    mut segments: Vec<Segment>,
    mut index: usize,
    tx: mpsc::Sender<(u32, Vec<i16>)>,
    stop: Arc<AtomicBool>,
    position: Arc<AtomicU64>,
    failed: Arc<AtomicBool>,
) {
    // Один битый сегмент не повод считать ролик законченным: пропускаем его
    // и идём дальше, а плейлист перечитываем только после серии промахов.
    let mut misses = 0u8;
    while index < segments.len() {
        if stop.load(Ordering::Acquire) {
            return;
        }
        match fetch_segment(&client, &segments[index].url).await {
            Ok(bytes) => match tokio::task::spawn_blocking(move || decode_adts(&bytes)).await {
                Ok(Ok((rate, mono))) => {
                    misses = 0;
                    let per = (rate as usize * CHUNK_MS as usize / 1000).max(1);
                    for chunk in mono.chunks(per) {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        if tx.send((rate, chunk.to_vec())).await.is_err() {
                            return;
                        }
                    }
                    index += 1;
                }
                Ok(Err(e)) => {
                    tracing::warn!("youtube: сегмент {index}: {e:#}");
                    index += 1;
                }
                Err(e) => {
                    tracing::warn!("youtube: декодер: {e}");
                    return;
                }
            },
            Err(e) => {
                misses = misses.saturating_add(1);
                tracing::warn!("youtube: сегмент {index} не взят: {e:#}");
                if misses < 3 {
                    index += 1;
                    continue;
                }
                tracing::info!("youtube: обновляю HLS после {e:#}");
                match fresh_segments(&client, &video_id, profile, visitor.as_deref()).await {
                    Some(fresh) => {
                        // Плейлист мог сдвинуться: продолжаем с текущей
                        // позиции, а не с устаревшего индекса.
                        index = segments_after(&fresh, position.load(Ordering::Relaxed));
                        segments = fresh;
                        misses = 0;
                    }
                    None => {
                        failed.store(true, Ordering::Release);
                        tracing::warn!("youtube: поток остановлен: {e:#}");
                        return;
                    }
                }
            }
        }
    }
    tracing::info!("youtube: воспроизведение завершено");
}

/// Громкость YouTube во время речи ассистента, проценты.
struct PendingAudio {
    stop: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for PendingAudio {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            self.stop.store(true, Ordering::Release);
            task.abort();
        }
    }
}

fn audio_thread(
    mut rx: mpsc::Receiver<(u32, Vec<i16>)>,
    paused: Arc<AtomicBool>,
    ducked: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    position: Arc<AtomicU64>,
    mut pcm: Pcm,
) {
    let mut gain = MediaGain::new(OUT_RATE);
    let mut resampler: Option<(u32, LinearResampler)> = None;
    let period = (OUT_RATE as usize * OUT_PERIOD_MS as usize / 1000).max(1);
    while let Some((rate, mono)) = rx.blocking_recv() {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let mono = if rate == OUT_RATE {
            resampler = None;
            mono
        } else {
            if resampler.as_ref().map(|(r, _)| *r) != Some(rate) {
                resampler = Some((rate, LinearResampler::new(rate, OUT_RATE)));
            }
            let (_, r) = resampler.as_mut().expect("resampler");
            r.process(&mono)
        };
        let mut flushed = false;
        for block in mono.chunks(period) {
            loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                if !paused.load(Ordering::Acquire) {
                    break;
                }
                if !flushed {
                    pcm.stop();
                    flushed = true;
                }
                thread::sleep(Duration::from_millis(20));
            }
            flushed = false;
            let mut stereo = Vec::with_capacity(block.len() * 2);
            for &sample in block {
                stereo.extend_from_slice(&[sample; 2]);
            }
            gain.apply_stereo(&mut stereo, ducked.load(Ordering::Acquire));
            if let Err(e) = pcm.write(&stereo) {
                tracing::warn!("youtube: ALSA: {e:#}");
                thread::sleep(Duration::from_millis(100));
            } else {
                position.fetch_add(
                    block.len() as u64 * 1000 / OUT_RATE as u64,
                    Ordering::Relaxed,
                );
            }
        }
    }
    if !stop.load(Ordering::Acquire) {
        let _ = pcm.drain(|| stop.load(Ordering::Acquire));
    }
}

/// Достаёт id из ссылок youtu.be, watch?v=, shorts, live и встраиваний.
pub fn extract_video_id(text: &str) -> Option<String> {
    let text = text.trim();
    if text.len() == 11
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Some(text.to_owned());
    }
    let url = url::Url::parse(text).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if !(host == "youtu.be"
        || host.ends_with(".youtube.com")
        || host == "youtube.com"
        || host.ends_with(".youtube-nocookie.com"))
    {
        return None;
    }
    if host == "youtu.be" {
        return url
            .path_segments()
            .and_then(|mut s| s.find(|p| !p.is_empty()))
            .and_then(clean_id);
    }
    if let Some(v) = url
        .query_pairs()
        .find(|(k, _)| k == "v")
        .map(|(_, v)| v.into_owned())
        .and_then(|v| clean_id(&v))
    {
        return Some(v);
    }
    let mut parts = url.path_segments()?;
    match parts.next()? {
        "shorts" | "live" | "embed" | "v" => parts.next().and_then(clean_id),
        _ => None,
    }
}

fn clean_id(s: &str) -> Option<String> {
    let id = s.split(['&', '?', '/']).next().unwrap_or(s);
    (id.len() == 11
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    .then(|| id.to_owned())
}

fn first_video(v: &Value) -> Option<(String, String, String)> {
    fn walk(v: &Value, depth: u8) -> Option<(String, String, String)> {
        if depth > 12 {
            return None;
        }
        if let Some(r) = v.get("videoRenderer") {
            if let Some(id) = r.get("videoId").and_then(Value::as_str) {
                if id.len() == 11
                    && id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    let title = r
                        .pointer("/title/runs/0/text")
                        .and_then(Value::as_str)
                        .or_else(|| r.pointer("/title/simpleText").and_then(Value::as_str))
                        .unwrap_or("YouTube")
                        .to_owned();
                    let author = r
                        .pointer("/ownerText/runs/0/text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    return Some((id.to_owned(), title, author));
                }
            }
        }
        match v {
            Value::Array(items) => items.iter().find_map(|x| walk(x, depth + 1)),
            Value::Object(map) => map.values().find_map(|x| walk(x, depth + 1)),
            _ => None,
        }
    }
    walk(v, 0)
}

/// Выбирает из master-плейлиста аудио с AAC 128k (itag 140/234).
fn pick_audio_playlist(master: &str) -> Option<String> {
    let mut audio = Vec::new();
    for line in master.lines() {
        if !line.starts_with("#EXT-X-MEDIA:") || !line.contains("TYPE=AUDIO") {
            continue;
        }
        let Some(uri) = line
            .split("URI=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
        else {
            continue;
        };
        audio.push(uri.to_owned());
    }
    audio
        .iter()
        .find(|u| u.contains("itag/234") || u.contains("itag/140"))
        .or_else(|| audio.first())
        .cloned()
}

fn parse_segments_detailed(playlist: &str) -> Vec<Segment> {
    if playlist.lines().any(|l| l.starts_with("#EXT-X-MAP:")) {
        tracing::warn!("youtube: HLS с EXT-X-MAP (fMP4) не поддержан");
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut duration_ms = 0u64;
    for line in playlist.lines().map(str::trim) {
        if let Some(v) = line.strip_prefix("#EXTINF:") {
            let secs = v.split(',').next().unwrap_or("").trim();
            duration_ms = secs
                .parse::<f64>()
                .map(|s| (s * 1000.0).round() as u64)
                .unwrap_or(0);
        } else if !line.is_empty() && !line.starts_with('#') && line.starts_with("http") {
            out.push(Segment {
                url: line.to_owned(),
                duration_ms,
            });
            duration_ms = 0;
        }
    }
    out
}

/// Совместимость с диагностикой: только URL.
#[cfg(test)]
fn parse_segments(playlist: &str) -> Vec<String> {
    parse_segments_detailed(playlist)
        .into_iter()
        .map(|s| s.url)
        .collect()
}

/// Индекс сегмента, с которого начинается позиция `start_ms`.
fn segments_after(segments: &[Segment], start_ms: u64) -> usize {
    let mut acc = 0u64;
    for (i, s) in segments.iter().enumerate() {
        if acc + s.duration_ms > start_ms {
            return i;
        }
        acc += s.duration_ms;
    }
    segments.len().saturating_sub(1)
}

/// Декодирует один HLS-сегмент (ADTS AAC, возможно с ID3) в моно PCM.
pub fn decode_adts(bytes: &[u8]) -> Result<(u32, Vec<i16>)> {
    let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes.to_vec())), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("aac");
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .context("AAC: контейнер")?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| anyhow::anyhow!("AAC: нет аудиодорожки"))?;
    let params = match &track.codec_params {
        Some(CodecParameters::Audio(p)) => p.clone(),
        _ => bail!("AAC: неверные параметры дорожки"),
    };
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .context("AAC: декодер")?;
    let mut rate = 0u32;
    let mut out: Vec<i16> = Vec::new();
    loop {
        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(e) => {
                if out.is_empty() {
                    return Err(anyhow::anyhow!("AAC: {e}"));
                }
                break;
            }
        };
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(e) => bail!("AAC: декодирование: {e}"),
        };
        rate = decoded.spec().rate();
        let channels = decoded.spec().channels().count();
        if channels == 0 {
            continue;
        }
        let mut interleaved = vec![0i16; decoded.samples_interleaved()];
        decoded.copy_to_slice_interleaved(&mut interleaved[..]);
        if channels == 1 {
            out.extend_from_slice(&interleaved);
        } else {
            for frame in interleaved.chunks_exact(channels) {
                let sum: i32 = frame.iter().map(|&s| i32::from(s)).sum();
                out.push((sum / channels as i32) as i16);
            }
        }
    }
    if rate == 0 {
        bail!("AAC: пустой сегмент");
    }
    Ok((rate, out))
}

/// Читает MP4 по HTTP Range: DASH-аудио бывает на 30–90 МБ, целиком
/// в память его грузить нельзя. Symphonia может искать к moov/индексу.
struct HttpRangeReader {
    client: reqwest::blocking::Client,
    url: String,
    pos: u64,
    len: u64,
    buf: Vec<u8>,
    buf_pos: u64,
    /// Текущее смещение наружу: по нему видно, где именно оборвалось чтение.
    read_pos: Arc<AtomicU64>,
}

const DASH_CHUNK: u64 = 512 * 1024;

impl HttpRangeReader {
    fn new(proxy: &str, url: &str, len: u64, read_pos: Arc<AtomicU64>) -> Result<Self> {
        let mut builder = reqwest::blocking::Client::builder()
            .user_agent(IOS_UA)
            .http1_only()
            .connect_timeout(Duration::from_secs(6))
            // Общий лимит запроса должен вмещать целый 512 КиБ-кусок:
            // заблокированные каналы иногда отдают 30–50 КиБ/с, и 15 с
            // рвали валидную загрузку на середине.
            .timeout(Duration::from_secs(60));
        if !proxy.is_empty() {
            builder = builder.proxy(reqwest::Proxy::all(proxy).with_context(|| {
                format!(
                    "youtube_proxy {}",
                    petrovich_core::config::redact_proxy(proxy)
                )
            })?);
        }
        let client = builder.build().context("HTTP-клиент DASH")?;
        let len = if len != 0 {
            len
        } else {
            let resp = client
                .get(url)
                .header(reqwest::header::RANGE, "bytes=0-0")
                .send()
                .context("DASH: размер")?;
            resp.headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.rsplit('/').next())
                .and_then(|s| s.parse().ok())
                .or_else(|| resp.content_length())
                .ok_or_else(|| anyhow::anyhow!("DASH: неизвестный размер файла"))?
        };
        Ok(Self {
            client,
            url: url.to_owned(),
            pos: 0,
            len,
            buf: Vec::new(),
            buf_pos: 0,
            read_pos,
        })
    }

    fn fill(&mut self) -> std::io::Result<()> {
        // byedpi иногда рвёт первую попытку range-запроса: без повтора
        // DASH-поток начинается с тишины. Отказ 403/416 повторять
        // бессмысленно: это не сеть, а граница доступного окна.
        let mut last = None;
        for attempt in 0..3 {
            match self.fill_once() {
                Ok(()) => return Ok(()),
                Err(e) => {
                    let text = e.to_string();
                    let denied = text.contains("HTTP 403") || text.contains("HTTP 416");
                    last = Some(e);
                    if denied || attempt == 2 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(300));
                }
            }
        }
        Err(last.unwrap_or_else(|| std::io::Error::other("DASH: range не прочитан")))
    }

    fn fill_once(&mut self) -> std::io::Result<()> {
        let end = (self.pos + DASH_CHUNK - 1).min(self.len.saturating_sub(1));
        let want = (end - self.pos + 1) as usize;
        let resp = self
            .client
            .get(&self.url)
            .header(
                reqwest::header::RANGE,
                format!("bytes={}-{}", self.pos, end),
            )
            .send()
            .map_err(io_err)?;
        let status = resp.status();
        if !status.is_success() {
            return Err(std::io::Error::other(format!("DASH: HTTP {status}")));
        }
        if status == reqwest::StatusCode::OK && self.pos != 0 {
            return Err(std::io::Error::other("DASH: сервер не поддержал Range"));
        }
        let mut buf = Vec::with_capacity(want);
        resp.take(want as u64).read_to_end(&mut buf)?;
        if buf.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "DASH: пустой range",
            ));
        }
        self.buf = buf;
        self.buf_pos = self.pos;
        Ok(())
    }
}

fn io_err(e: reqwest::Error) -> std::io::Error {
    std::io::Error::other(e)
}

impl Read for HttpRangeReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.len {
            return Ok(0);
        }
        let off = self.pos.wrapping_sub(self.buf_pos);
        if self.buf.is_empty() || self.pos < self.buf_pos || off >= self.buf.len() as u64 {
            self.fill()?;
        }
        let off = (self.pos - self.buf_pos) as usize;
        let n = out.len().min(self.buf.len() - off);
        out[..n].copy_from_slice(&self.buf[off..off + n]);
        self.pos += n as u64;
        self.read_pos.store(self.pos, Ordering::Relaxed);
        Ok(n)
    }
}

impl Seek for HttpRangeReader {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        let target = match from {
            SeekFrom::Start(n) => i128::from(n),
            SeekFrom::End(n) => i128::from(self.len) + i128::from(n),
            SeekFrom::Current(n) => i128::from(self.pos) + i128::from(n),
        };
        if target < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "DASH: seek до начала",
            ));
        }
        self.pos = (target as u64).min(self.len);
        self.read_pos.store(self.pos, Ordering::Relaxed);
        Ok(self.pos)
    }
}

impl MediaSource for HttpRangeReader {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

fn open_dash(proxy: &str, dash: &DashAudio, read_pos: Arc<AtomicU64>) -> Result<DashReader> {
    let reader = HttpRangeReader::new(proxy, &dash.url, dash.len, read_pos)?;
    let mss = MediaSourceStream::new(Box::new(reader), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("m4a");
    let format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .context("DASH: контейнер")?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| anyhow::anyhow!("DASH: нет аудиодорожки"))?;
    let track_id = track.id;
    let params = match &track.codec_params {
        Some(CodecParameters::Audio(p)) => p.clone(),
        _ => bail!("DASH: неверные параметры дорожки"),
    };
    let decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .context("DASH: декодер")?;
    Ok((format, decoder, track_id))
}

/// Проверяет DASH до обещания «включаю»: открывает контейнер и декодирует
/// первый аудиопакет.
async fn probe_dash(proxy: String, dash: DashAudio) -> Result<()> {
    let pcm = tokio::task::spawn_blocking(move || {
        let read_pos = Arc::new(AtomicU64::new(0));
        let (mut format, mut decoder, track_id) = open_dash(&proxy, &dash, read_pos)?;
        for _ in 0..64 {
            let packet = match format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => break,
                Err(e) => bail!("DASH: {e}"),
            };
            if packet.track_id != track_id {
                continue;
            }
            match decoder.decode(&packet) {
                Ok(d) if d.frames() > 0 => return Ok(()),
                Ok(_) => continue,
                Err(SymphoniaError::DecodeError(_)) => continue,
                Err(e) => bail!("DASH: {e}"),
            }
        }
        bail!("DASH: нет аудиокадров")
    })
    .await
    .context("youtube: DASH-проба")?;
    pcm
}

/// Последовательное декодирование всего DASH-аудио в PCM-канал.
/// Блокирующая функция: вызывается из spawn_blocking.
fn notify_ready(ready: &mut Option<tokio::sync::oneshot::Sender<Result<()>>>, result: Result<()>) {
    if let Some(tx) = ready.take() {
        let _ = tx.send(result);
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_dash(
    proxy: &str,
    url: &str,
    len: u64,
    start_ms: u64,
    window: u64,
    tx: mpsc::Sender<(u32, Vec<i16>)>,
    stop: &AtomicBool,
    position: &AtomicU64,
    failed: &AtomicBool,
    mut ready: Option<tokio::sync::oneshot::Sender<Result<()>>>,
) -> Result<()> {
    let result = decode_dash_inner(
        proxy, url, len, start_ms, window, tx, stop, position, failed, &mut ready,
    );
    if let Some(tx) = ready.take() {
        let _ = tx.send(match &result {
            Ok(()) => Ok(()),
            Err(e) => Err(anyhow::anyhow!("{e:#}")),
        });
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn decode_dash_inner(
    proxy: &str,
    url: &str,
    len: u64,
    start_ms: u64,
    window: u64,
    tx: mpsc::Sender<(u32, Vec<i16>)>,
    stop: &AtomicBool,
    position: &AtomicU64,
    failed: &AtomicBool,
    ready: &mut Option<tokio::sync::oneshot::Sender<Result<()>>>,
) -> Result<()> {
    let dash = DashAudio {
        url: url.to_owned(),
        len,
    };
    let read_pos = Arc::new(AtomicU64::new(0));
    let read_watch = Arc::clone(&read_pos);
    let (mut format, mut decoder, track_id) = open_dash(proxy, &dash, read_pos)?;
    if start_ms > 0 {
        use symphonia::core::formats::{SeekMode, SeekTo};
        use symphonia::core::units::Time;
        let Some(time) = Time::try_from_secs_f64(start_ms as f64 / 1000.0) else {
            bail!("DASH: неверная позиция {start_ms} мс");
        };
        match format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time,
                track_id: Some(track_id),
            },
        ) {
            Ok(_) => {
                decoder.reset();
                position.store(start_ms, Ordering::Release);
                tracing::info!("youtube: DASH с {start_ms} мс");
            }
            Err(e) => tracing::warn!("youtube: DASH seek: {e}; играю с начала"),
        }
    }
    let mut rate = 0u32;
    let mut pending: Vec<i16> = Vec::new();
    loop {
        if stop.load(Ordering::Acquire) {
            if rate == 0 {
                bail!("DASH: остановлено до первого пакета");
            }
            return Ok(());
        }
        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(e) => {
                if rate == 0 {
                    bail!("DASH: {e}");
                }
                let at = read_watch.load(Ordering::Relaxed);
                let text = e.to_string();
                let denied = text.contains("HTTP 403") || text.contains("HTTP 416");
                // Обрыв на границе известного окна — это всё, что дал сервер,
                // а не ошибка сети. Всё остальное считаем сбоем.
                let window_end = window > 0 && (denied || at + 64 * 1024 >= window);
                if window_end {
                    tracing::warn!("youtube: DASH: доступное окно исчерпано на {at} байте");
                    break;
                }
                failed.store(true, Ordering::Release);
                bail!("DASH: чтение оборвалось на {at} байте: {e}");
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(e) => {
                failed.store(true, Ordering::Release);
                bail!("DASH: декодирование: {e}");
            }
        };
        rate = decoded.spec().rate();
        let channels = decoded.spec().channels().count();
        if channels == 0 {
            continue;
        }
        if rate == 0 {
            bail!("DASH: нулевая частота");
        }
        // Сигналим «включаю» только после реального аудиокадра.
        notify_ready(ready, Ok(()));
        let mut interleaved = vec![0i16; decoded.samples_interleaved()];
        decoded.copy_to_slice_interleaved(&mut interleaved[..]);
        if channels == 1 {
            pending.extend_from_slice(&interleaved);
        } else {
            for frame in interleaved.chunks_exact(channels) {
                let sum: i32 = frame.iter().map(|&s| i32::from(s)).sum();
                pending.push((sum / channels as i32) as i16);
            }
        }
        let per = (rate as usize * CHUNK_MS as usize / 1000).max(1);
        while pending.len() >= per {
            let chunk: Vec<i16> = pending.drain(..per).collect();
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            if tx.blocking_send((rate, chunk)).is_err() {
                return Ok(());
            }
        }
    }
    if rate == 0 {
        failed.store(true, Ordering::Release);
        bail!("DASH: пустой поток");
    }
    if !pending.is_empty() && tx.blocking_send((rate, pending)).is_err() {
        return Ok(());
    }
    Ok(())
}

/// Проверка произвольного HTTPS через оба клиента и прокси.
pub async fn http_check(cfg: &ToolsConfig, url: &str) -> Result<String> {
    let p = YouTubePlayer::new(cfg, String::new())?;
    let a = match p.client.get(url).send().await {
        Ok(r) => format!("{}", r.status()),
        Err(e) => format!("ошибка: {e}"),
    };
    let b = match p.tls12.get(url).send().await {
        Ok(r) => format!("{}", r.status()),
        Err(e) => format!("ошибка: {e}"),
    };
    Ok(format!("tls1.3: {a}; tls1.2: {b}"))
}

/// Проверка без звука: разрешение, источник и декодирование первого пакета.
pub async fn check(cfg: &ToolsConfig, query: &str) -> Result<String> {
    let p = YouTubePlayer::new(cfg, String::new())?;
    let resolved = p.start(query).await?;
    let video_id = resolved.video_id.clone();
    let title = resolved.title.clone();
    let author = resolved.author.clone();
    let detail = match resolved.media {
        Media::Hls(segments) => {
            let bytes = fetch_segment(&resolved.client, &segments[0].url).await?;
            let (rate, pcm) = decode_adts(&bytes)?;
            format!(
                "HLS: сегментов: {}, декодировано: {} сэмплов @ {rate} Гц (клиент {:?})",
                segments.len(),
                pcm.len(),
                resolved.profile
            )
        }
        Media::Dash(dash) => {
            probe_dash(p.proxy.clone(), dash).await?;
            "DASH: контейнер и первый аудиопакет декодированы".to_owned()
        }
    };
    let mut out = format!(
        "{video_id}: {title}{}\n{detail}",
        if author.is_empty() {
            String::new()
        } else {
            format!(" — {author}")
        }
    );
    out.push_str(&format!(
        "\nпрокси: {}",
        if cfg.youtube.proxy.trim().is_empty() {
            "нет"
        } else {
            cfg.youtube.proxy.trim()
        }
    ));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_video_ids() {
        for s in [
            "dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=10",
            "https://m.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ?si=x",
            "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ",
        ] {
            assert_eq!(extract_video_id(s).as_deref(), Some("dQw4w9WgXcQ"), "{s}");
        }
        assert_eq!(extract_video_id("просто запрос"), None);
        assert_eq!(
            extract_video_id("https://example.com/watch?v=dQw4w9WgXcQ"),
            None
        );
    }

    #[test]
    fn fronts_only_googlevideo() {
        let (u, h) = front_url("https://rr3---sn-x.googlevideo.com/videoplayback?id=1").unwrap();
        assert_eq!(h, "rr3---sn-x.googlevideo.com");
        assert_eq!(u, "https://youtubei.googleapis.com/videoplayback?id=1");
        assert!(front_url("https://i.ytimg.com/x.jpg").is_none());
        assert!(front_url("https://www.youtube.com/watch?v=x").is_none());
    }

    #[test]
    fn picks_highest_aac_audio() {
        let master = r#"#EXTM3U
#EXT-X-MEDIA:URI="https://x/playlist?itag/233",TYPE=AUDIO,GROUP-ID="aud",NAME="low"
#EXT-X-MEDIA:URI="https://x/playlist?itag/234",TYPE=AUDIO,GROUP-ID="aud",NAME="high"
#EXT-X-MEDIA:URI="https://x/tts",TYPE=SUBTITLES,GROUP-ID="vtt"
"#;
        assert_eq!(
            pick_audio_playlist(master).as_deref(),
            Some("https://x/playlist?itag/234")
        );
    }

    #[test]
    fn parses_segments_and_rejects_fmp4() {
        let p = "#EXTM3U\n#EXTINF:5,\nhttps://a/1\n#EXTINF:5,\nhttps://a/2\n";
        assert_eq!(parse_segments(p), vec!["https://a/1", "https://a/2"]);
        assert!(parse_segments("#EXTM3U\n#EXT-X-MAP:URI=\"x\"\nhttps://a/1\n").is_empty());
    }

    #[test]
    fn reads_first_search_result() {
        let v: Value = serde_json::from_str(
            r#"{"contents":{"twoColumnSearchResultsRenderer":{"primaryContents":{"sectionListRenderer":{"contents":[
                {"itemSectionRenderer":{"contents":[
                    {"videoRenderer":{"videoId":"abcdefghijk","title":{"runs":[{"text":"Подкаст"}]},"ownerText":{"runs":[{"text":"Автор"}]}}}
                ]}}
            ]}}}}}"#,
        )
        .unwrap();
        assert_eq!(
            first_video(&v),
            Some(("abcdefghijk".into(), "Подкаст".into(), "Автор".into()))
        );
    }

    #[tokio::test]
    #[ignore = "сеть: живой YouTube"]
    async fn resolves_and_decodes_live_video() {
        let cfg = ToolsConfig::default();
        let p = YouTubePlayer::new(&cfg, "default".into()).unwrap();
        let info = video_info(&p.client, "dQw4w9WgXcQ", ClientProfile::Ios, None)
            .await
            .unwrap();
        let Stream::Hls(master) = info.stream else {
            panic!("у Rick Astley ожидался HLS");
        };
        let segments = audio_segments(&p.client, &master).await.unwrap();
        assert!(segments.len() > 3);
        let bytes = fetch_segment(&p.client, &segments[0].url).await.unwrap();
        let (rate, pcm) = decode_adts(&bytes).unwrap();
        assert_eq!(rate, 44_100);
        assert!(pcm.len() > 44_100);
    }

    #[tokio::test]
    #[ignore = "сеть: живой YouTube"]
    async fn probes_live_dash_podcast() {
        let cfg = ToolsConfig::default();
        let p = YouTubePlayer::new(&cfg, "default".into()).unwrap();
        // Подкаст «В два ствола»: у него нет HLS, только DASH-аудио.
        let info = video_info(&p.client, "JXzxv5AmVB4", ClientProfile::Ios, None)
            .await
            .unwrap();
        let Stream::Dash(dash) = info.stream else {
            panic!("у подкаста ожидался DASH");
        };
        probe_dash(p.proxy.clone(), dash).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "сеть: живой YouTube"]
    async fn decodes_live_dash_audio() {
        let cfg = ToolsConfig::default();
        let p = YouTubePlayer::new(&cfg, "default".into()).unwrap();
        let info = video_info(&p.client, "JXzxv5AmVB4", ClientProfile::Ios, None)
            .await
            .unwrap();
        let Stream::Dash(dash) = info.stream else {
            panic!("у подкаста ожидался DASH");
        };
        let (rate, samples) = tokio::task::spawn_blocking(move || {
            let (mut format, mut decoder, track_id) =
                open_dash("", &dash, Arc::new(AtomicU64::new(0)))?;
            let mut rate = 0u32;
            let mut samples = 0usize;
            while samples < 96_000 {
                let packet = match format.next_packet() {
                    Ok(Some(p)) => p,
                    Ok(None) => break,
                    Err(e) => bail!("DASH: {e}"),
                };
                if packet.track_id != track_id {
                    continue;
                }
                let decoded = decoder.decode(&packet)?;
                rate = decoded.spec().rate();
                samples += decoded.frames();
            }
            Ok::<_, anyhow::Error>((rate, samples))
        })
        .await
        .unwrap()
        .unwrap();
        assert!(rate > 0, "нет частоты дискретизации");
        assert!(samples >= 96_000, "декодировано только {samples} сэмплов");
    }

    #[test]
    fn extracts_visitor_data() {
        let html = r#"{"INNERTUBE_API_KEY":"x","VISITOR_DATA":"CgtBbGtleA%3D%3D","y":1}"#;
        assert_eq!(find_visitor_data(html).as_deref(), Some("CgtBbGtleA%3D%3D"));
        assert_eq!(
            find_visitor_data(r#"{"visitorData":"CgstWTIz"}"#).as_deref(),
            Some("CgstWTIz")
        );
        assert!(find_visitor_data("{}").is_none());
    }

    #[tokio::test]
    #[ignore = "сеть: живой YouTube"]
    async fn visionos_returns_hls_for_long_video() {
        let cfg = ToolsConfig::default();
        let p = YouTubePlayer::new(&cfg, String::new()).unwrap();
        let visitor = p.visitor_data(&p.client).await.expect("visitorData");
        // 88-минутный фильм: у IOS здесь только DASH на минуту, у visionOS — HLS.
        let info = video_info(
            &p.client,
            "GclsMoMb5ns",
            ClientProfile::VisionOs,
            Some(&visitor),
        )
        .await
        .unwrap();
        let Stream::Hls(master) = info.stream else {
            panic!("visionOS должен отдавать HLS");
        };
        let segments = audio_segments(&p.client, &master).await.unwrap();
        let total: u64 = segments.iter().map(|s| s.duration_ms).sum();
        assert!(total > 60 * 60 * 1000, "в плейлисте всего {total} мс");
        // Сегмент из середины ролика должен скачиваться и декодироваться.
        let middle = &segments[segments.len() / 2];
        let bytes = fetch_segment(&p.client, &middle.url).await.unwrap();
        let (rate, pcm) = decode_adts(&bytes).unwrap();
        assert!(
            rate > 0 && !pcm.is_empty(),
            "середина ролика не декодируется"
        );
    }

    #[tokio::test]
    #[ignore = "сеть: живой YouTube"]
    async fn measures_live_dash_window() {
        let cfg = ToolsConfig::default();
        let p = YouTubePlayer::new(&cfg, String::new()).unwrap();
        // Длинный документальный фильм: HLS у него нет, а DASH сервер режет
        // после первого мегабайта — ровно то, из-за чего ролик обрывался.
        let info = video_info(&p.client, "GclsMoMb5ns", ClientProfile::Ios, None)
            .await
            .unwrap();
        let Stream::Dash(dash) = info.stream else {
            panic!("у длинного ролика ожидался DASH");
        };
        let window = dash_window(&p.client, &dash).await;
        assert!(window > 0, "окно не найдено при длине {}", dash.len);
        assert!(window < dash.len, "окно {window} на весь файл {}", dash.len);
        let limit = dash_limit_ms(&dash, info.duration_ms, window);
        assert!(limit > 0 && limit < info.duration_ms, "лимит {limit}");
    }

    #[tokio::test]
    #[ignore = "сеть: живой YouTube"]
    async fn stops_cleanly_at_dash_window() {
        let cfg = ToolsConfig::default();
        let p = YouTubePlayer::new(&cfg, String::new()).unwrap();
        let info = video_info(&p.client, "GclsMoMb5ns", ClientProfile::Ios, None)
            .await
            .unwrap();
        let Stream::Dash(dash) = info.stream else {
            panic!("у длинного ролика ожидался DASH");
        };
        let window = dash_window(&p.client, &dash).await;
        assert!(window > 0, "окно не найдено");
        let (tx, mut rx) = mpsc::channel::<(u32, Vec<i16>)>(64);
        let stop = Arc::new(AtomicBool::new(false));
        let position = Arc::new(AtomicU64::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let watch_failed = Arc::clone(&failed);
        let (rate, samples, result) = tokio::task::spawn_blocking(move || {
            // Приёмник обязан разбирать канал: иначе декодер встанет на send.
            let consumer = std::thread::spawn(move || {
                let mut rate = 0u32;
                let mut samples = 0usize;
                while let Some((r, chunk)) = rx.blocking_recv() {
                    rate = r;
                    samples += chunk.len();
                }
                (rate, samples)
            });
            let result = decode_dash(
                "", &dash.url, dash.len, 0, window, tx, &stop, &position, &failed, None,
            );
            let (rate, samples) = consumer.join().expect("приёмник");
            (rate, samples, result)
        })
        .await
        .unwrap();
        assert!(result.is_ok(), "обрыв окна не ошибка: {result:?}");
        assert!(!watch_failed.load(Ordering::Acquire), "поток помечен сбоем");
        assert!(rate > 0, "нет частоты дискретизации");
        assert!(samples > 44_100, "декодировано только {samples} сэмплов");
    }

    #[test]
    fn estimates_audio_inside_window() {
        let dash = DashAudio {
            url: String::new(),
            len: 100 * 1024 * 1024,
        };
        // 1 МиБ из 100 МиБ при часовом ролике — около 36 с звука.
        let limit = dash_limit_ms(&dash, 3_600_000, 1024 * 1024);
        assert!((30_000..45_000).contains(&limit), "{limit}");
        assert_eq!(human_limit(limit), "36 с");
        assert_eq!(human_limit(3_600_000), "60 мин");
        // Ограничения нет: файл отдаётся целиком.
        assert_eq!(dash_limit_ms(&dash, 3_600_000, 0), 0);
        assert_eq!(dash_limit_ms(&dash, 3_600_000, dash.len), 0);
        assert_eq!(dash_limit_ms(&dash, 0, 1024 * 1024), 0);
    }
}

//! petrovichd — независимый голосовой помощник для Яндекс Станций.

#[cfg(feature = "byedpi")]
mod byedpi;
mod daemon;
mod detector_worker;
mod ipc;
mod local_intent;
mod music;
#[cfg(feature = "spotify")]
mod netbridge;
mod routines;
#[cfg(feature = "spotify")]
mod spotify;
mod tts_cache;
mod turn;
mod wake_guard;
#[cfg(feature = "web-ui")]
mod webui;
#[cfg(feature = "youtube")]
mod youtube;

use std::path::PathBuf;
#[cfg(feature = "youtube")]
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use petrovich_core::config::{Config, DEFAULT_CONFIG};
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    version = petrovich_core::BUILD_VERSION,
    about = "Независимый голосовой помощник для Яндекс Станций"
)]
struct Args {
    /// Путь к config.toml
    #[arg(short, long, env = "PETROVICH_CONFIG", default_value = DEFAULT_CONFIG)]
    config: PathBuf,
    /// Проверить конфигурацию и файлы, не запуская аудио
    #[arg(long)]
    check_config: bool,
    /// Проверить YouTube без звука: найти, получить HLS и декодировать сегмент
    #[arg(long, value_name = "ЗАПРОС")]
    youtube_test: Option<String>,
    /// Проверить HTTPS-запрос через клиент и прокси YouTube
    #[arg(long, value_name = "URL")]
    http_test: Option<String>,
    /// Проиграть 10 секунд звука YouTube (диагностика ALSA)
    #[arg(long, value_name = "ЗАПРОС")]
    youtube_play: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let loaded = Config::load(&args.config).map_err(|e| anyhow::anyhow!("{e}"))?;
    if args.check_config {
        return daemon::check(&loaded);
    }
    if let Some(_q) = args.youtube_test {
        #[cfg(feature = "youtube")]
        {
            println!("{}", youtube::check(&loaded.config.tools, &_q).await?);
            return Ok(());
        }
        #[cfg(not(feature = "youtube"))]
        anyhow::bail!("сборка без поддержки YouTube (feature `youtube`)");
    }
    if let Some(_u) = args.http_test {
        #[cfg(feature = "youtube")]
        {
            println!("{}", youtube::http_check(&loaded.config.tools, &_u).await?);
            return Ok(());
        }
        #[cfg(not(feature = "youtube"))]
        anyhow::bail!("сборка без поддержки YouTube (feature `youtube`)");
    }
    if let Some(_q) = args.youtube_play {
        #[cfg(feature = "youtube")]
        {
            tracing_subscriber::fmt()
                .with_env_filter(env_filter("info"))
                .with_writer(std::io::stderr)
                .init();
            let p = youtube::YouTubePlayer::new(
                &loaded.config.tools,
                loaded.config.audio.playback_pcm.clone(),
            )?;
            println!("{}", p.play_impl(&_q).await?);
            tokio::time::sleep(Duration::from_secs(10)).await;
            p.stop_playback();
            return Ok(());
        }
        #[cfg(not(feature = "youtube"))]
        anyhow::bail!("сборка без поддержки YouTube (feature `youtube`)");
    }
    let filter = env_filter(&loaded.config.daemon.log_level);
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    daemon::run(loaded).await
}

/// Цели, которые шумят на каждом HLS-сегменте: Symphonia сообщает о
/// пропущенном ID3-теге в начале сегмента и оценивает длительность по
/// битрейту. Это норма, а не сбои, поэтому без явного `RUST_LOG` такие
/// сообщения скрыты. `RUST_LOG` по-прежнему главнее.
const QUIET_TARGETS: &str =
    "symphonia_core=error,symphonia_codec_aac=error,symphonia_format_isomp4=warn";

fn env_filter(base: &str) -> EnvFilter {
    if let Ok(custom) = std::env::var("RUST_LOG") {
        if let Ok(filter) = EnvFilter::try_new(&custom) {
            return filter;
        }
    }
    EnvFilter::try_new(format!("{base},{QUIET_TARGETS}")).unwrap_or_else(|_| EnvFilter::new("info"))
}

//! Обёртка музыкального backend для отложенного подключения Spotify Connect.

use std::sync::{Arc, Mutex};

use petrovich_core::ports::{MusicControl, MusicKind};

/// Музыкальный backend, который появляется позже. Spotify поднимается в фоне:
/// прокси может стартовать медленнее демона. До готовности инструмент `music`
/// остаётся в списке и отвечает причиной, а не исчезает.
#[cfg_attr(not(feature = "spotify"), allow(dead_code))]
pub struct DeferredMusic {
    inner: Mutex<MusicSlot>,
    hint: &'static str,
}

#[derive(Default)]
struct MusicSlot {
    backend: Option<Arc<dyn MusicControl>>,
    duck_depth: u32,
}

impl DeferredMusic {
    #[cfg_attr(not(feature = "spotify"), allow(dead_code))]
    pub fn new(hint: &'static str) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::default(),
            hint,
        })
    }

    /// Подключает готовый backend. Если ассистент уже говорил и музыка была
    /// приглушена, приглушение переносится на новый backend.
    #[cfg_attr(not(feature = "spotify"), allow(dead_code))]
    pub fn install(&self, music: Arc<dyn MusicControl>) {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let previous = slot.backend.replace(music.clone());
        for _ in 0..slot.duck_depth {
            if let Some(previous) = &previous {
                previous.unduck();
            }
            music.duck();
        }
    }

    fn backend(&self) -> Option<Arc<dyn MusicControl>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .backend
            .clone()
    }

    fn not_ready(&self) -> petrovich_core::Error {
        petrovich_core::Error::External(self.hint.to_owned())
    }

    fn call<T>(
        &self,
        f: impl FnOnce(&dyn MusicControl) -> petrovich_core::Result<T>,
    ) -> petrovich_core::Result<T> {
        match self.backend() {
            Some(music) => f(music.as_ref()),
            None => Err(self.not_ready()),
        }
    }
}

#[async_trait::async_trait]
impl MusicControl for DeferredMusic {
    fn play(&self) -> petrovich_core::Result<()> {
        self.call(|m| m.play())
    }

    fn play_query(&self, query: &str) -> petrovich_core::Result<()> {
        self.call(|m| m.play_query(query))
    }

    async fn play_search(&self, query: &str) -> petrovich_core::Result<String> {
        match self.backend() {
            Some(music) => music.play_search(query).await,
            None => Err(self.not_ready()),
        }
    }

    async fn play_search_kind(
        &self,
        query: &str,
        kind: MusicKind,
    ) -> petrovich_core::Result<String> {
        match self.backend() {
            Some(music) => music.play_search_kind(query, kind).await,
            None => Err(self.not_ready()),
        }
    }

    async fn search_music(&self, query: &str, kind: MusicKind) -> petrovich_core::Result<String> {
        match self.backend() {
            Some(music) => music.search_music(query, kind).await,
            None => Err(self.not_ready()),
        }
    }

    async fn liked(&self) -> petrovich_core::Result<String> {
        match self.backend() {
            Some(music) => music.liked().await,
            None => Err(self.not_ready()),
        }
    }

    fn pause(&self) -> petrovich_core::Result<()> {
        self.call(|m| m.pause())
    }

    fn resume(&self) -> petrovich_core::Result<()> {
        self.call(|m| m.resume())
    }

    async fn resume_checked(&self) -> petrovich_core::Result<()> {
        match self.backend() {
            Some(music) => music.resume_checked().await,
            None => Err(self.not_ready()),
        }
    }

    fn next(&self) -> petrovich_core::Result<()> {
        self.call(|m| m.next())
    }

    fn previous(&self) -> petrovich_core::Result<()> {
        self.call(|m| m.previous())
    }

    fn status(&self) -> petrovich_core::Result<String> {
        self.call(|m| m.status())
    }

    fn is_playing(&self) -> petrovich_core::Result<bool> {
        match self.backend() {
            Some(music) => music.is_playing(),
            None => Ok(false),
        }
    }

    fn seek_by(&self, delta_ms: i64) -> petrovich_core::Result<()> {
        self.call(|m| m.seek_by(delta_ms))
    }

    fn seek_to(&self, position_ms: u64) -> petrovich_core::Result<()> {
        self.call(|m| m.seek_to(position_ms))
    }

    async fn queue(&self, query: &str) -> petrovich_core::Result<String> {
        match self.backend() {
            Some(music) => music.queue(query).await,
            None => Err(self.not_ready()),
        }
    }

    fn sleep_timer(&self, minutes: u64) -> petrovich_core::Result<()> {
        self.call(|m| m.sleep_timer(minutes))
    }

    async fn resume_saved(&self) -> petrovich_core::Result<String> {
        match self.backend() {
            Some(music) => music.resume_saved().await,
            None => Err(self.not_ready()),
        }
    }

    fn duck(&self) {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        slot.duck_depth += 1;
        if let Some(music) = &slot.backend {
            music.duck();
        }
    }

    fn unduck(&self) {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if slot.duck_depth == 0 {
            return;
        }
        slot.duck_depth -= 1;
        if let Some(music) = &slot.backend {
            music.unduck();
        }
    }

    fn position(&self) -> petrovich_core::Result<Option<(u64, u64)>> {
        match self.backend() {
            Some(music) => music.position(),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[derive(Default)]
    struct FakeMusic {
        calls: std::sync::Mutex<Vec<String>>,
        ducks: AtomicU32,
    }

    #[async_trait::async_trait]
    impl MusicControl for FakeMusic {
        fn play(&self) -> petrovich_core::Result<()> {
            self.calls.lock().unwrap().push("play".into());
            Ok(())
        }
        async fn play_search(&self, query: &str) -> petrovich_core::Result<String> {
            self.calls.lock().unwrap().push(format!("search:{query}"));
            Ok(format!("Включаю: {query}"))
        }
        fn pause(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn resume(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn next(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn previous(&self) -> petrovich_core::Result<()> {
            Ok(())
        }
        fn status(&self) -> petrovich_core::Result<String> {
            Ok("готово".into())
        }
        fn duck(&self) {
            self.ducks.fetch_add(1, Ordering::Relaxed);
        }
        fn unduck(&self) {
            self.ducks.fetch_sub(1, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn deferred_music_reports_reason_then_delegates() {
        let slot = DeferredMusic::new("Spotify ещё подключается");
        let err = slot.play().unwrap_err().to_string();
        assert!(err.contains("подключается"), "{err}");
        assert!(slot.play_search("джаз").await.is_err());
        assert!(!slot.is_playing().unwrap());
        assert_eq!(slot.position().unwrap(), None);

        slot.duck();
        let fake = Arc::new(FakeMusic::default());
        slot.install(fake.clone());
        assert_eq!(fake.ducks.load(Ordering::Relaxed), 1);

        slot.play().unwrap();
        assert_eq!(slot.play_search("джаз").await.unwrap(), "Включаю: джаз");
        assert_eq!(
            fake.calls.lock().unwrap().as_slice(),
            ["play", "search:джаз"]
        );

        slot.unduck();
        slot.unduck();
        assert_eq!(fake.ducks.load(Ordering::Relaxed), 0);
        assert_eq!(slot.status().unwrap(), "готово");
    }
}

//! Таймеры и будильники: независимые задачи, переживающие разговор и
//! перезапуск демона.
//!
//! Время хранится в UNIX-секундах, а не в `Instant`: после перезапуска
//! `Instant` обнуляется. Состояние пишется атомарно в `state_dir`, права
//! 0600. Будильники умеют повторяться по дням недели, звонить до отключения
//! и откладываться.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Local, TimeZone};
use petrovich_core::config::AlarmConfig;
use petrovich_core::events::{AlarmEvent, TimerEvent, UiEvent};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::time::Instant;

/// Максимальный шаг сна таймеров/будильников: при скачке системного времени
/// после синхронизации NTP (например, 1970 → 2026) задача пересчитает остаток
/// не позже чем через 30 секунд.
const CLOCK_CHECK_STEP: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct TimerFired {
    pub id: u64,
    pub label: String,
}

#[derive(Clone, Debug)]
pub struct TimerInfo {
    pub id: u64,
    pub label: String,
    pub remaining_s: u64,
}

struct Entry {
    label: String,
    deadline: SystemTime,
    cancel: oneshot::Sender<()>,
}

#[derive(Clone)]
pub struct TimerManager {
    inner: Arc<Mutex<HashMap<u64, Entry>>>,
    next: Arc<AtomicU64>,
    ui: mpsc::UnboundedSender<UiEvent>,
    announce: mpsc::Sender<TimerFired>,
    state: Option<PathBuf>,
    persist_lock: Arc<Mutex<()>>,
}

#[derive(Serialize, Deserialize, Default)]
struct StoredTimers {
    #[serde(default = "state_version")]
    version: u32,
    #[serde(default)]
    timers: Vec<StoredTimer>,
}

#[derive(Serialize, Deserialize)]
struct StoredTimer {
    id: u64,
    label: String,
    deadline_unix: u64,
}

fn state_version() -> u32 {
    1
}

impl TimerManager {
    pub fn new(ui: mpsc::UnboundedSender<UiEvent>, announce: mpsc::Sender<TimerFired>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            next: Arc::new(AtomicU64::new(1)),
            ui,
            announce,
            state: None,
            persist_lock: Arc::default(),
        }
    }

    /// Включает сохранение на диск. `restore()` вызывается демоном после
    /// создания каналов.
    pub fn with_state(mut self, path: impl Into<PathBuf>) -> Self {
        self.state = Some(path.into());
        self
    }

    async fn persist(&self) {
        let Some(path) = self.state.clone() else {
            return;
        };
        let timers = self.clone();
        // Запись завершается даже если диалог, который создал таймер, отменён.
        let _ = tokio::spawn(async move {
            let _guard = timers.persist_lock.lock().await;
            let stored = timers
                .inner
                .lock()
                .await
                .iter()
                .map(|(id, entry)| StoredTimer {
                    id: *id,
                    label: entry.label.clone(),
                    deadline_unix: entry
                        .deadline
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                })
                .collect();
            if let Err(e) = write_state_async(
                &path,
                StoredTimers {
                    version: 1,
                    timers: stored,
                },
            )
            .await
            {
                tracing::warn!("таймеры: сохранить {}: {e:#}", path.display());
            }
        })
        .await;
    }

    /// Восстанавливает таймеры после перезапуска. Просроченные срабатывают
    /// сразу, как только демон готов принимать уведомления.
    pub async fn restore(&self) {
        let Some(path) = &self.state else {
            return;
        };
        let text = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                tracing::warn!("таймеры: чтение {}: {e}", path.display());
                return;
            }
        };
        let stored: StoredTimers = match serde_json::from_slice(&text) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("таймеры: разбор {}: {e}", path.display());
                return;
            }
        };
        let mut map = self.inner.lock().await;
        for t in stored.timers {
            let Some(deadline) = UNIX_EPOCH.checked_add(Duration::from_secs(t.deadline_unix))
            else {
                continue;
            };
            self.next
                .fetch_max(t.id.saturating_add(1), Ordering::Relaxed);
            self.arm(&mut map, t.id, t.label, deadline);
        }
        tracing::info!("таймеры восстановлены: {} в работе", map.len());
    }

    fn arm(&self, map: &mut HashMap<u64, Entry>, id: u64, label: String, deadline: SystemTime) {
        let remaining = deadline
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        let now = Instant::now();
        let Some(end) = now.checked_add(remaining) else {
            tracing::warn!("таймер {id}: слишком большой срок");
            return;
        };
        let (cancel, mut cancelled) = oneshot::channel();
        map.insert(
            id,
            Entry {
                label: label.clone(),
                deadline,
                cancel,
            },
        );
        let _ = self.ui.send(UiEvent::Timer(TimerEvent::Started {
            id,
            deadline: end.into_std(),
            label,
        }));

        let timers = self.clone();
        tokio::spawn(async move {
            loop {
                let wait = deadline
                    .duration_since(SystemTime::now())
                    .unwrap_or_default();
                if wait.is_zero() {
                    break;
                }
                let step = wait.min(CLOCK_CHECK_STEP);
                tokio::select! {
                    biased;
                    _ = &mut cancelled => return,
                    _ = tokio::time::sleep(step) => {}
                }
            }
            let entry = {
                let mut entries = timers.inner.lock().await;
                // Старый обработчик мог уже проснуться перед переносом срока.
                if cancelled.try_recv().is_ok() {
                    return;
                }
                entries.remove(&id)
            };
            let Some(entry) = entry else { return };
            let _ = timers.ui.send(UiEvent::Timer(TimerEvent::Fired {
                id,
                label: entry.label.clone(),
            }));
            let ((), _) = tokio::join!(
                timers.persist(),
                timers.announce.send(TimerFired {
                    id,
                    label: entry.label
                }),
            );
        });
    }

    pub async fn add(&self, seconds: u64, label: String) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let deadline = SystemTime::now() + Duration::from_secs(seconds.max(1));
        {
            let mut map = self.inner.lock().await;
            self.arm(&mut map, id, label, deadline);
        }
        self.persist().await;
        id
    }

    pub async fn cancel(&self, id: u64) -> bool {
        let mut map = self.inner.lock().await;
        if let Some(entry) = map.remove(&id) {
            let _ = entry.cancel.send(());
            let _ = self.ui.send(UiEvent::Timer(TimerEvent::Cancelled { id }));
            drop(map);
            self.persist().await;
            true
        } else {
            false
        }
    }

    /// Меняет срок под тем же ID, сохраняя подпись и запись на экране.
    pub async fn reschedule(&self, id: u64, seconds: u64) -> bool {
        if !(1..=86400).contains(&seconds) {
            return false;
        }
        {
            let mut map = self.inner.lock().await;
            let Some(entry) = map.remove(&id) else {
                return false;
            };
            let _ = entry.cancel.send(());
            self.arm(
                &mut map,
                id,
                entry.label,
                SystemTime::now() + Duration::from_secs(seconds),
            );
        }
        self.persist().await;
        true
    }

    pub async fn list(&self) -> Vec<TimerInfo> {
        let now = SystemTime::now();
        let map = self.inner.lock().await;
        let mut out: Vec<TimerInfo> = map
            .iter()
            .map(|(id, e)| TimerInfo {
                id: *id,
                label: e.label.clone(),
                remaining_s: e.deadline.duration_since(now).unwrap_or_default().as_secs(),
            })
            .collect();
        out.sort_by_key(|t| t.remaining_s);
        out
    }

    pub async fn count(&self) -> usize {
        self.inner.lock().await.len()
    }
}

#[derive(Clone, Debug)]
pub struct AlarmFired {
    pub id: u64,
    pub hour: u32,
    pub minute: u32,
    active: Arc<AtomicBool>,
}

impl AlarmFired {
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Отбрасывает уже поставленные в очередь повторы звонка.
    pub fn silence(&self) {
        self.active.store(false, Ordering::Release);
    }
}

#[derive(Clone, Debug)]
pub struct AlarmInfo {
    pub id: u64,
    pub label: String,
    pub hour: u32,
    pub minute: u32,
    pub remaining_s: u64,
    /// Дни недели 1..7 (пн..вс); пусто — разовый.
    pub repeat: Vec<u32>,
    pub ringing: bool,
}

struct AlarmEntry {
    label: String,
    hour: u32,
    minute: u32,
    /// 1..7, пн..вс; пусто — разовый.
    repeat: Vec<u32>,
    deadline: SystemTime,
    cancel: Option<oneshot::Sender<()>>,
    ringing: Option<AlarmFired>,
}

/// Будильники на конкретное местное время с повтором по дням недели.
#[derive(Clone)]
pub struct AlarmManager {
    inner: Arc<Mutex<HashMap<u64, AlarmEntry>>>,
    next: Arc<AtomicU64>,
    ui: mpsc::UnboundedSender<UiEvent>,
    announce: mpsc::Sender<AlarmFired>,
    cfg: AlarmConfig,
    state: Option<PathBuf>,
    persist_lock: Arc<Mutex<()>>,
}

#[derive(Serialize, Deserialize, Default)]
struct StoredAlarms {
    #[serde(default = "state_version")]
    version: u32,
    #[serde(default)]
    alarms: Vec<StoredAlarm>,
}

#[derive(Serialize, Deserialize)]
struct StoredAlarm {
    id: u64,
    label: String,
    hour: u32,
    minute: u32,
    #[serde(default)]
    repeat: Vec<u32>,
    deadline_unix: u64,
}

impl AlarmManager {
    pub fn new(ui: mpsc::UnboundedSender<UiEvent>, announce: mpsc::Sender<AlarmFired>) -> Self {
        Self::with_config(AlarmConfig::default(), None, ui, announce)
    }

    pub fn with_config(
        cfg: AlarmConfig,
        state: Option<PathBuf>,
        ui: mpsc::UnboundedSender<UiEvent>,
        announce: mpsc::Sender<AlarmFired>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            next: Arc::new(AtomicU64::new(1)),
            ui,
            announce,
            cfg,
            state,
            persist_lock: Arc::default(),
        }
    }

    pub fn snooze_minutes(&self) -> u64 {
        self.cfg.snooze_min.max(1)
    }

    async fn persist(&self) {
        let Some(path) = self.state.clone() else {
            return;
        };
        let alarms = self.clone();
        let _ = tokio::spawn(async move {
            let _guard = alarms.persist_lock.lock().await;
            let stored = alarms
                .inner
                .lock()
                .await
                .iter()
                .map(|(id, alarm)| StoredAlarm {
                    id: *id,
                    label: alarm.label.clone(),
                    hour: alarm.hour,
                    minute: alarm.minute,
                    repeat: alarm.repeat.clone(),
                    deadline_unix: alarm
                        .deadline
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                })
                .collect();
            if let Err(e) = write_state_async(
                &path,
                StoredAlarms {
                    version: 1,
                    alarms: stored,
                },
            )
            .await
            {
                tracing::warn!("будильники: сохранить {}: {e:#}", path.display());
            }
        })
        .await;
    }

    /// Восстанавливает будильники и досрочно срабатывает просроченные.
    pub async fn restore(&self) {
        let Some(path) = &self.state else {
            return;
        };
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                tracing::warn!("будильники: чтение {}: {e}", path.display());
                return;
            }
        };
        let stored: StoredAlarms = match serde_json::from_slice(&bytes) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("будильники: разбор {}: {e}", path.display());
                return;
            }
        };
        let mut map = self.inner.lock().await;
        for a in stored.alarms {
            let Some(deadline) = UNIX_EPOCH.checked_add(Duration::from_secs(a.deadline_unix))
            else {
                continue;
            };
            self.next
                .fetch_max(a.id.saturating_add(1), Ordering::Relaxed);
            let mut entry = AlarmEntry {
                label: a.label,
                hour: a.hour,
                minute: a.minute,
                repeat: a.repeat,
                deadline,
                cancel: None,
                ringing: None,
            };
            self.arm(a.id, &mut entry);
            map.insert(a.id, entry);
        }
        tracing::info!("будильники восстановлены: {}", map.len());
    }

    /// Ставит будильник. `seconds` — до ближайшего срабатывания, `repeat` —
    /// дни недели 1..7 для повторов.
    #[cfg(test)]
    pub async fn add(
        &self,
        seconds: u64,
        hour: u32,
        minute: u32,
        label: String,
        repeat: Vec<u32>,
    ) -> u64 {
        let deadline = SystemTime::now() + Duration::from_secs(seconds.max(1));
        self.add_at(deadline, hour, minute, label, normalize_weekdays(repeat))
            .await
    }

    pub async fn schedule(&self, hour: u32, minute: u32, label: String, repeat: Vec<u32>) -> u64 {
        let repeat = normalize_weekdays(repeat);
        let deadline = next_weekday_deadline(Local::now(), hour, minute, &repeat);
        self.add_at(deadline, hour, minute, label, repeat).await
    }

    async fn add_at(
        &self,
        deadline: SystemTime,
        hour: u32,
        minute: u32,
        label: String,
        repeat: Vec<u32>,
    ) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        {
            let mut map = self.inner.lock().await;
            let mut entry = AlarmEntry {
                label: label.clone(),
                hour,
                minute,
                repeat,
                deadline,
                cancel: None,
                ringing: None,
            };
            self.arm(id, &mut entry);
            map.insert(id, entry);
            let _ = self.ui.send(UiEvent::Alarm(AlarmEvent::Started {
                id,
                hour,
                minute,
                label,
            }));
        }
        self.persist().await;
        id
    }

    fn arm(&self, id: u64, entry: &mut AlarmEntry) {
        let (cancel, mut cancelled) = oneshot::channel();
        entry.cancel = Some(cancel);
        let alarms = self.clone();
        let mut deadline = entry.deadline;
        tokio::spawn(async move {
            loop {
                loop {
                    let wait = deadline
                        .duration_since(SystemTime::now())
                        .unwrap_or_default();
                    if wait.is_zero() {
                        break;
                    }
                    let step = wait.min(CLOCK_CHECK_STEP);
                    tokio::select! {
                        biased;
                        _ = &mut cancelled => return,
                        _ = tokio::time::sleep(step) => {}
                    }
                }
                let alarm = {
                    let mut map = alarms.inner.lock().await;
                    if cancelled.try_recv() != Err(oneshot::error::TryRecvError::Empty) {
                        return;
                    }
                    let Some(entry) = map.get_mut(&id) else {
                        return;
                    };
                    let alarm = AlarmFired {
                        id,
                        hour: entry.hour,
                        minute: entry.minute,
                        active: Arc::new(AtomicBool::new(true)),
                    };
                    entry.ringing = Some(alarm.clone());
                    let _ = alarms.ui.send(UiEvent::Alarm(AlarmEvent::Fired {
                        id,
                        label: entry.label.clone(),
                    }));
                    alarm
                };
                let limit = async {
                    if alarms.cfg.max_ring_s == 0 {
                        std::future::pending().await
                    } else {
                        tokio::time::sleep(Duration::from_secs(alarms.cfg.max_ring_s)).await
                    }
                };
                let repeat = async {
                    let mut cadence =
                        tokio::time::interval(Duration::from_secs(alarms.cfg.repeat_s.max(1)));
                    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    while alarm.is_active() {
                        cadence.tick().await;
                        if alarms.announce.send(alarm.clone()).await.is_err() {
                            break;
                        }
                    }
                };
                tokio::select! {
                    biased;
                    _ = &mut cancelled => return,
                    _ = limit => {},
                    _ = repeat => {},
                }
                let next = {
                    let mut map = alarms.inner.lock().await;
                    if cancelled.try_recv() != Err(oneshot::error::TryRecvError::Empty) {
                        return;
                    }
                    let Some(entry) = map.get_mut(&id) else {
                        return;
                    };
                    // Кнопка могла погасить звонок. Она отдельно подтвердит
                    // отключение через dismiss, сохранив повтор по дням.
                    if !alarm.is_active() {
                        return;
                    }
                    alarm.silence();
                    entry.ringing = None;
                    if entry.repeat.is_empty() {
                        map.remove(&id);
                        None
                    } else {
                        entry.deadline = next_weekday_deadline(
                            Local::now(),
                            entry.hour,
                            entry.minute,
                            &entry.repeat,
                        );
                        Some(entry.deadline)
                    }
                };
                alarms.persist().await;
                let Some(next) = next else { return };
                deadline = next;
            }
        });
    }

    pub async fn cancel(&self, id: u64) -> bool {
        {
            let mut map = self.inner.lock().await;
            let Some(mut entry) = map.remove(&id) else {
                return false;
            };
            entry.disarm();
        }
        self.persist().await;
        true
    }

    /// Откладывает звонящий будильник на `minutes` минут.
    pub async fn snooze(&self, id: u64, minutes: u64) -> bool {
        let Some(deadline) =
            SystemTime::now().checked_add(Duration::from_secs(minutes.max(1).saturating_mul(60)))
        else {
            return false;
        };
        {
            let mut map = self.inner.lock().await;
            let Some(entry) = map.get_mut(&id) else {
                return false;
            };
            entry.disarm();
            entry.deadline = deadline;
            self.arm(id, entry);
        }
        self.persist().await;
        true
    }

    /// Отключает звонящий будильник, сохраняя будущие повторы.
    pub async fn dismiss(&self, id: u64) -> bool {
        {
            let mut map = self.inner.lock().await;
            let Some(entry) = map.get_mut(&id) else {
                return false;
            };
            entry.disarm();
            if entry.repeat.is_empty() {
                map.remove(&id);
            } else {
                entry.deadline =
                    next_weekday_deadline(Local::now(), entry.hour, entry.minute, &entry.repeat);
                self.arm(id, entry);
            }
        }
        self.persist().await;
        true
    }

    pub async fn list(&self) -> Vec<AlarmInfo> {
        let now = SystemTime::now();
        let map = self.inner.lock().await;
        let mut out: Vec<AlarmInfo> = map
            .iter()
            .map(|(id, e)| AlarmInfo {
                id: *id,
                label: e.label.clone(),
                hour: e.hour,
                minute: e.minute,
                remaining_s: e.deadline.duration_since(now).unwrap_or_default().as_secs(),
                repeat: e.repeat.clone(),
                ringing: e.ringing.as_ref().is_some_and(AlarmFired::is_active),
            })
            .collect();
        out.sort_by_key(|a| a.remaining_s);
        out
    }

    pub async fn count(&self) -> usize {
        self.inner.lock().await.len()
    }
}

impl AlarmEntry {
    fn disarm(&mut self) {
        if let Some(alarm) = self.ringing.take() {
            alarm.silence();
        }
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }
}

fn normalize_weekdays(mut days: Vec<u32>) -> Vec<u32> {
    days.retain(|d| (1..=7).contains(d));
    days.sort_unstable();
    days.dedup();
    days
}

/// Ближайшее выбранное время. Если сегодня день уже прошёл — следующий.
fn next_weekday_deadline<Tz: TimeZone>(
    now: DateTime<Tz>,
    hour: u32,
    minute: u32,
    repeat: &[u32],
) -> SystemTime {
    let timezone = now.timezone();
    // Две недели покрывают в том числе пропущенное из-за перевода часов время.
    for add in 0..=14 {
        let date = now.date_naive() + ChronoDuration::days(add);
        let weekday = date.weekday().number_from_monday();
        if !repeat.is_empty() && !repeat.contains(&weekday) {
            continue;
        }
        let Some(naive) = date.and_hms_opt(hour.min(23), minute.min(59), 0) else {
            continue;
        };
        let slot = timezone.from_local_datetime(&naive);
        if let Some(dt) = slot
            .clone()
            .earliest()
            .filter(|dt| *dt > now)
            .or_else(|| slot.latest().filter(|dt| *dt > now))
        {
            return SystemTime::from(dt);
        }
    }
    // Запасной вариант: через сутки.
    SystemTime::now() + Duration::from_secs(86_400)
}

/// Сохраняет состояние, не блокируя async-рантайм: `sync_all` на слабой
/// флеш-памяти занимает десятки миллисекунд и иначе останавливает обработку
/// звука и таймеров.
async fn write_state_async<T>(path: &Path, value: T) -> Result<()>
where
    T: Serialize + Send + 'static,
{
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || write_state(&path, &value))
        .await
        .context("сохранение состояния: задача")?
}

fn write_state<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    petrovich_core::jsonfile::write_atomic(path, value)?;
    Ok(())
}

/// Разбирает дни недели из аргумента инструмента: числа 1..7, «daily»,
/// «будни», «выходные» или русские названия.
pub fn parse_weekdays(values: &[String]) -> Vec<u32> {
    let mut out = Vec::new();
    for v in values {
        let v = v.trim().to_lowercase();
        match v.as_str() {
            "daily" | "каждый день" | "ежедневно" => out.extend(1..=7),
            "weekdays" | "будни" | "по будням" => out.extend(1..=5),
            "weekend" | "выходные" | "по выходным" => out.extend([6, 7]),
            _ => {
                if let Ok(n) = v.parse::<u32>() {
                    if (1..=7).contains(&n) {
                        out.push(n);
                    }
                } else {
                    let day = match v.as_str() {
                        "пн" | "понедельник" | "mon" | "monday" => Some(1),
                        "вт" | "вторник" | "tue" | "tuesday" => Some(2),
                        "ср" | "среда" | "wed" | "wednesday" => Some(3),
                        "чт" | "четверг" | "thu" | "thursday" => Some(4),
                        "пт" | "пятница" | "fri" | "friday" => Some(5),
                        "сб" | "суббота" | "sat" | "saturday" => Some(6),
                        "вс" | "воскресенье" | "sun" | "sunday" => Some(7),
                        _ => None,
                    };
                    if let Some(d) = day {
                        out.push(d);
                    }
                }
            }
        }
    }
    normalize_weekdays(out)
}

/// Русские названия дней для ответа ассистента.
pub fn weekdays_label(days: &[u32]) -> String {
    if days.is_empty() {
        return "один раз".into();
    }
    if days.len() == 7 {
        return "каждый день".into();
    }
    if days == [1, 2, 3, 4, 5] {
        return "по будням".into();
    }
    if days == [6, 7] {
        return "по выходным".into();
    }
    let names = ["пн", "вт", "ср", "чт", "пт", "сб", "вс"];
    days.iter()
        .filter_map(|d| names.get((*d).saturating_sub(1) as usize))
        .copied()
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rescheduled_timer_owns_the_new_deadline() {
        let (ui, _) = mpsc::unbounded_channel();
        let (ann, mut rx) = mpsc::channel(4);
        let m = TimerManager::new(ui, ann);
        let id = m.add(1, "чай".into()).await;
        assert!(m.reschedule(id, 60).await);
        assert!(!m.reschedule(id, 0).await);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(rx.try_recv().is_err());
        assert_eq!(m.list().await[0].label, "чай");
        assert!(m.cancel(id).await);
        assert!(!m.reschedule(id, 5).await);
    }
    #[tokio::test]
    async fn alarm_fires_and_notifies() {
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let (ann_tx, mut ann_rx) = mpsc::channel(4);
        let m = AlarmManager::new(ui_tx, ann_tx);
        let id = m.add(1, 7, 30, "подъём".into(), vec![]).await;
        let fired = tokio::time::timeout(Duration::from_secs(3), ann_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fired.id, id);
        assert_eq!(fired.hour, 7);
        assert_eq!(fired.minute, 30);
        let _ = ui_rx.recv().await;
        assert!(matches!(
            ui_rx.recv().await,
            Some(UiEvent::Alarm(AlarmEvent::Fired { .. }))
        ));
        assert_eq!(m.count().await, 1, "будильник звонит до отключения");
        let repeated = tokio::time::timeout(Duration::from_secs(5), ann_rx.recv())
            .await
            .expect("будильник должен повторно подать сигнал")
            .unwrap();
        assert_eq!(repeated.id, id);
        assert!(repeated.is_active());
        assert!(m.dismiss(id).await);
        assert!(!fired.is_active());
        assert!(!repeated.is_active());
        assert_eq!(m.count().await, 0);
    }

    #[tokio::test]
    async fn alarm_snooze_and_dismiss() {
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let (ann_tx, _ann_rx) = mpsc::channel(4);
        let m = AlarmManager::new(ui_tx, ann_tx);
        let id = m.add(1, 7, 30, "x".into(), vec![1, 2, 3]).await;
        assert!(m.snooze(id, 1).await);
        assert!(m.dismiss(id).await);
        assert!(m.cancel(id).await);
        assert!(!m.cancel(id).await);
    }

    #[tokio::test]
    async fn timers_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("timers.json");
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let (ann_tx, mut ann_rx) = mpsc::channel(4);
        let m = TimerManager::new(ui_tx, ann_tx).with_state(&path);
        m.add(60, "чай".into()).await;
        assert!(path.exists());
        drop(m);

        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let (ann_tx, _ann_rx) = mpsc::channel(4);
        let m = TimerManager::new(ui_tx, ann_tx).with_state(&path);
        m.restore().await;
        assert!(matches!(
            ui_rx.try_recv(),
            Ok(UiEvent::Timer(TimerEvent::Started { .. }))
        ));
        let list = m.list().await;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].label, "чай");
        assert!(list[0].remaining_s <= 60);
        let _ = &mut ann_rx;
    }

    #[tokio::test]
    async fn timers_fire_and_cancel() {
        let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
        let (ann_tx, mut ann_rx) = mpsc::channel(4);
        let m = TimerManager::new(ui_tx, ann_tx);
        let id = m.add(1, "чай".into()).await;
        let fired = tokio::time::timeout(Duration::from_secs(3), ann_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fired.id, id);
        let _ = ui_rx.recv().await;
        assert!(matches!(
            ui_rx.recv().await,
            Some(UiEvent::Timer(TimerEvent::Fired { .. }))
        ));
        assert_eq!(m.count().await, 0);

        let id = m.add(1, "x".into()).await;
        assert!(m.cancel(id).await);
        assert!(!m.cancel(id).await);
    }

    #[tokio::test]
    async fn lists_remaining() {
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let (ann_tx, _ann_rx) = mpsc::channel(4);
        let m = TimerManager::new(ui_tx, ann_tx);
        m.add(10, "a".into()).await;
        m.add(20, "b".into()).await;
        let l = m.list().await;
        assert_eq!(l.len(), 2);
        assert!(l[0].remaining_s <= 10);
        assert!(l[1].remaining_s > l[0].remaining_s);
    }

    #[test]
    fn weekday_parsing_and_label() {
        assert_eq!(parse_weekdays(&["daily".into()]), vec![1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(parse_weekdays(&["пн".into(), "5".into()]), vec![1, 5]);
        assert_eq!(weekdays_label(&[1, 2, 3, 4, 5]), "по будням");
        assert_eq!(weekdays_label(&[6, 7]), "по выходным");
        assert_eq!(weekdays_label(&[]), "один раз");
    }

    #[test]
    fn first_alarm_respects_selected_weekdays() {
        let now = chrono::Utc.with_ymd_and_hms(2026, 12, 3, 10, 0, 0).unwrap();
        let day = |day| {
            SystemTime::from(
                chrono::Utc
                    .with_ymd_and_hms(2026, 12, day, 7, 0, 0)
                    .unwrap(),
            )
        };
        assert_eq!(next_weekday_deadline(now, 7, 0, &[1, 2, 3, 4, 5]), day(4));
        assert_eq!(next_weekday_deadline(now, 7, 0, &[6, 7]), day(5));
        assert_eq!(next_weekday_deadline(now, 7, 0, &[4]), day(10));
        assert_eq!(next_weekday_deadline(now, 7, 0, &[]), day(4));
    }
}

use serde::{Deserialize, Serialize};

/// Состояние голосового конвейера. Используется индикацией и журналом.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceState {
    Idle,
    Listening,
    Thinking,
    Speaking,
    Error,
}

/// Эмоция ассистента: меняет только подсветку кольца.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Emotion {
    Happy,
    Sad,
    Surprised,
    Angry,
    Calm,
    Greeting,
    Neutral,
}

impl Emotion {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_lowercase().as_str() {
            "happy" | "радость" | "весело" => Some(Self::Happy),
            "sad" | "грусть" | "грустно" => Some(Self::Sad),
            "surprised" | "surprise" | "удивление" => Some(Self::Surprised),
            "angry" | "злость" | "сердито" => Some(Self::Angry),
            "calm" | "спокойно" => Some(Self::Calm),
            "greeting" | "приветствие" => Some(Self::Greeting),
            "neutral" | "нейтрально" => Some(Self::Neutral),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Happy => "happy",
            Self::Sad => "sad",
            Self::Surprised => "surprised",
            Self::Angry => "angry",
            Self::Calm => "calm",
            Self::Greeting => "greeting",
            Self::Neutral => "neutral",
        }
    }
}

impl VoiceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Listening => "listening",
            Self::Thinking => "thinking",
            Self::Speaking => "speaking",
            Self::Error => "error",
        }
    }
}

/// Кратковременное событие для экрана и светодиодов. В отличие от
/// [`VoiceState`] живёт ограниченное время и не меняет состояние автомата.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiNotice {
    /// Начали слушать после активации.
    Listening,
    /// Услышали конец фразы, готовим ответ.
    Heard,
    /// Ответ закончен.
    Done,
    /// Диалог остановлен пользователем.
    Stopped,
    /// История диалога очищена.
    Cleared,
    /// Ошибка конвейера.
    Error,
    /// Сработал таймер.
    Timer,
    /// Сработал будильник.
    Alarm,
    /// Ассистент показывает эмоцию.
    Emotion(Emotion),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiAlert {
    Timer,
    Alarm { hour: u32, minute: u32 },
}

/// События для светодиодов, часов и журнала. Аудио и сеть их не блокируют.
#[derive(Clone, Debug)]
pub enum UiEvent {
    Night(bool),
    /// В дуплексе состояние голоса показывает только кольцо.
    Live(bool),
    State(VoiceState),
    /// Кратковременное событие индикации.
    Notice(UiNotice),
    /// Уровень речи во время записи: 0..4 сегмента.
    InputLevel(u8),
    /// Таймер или будильник, который сейчас звучит.
    Alert(Option<UiAlert>),
    /// Пользователь изменил громкость (0..100).
    Volume(i32),
    /// Таймер запущен/сработал/отменён.
    Timer(TimerEvent),
    /// Будильник запущен/сработал.
    Alarm(AlarmEvent),
    /// Ассистент показывает эмоцию.
    Emotion(Emotion),
    /// Погода: температура и код WMO для индикатора.
    Weather {
        temp_c: f32,
        feels_like: Option<f32>,
        code: i64,
    },
    /// Воспроизведение медиа: состояние, позиция и длительность.
    Playback {
        playing: bool,
        title: String,
        position_s: u64,
        duration_s: u64,
    },
    /// Медиа остановлено.
    PlaybackStopped,
    /// Аппаратный мут микрофонов.
    Muted(bool),
    /// Цвет активного агента для подсветки кольца LED (None — стандартная палитра Петровича).
    AgentColor(Option<[u8; 3]>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AlarmEvent {
    Started {
        id: u64,
        hour: u32,
        minute: u32,
        label: String,
    },
    Fired {
        id: u64,
        label: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimerEvent {
    Started {
        id: u64,
        deadline: std::time::Instant,
        label: String,
    },
    Fired {
        id: u64,
        label: String,
    },
    Cancelled {
        id: u64,
    },
}

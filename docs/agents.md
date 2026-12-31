# Подключаемые агенты (Петрович 2.0)

Начиная с версии 2.0, **Петрович** разделён на **Ядро Станции** (аудио, VAD, аппаратные кнопки, LED, часы, общий реестр инструментов, планировщик, очередь уведомлений) и **Менеджер агентов** (`petrovich-agents`).

Классический Петрович остаётся встроенным агентом (`type = "builtin"`) по умолчанию — существующие конфигурации v2 продолжают работать без изменений.

## Поддерживаемые агенты

| `type` | Назначение | Голос | Инструменты Станции |
|---|---|---|---|
| `builtin` | Встроенный Петрович (`STT → LLM → TTS`) | STT + TTS | Напрямую + внешние MCP |
| `chatgpt_dot` | Прямой нативный клиент OpenAI Dot (без MCP Events для голоса) | STT/TTS + сигнализация `/voice/calls` (`/attach`, `/stop`) | Локальный fallback + MCP-сервер |
| `muse_gadget` | Meta Muse через протокол Muse Gadget SDK на Rust | Чат `/chat/stream` + команды гаджета | `link.register` (`station.*`) |
| `openai_live` | OpenAI GPT-Live (`api_key`, `codex`, `chatgpt_web`) | Нативный WebSocket PCM16 (24 кГц) | Нативный function calling + локальный fallback |
| `gemini_live` | Google Gemini Multimodal Live (**только API-ключ**) | Нативный WebSocket PCM16 (16 кГц → 24 кГц) | Нативные `functionDeclarations` |
| `hermes` | Nous Research Hermes Agent (LAN или облако) | STT + TTS | OpenAI tool calls + MCP |
| `openclaw` | OpenClaw Gateway (HTTP `/v1/chat/completions` и/или WebSocket) | STT + TTS | Tool calls + MCP |

Неиспользуемые и выключенные (`enabled = false`) агенты не инициализируются и не создают сетевых подключений.

## Пример конфигурации

```toml
[agents]
default = "petrovich"
voice_routing = true
proactive_notifications = true
max_background_tasks = 8

[agents.petrovich]
type = "builtin"
name = "Петрович"
aliases = ["петрович", "станция"]
color = "#36C98D"

[agents.muse]
type = "muse_gadget"
name = "Муся"
aliases = ["муся", "muse"]
color = "#628BFF"
voice = "native"
session_token_env = "MUSE_DEVICE_TOKEN"
device_id = "petrovich-mini2"
device_model_id = "petrovich-station-mini2"

[agents.dot]
type = "chatgpt_dot"
name = "Дот"
aliases = ["дот", "dot"]
color = "#FFFFFF"
dot_id = "owner~my_dot"
session_token_env = "CHATGPT_SESSION_TOKEN"
local_command_fallback = true

[agents.gpt]
type = "openai_live"
auth = "codex" # api_key | codex | chatgpt_web
name = "Джарвис"
aliases = ["джарвис", "gpt"]
color = "#A078FF"
model = "gpt-realtime"
voice = "alloy"
codex_auth_path = "/data/petrovich/codex-auth.json"

[agents.gemini]
type = "gemini_live"
auth = "api_key"
name = "Джемини"
aliases = ["джемини", "gemini"]
color = "#FFB340"
model = "models/gemini-2.5-flash-native-audio-preview-12-2025"
voice = "Aoede"
api_key_env = "GEMINI_API_KEY"
```

## Несколько агентов одновременно

- В каждый момент есть один **активный собеседник**, но **фоновые задачи** могут выполняться параллельно у разных агентов.
- Кольцо LED колонки подсвечивается HEX-цветом активного агента (`color = "#628BFF"` и т.д.).
- У каждого агента своя независимая история диалога.
- Когда фоновая задача завершается, результат автоматически поступает в общую очередь инициативных уведомлений и озвучивается, когда колонка переходит в `Idle`.

### Голосовое переключение и обращение

При `voice_routing = true`:

- «Переключись на Мусю» / «Позови Дота» — меняет активного агента и цвет кольца.
- «Муся, подбери варианты путешествия» — направляет запрос Мусе и делает её активной.
- «Спроси у Дота, какие сегодня встречи» — одноразовое обращение к Доту без смены текущего активного агента.

## Управление через CLI и веб-панель

```bash
petrovichctl agents list
petrovichctl agents use muse
petrovichctl ask --agent dot "Какие сегодня встречи?" --speak
petrovichctl agents task muse "Подбери три варианта путешествия на январь"
petrovichctl agents tasks
petrovichctl agents pair muse
petrovichctl agents history muse
petrovichctl agents clear muse
```

Встроенная веб-панель включает вкладку **«Агенты»** для переключения активного агента, запуска фоновых задач, просмотра статуса и справок по сопряжению.

## Особенности адаптеров

### Meta Muse (`muse_gadget`)
Использует протокол `meta/muse-gadget-sdk`: `https://api.muse.ai` (`/fetch_vms`, `/device_token/refresh`, `/vm/wake`) с проверкой `same_origin`, обнаружением профиля (`/api/gadget/me`), потоковым чатом (`/chat/stream`) и регистрацией разрешённых инструментов Станции как команд гаджета `station.<tool>`.

При сопряжении имя `MuseGadgetXXXXXX` видно в BLE-объявлении. Системное
имя Bluetooth и настройка разрешения сопряжения в BlueZ сохраняются.

### OpenAI Dot (`chatgpt_dot`)
Работает напрямую через внутренний протокол ChatGPT (`https://chatgpt.com/backend-api/tbo/{owner}~{dot}`): нативный обмен сообщениями, опрос асинхронных заданий и сигнализация голосовых звонков `/voice/calls` → `/attach` → `/stop`.

### OpenAI GPT-Live (`openai_live`)
Поддерживает три варианта входа:
- `auth = "api_key"` — официальный OpenAI Realtime WebSocket API (`wss://api.openai.com/v1/realtime`, GA-схема с автоматической совместимостью со старыми `gpt-4o-realtime`), нативное аудио PCM16 24 кГц, полный дуплекс (`semantic_vad`, серверное перебивание и `conversation.item.truncate`) и вызов инструментов Станции;
- `auth = "codex"` — загрузка OAuth-токена и `account_id` из `codex_auth_path` (`auth.json`) или `session_token_env` (также поддерживает полный дуплекс по WebSocket);
- `auth = "chatgpt_web"` — веб-сессия ChatGPT (`wingman`), декодер вложенных wire-событий и локальный fallback бытовых команд Станции (поочерёдный режим, если `ws_url` не задан).

При `auth = "api_key"` и `"codex"` (а также при явно указанном `ws_url`) работает
непрерывный полнодуплексный разговор: границы речи и перебивание определяет
сервер OpenAI, а шаги `schedule` с полем `say` озвучиваются голосом текущей сессии.

### Gemini Live (`gemini_live`)
Работает строго по API-ключу Google AI Studio (`auth = "api_key"`, поддерживается ротация `api_key_envs`). Использует WebSocket `BidiGenerateContent`: отправляет PCM16 16 кГц, получает PCM16 24 кГц и транскрипт, выполняет `toolCall` через единый реестр инструментов Станции.

В непрерывном разговоре начало и конец реплик определяет Gemini. При
включённом `dialog.barge_in` и работающем эхоподавлении микрофон передаёт
речь и во время ответа. Получив событие перебивания, Станция очищает очередь
воспроизведения. Долгие вызовы инструментов не останавливают обмен аудио.

Чувствительность и длительность пауз определяет сервер. Станция продлевает
сеанс по мере поступления расшифровки. Частичная расшифровка сама по себе
не останавливает звук. За 45 секунд без активности сеанс закрывается.

При вызове по имени или кнопкой один раз звучит сигнал `dialog.wake_chime`.
Он подтверждает активацию микрофона до подключения к серверу. Начинать
вопрос можно сразу. Таймер или будильник завершает разговор и звучит
локально даже при отключённых служебных сигналах.

Шаги `schedule` с полем `say` передают текст для озвучки в текущий разговор
с Gemini. После закрытия сессии запланированные действия продолжаются,
а оставшиеся комментарии к ним уже не произносятся.

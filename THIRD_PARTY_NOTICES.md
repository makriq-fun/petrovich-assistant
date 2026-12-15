# Сторонний код, данные и лицензии

Проект распространяется под **AGPL-3.0-only** (см. [LICENSE](LICENSE)).
Ниже перечислены компоненты, чьи идеи, сигнатуры, формат или данные
использованы. Файлы, загружаемые с колонки во время работы (проприетарные
библиотеки Яндекса), в репозиторий не входят и не распространяются.

## Pulsar

- Источник: <https://github.com/Morvex885/pulsar>
- Ревизия: `1a45067e30f9f9081252a65f87242e2a5659d25a` (2026-11-15)
- Лицензия: AGPL-3.0-only
- Авторство: © Morvex885 и участники Pulsar
- Что использовано:
  - схема загрузки `libasound` через `dlopen` и обхода версионированных
    символов (`crates/petrovich-audio/src/alsa.rs`);
  - восстановленные сигнатуры C API VQE и порядок загрузки зависимостей
    прошивки (`crates/petrovich-audio/src/vqe.rs`);
  - сигнатуры C API command spotter (`spotter_*`) и порядок загрузки
    зависимостей прошивки (`crates/petrovich-audio/src/spotter.rs`);
  - таблица аппаратных параметров Мини 2, имена sysfs-светодиодов и часов,
    GPIO мута, evdev-кнопки (`crates/petrovich-core/src/profile.rs`,
    `crates/petrovich-hw/**`);
  - сведения о каналах VQE и смысле выходов из `docs/hardware.md`.
- Изменения: код сокращён до задач petrovichd, удалены спотеры, ESPHome,
  Sendspin и Zigbee; добавлены собственный голосовой автомат, VAD, NLMS,
  провайдеры и установщик. Полный текст изменений — история этого
  репозитория.
- Проект Pulsar не связан с Яндексом; его авторы не отвечают за этот форк.

## station-wakeword

- Источник: <https://github.com/tangenx/station-wakeword>
- Ревизия, с которой сверялась совместимость: `286a1ca8aa6db9f0ca3407bf3d7dc2b18104c1eb`
- Файл лицензии в upstream отсутствует. **Исходный код не копировался.**
  Rust-реализация написана заново по открытой реализации openWakeWord;
  совместимость ограничена форматом JSON-модели и проверена численно на
  эталонной реализации.
- `assets/oww.bin` получен из этой экосистемы как контейнер весов
  feature-backbone; см. раздел openWakeWord.

## openWakeWord и Google speech embedding

- Источник: <https://github.com/dscripka/openWakeWord>
- Лицензия кода: Apache-2.0; веса Google speech_embedding — Apache-2.0.
- Feature-backbone (мел-фильтры и веса эмбеддингов) восходит к
  Google `speech_embedding`, опубликованному под Apache-2.0.
- В репозитории: `assets/oww.bin` (мел-фильтры + веса эмбеддингов) и
  независимая Rust-реализация мел-фронтенда/свёрточной сети.
- **Не включены** сторонние предобученные wake-word модели openWakeWord
  (alexa, hey_jarvis и др.): они распространяются под CC BY-NC-SA 4.0, что
  несовместимо с AGPL и коммерческим использованием. В репозитории есть
  только собственная голова «Петрович» (см. ниже).
- Если вы загружаете такие модели отдельно, ответственность за соблюдение
  CC BY-NC-SA 4.0 лежит на вас.

## Open Station Assistant

- Источник: <https://github.com/WhiteJ-f/open-station-assistant>
- Лицензия: MIT.
- Использовано как пример автономного помощника и локального «Jarvis»;
  исходный код не копировался. Архитектура petrovichd самостоятельная.

## Модель активации «Петрович»

- Файл: `assets/wakeword/petrovich.tflite`.
- Формат: openWakeWord-голова, вход `[1, 16, 96]` float32, выход score.
- С версии 0.3.23 голова обучена для проекта с нуля на синтезированных
  обращениях с шумом и реверберацией. Веса извлечения признаков в `assets/oww.bin` не менялись.
- Других моделей активации в репозитории нет.

## Модели голоса Piper

- Источник: <https://huggingface.co/rhasspy/piper-voices>
- В репозитории нет голосовых моделей и синтезированных записей.
- Если вы используете Piper для обучения, проверьте лицензию конкретного
  голоса; она может отличаться от лицензии кода.

## Встроенный аудиофронтенд

`third_party/tensorflow/.../microfrontend` — исходники TensorFlow Lite
Microfrontend, © The TensorFlow Authors, лицензия Apache-2.0. Файлы
`third_party/kissfft` — KISS FFT, © Mark Borgerding, лицензия BSD-3-Clause.
Исходники используются только для вычисления признаков необязательного
microWakeWord-бэкенда и не содержат моделей. Тексты лицензий — в `third_party/*/LICENSE*` и
`third_party/tensorflow/LICENSE`.

## Rust-крейты

Зависимости зафиксированы в `Cargo.lock`. Основные:

| Крейт | Лицензия |
|---|---|
| tokio, tokio-util, bytes, futures-util | MIT |
| reqwest | MIT/Apache-2.0 |
| rustls, tokio-rustls, ring | Apache-2.0/ISC/MIT |
| serde, serde_json | MIT/Apache-2.0 |
| clap | MIT/Apache-2.0 |
| chrono | MIT/Apache-2.0 |
| anyhow, thiserror | MIT/Apache-2.0 |
| libloading | ISC |
| toml | MIT/Apache-2.0 |
| tracing, tracing-subscriber | MIT |
| url | MIT/Apache-2.0 |
| symphonia, symphonia-format-isomp4 | MPL-2.0 |
| libc | MIT/Apache-2.0 |

Полные тексты лицензий — в пакетах crates.io и `Cargo.lock`; при
распространении бинарников сохраняйте уведомления, требуемые лицензиями.

## Данные и API

- Open-Meteo — погодные данные, условия использования на сайте сервиса.
- SearXNG — метапоиск; экземпляр и его политика — ответственность
  администратора.
- STT/LLM/TTS — выбранные пользователем провайдеры; их условия и обработка
  данных не контролируются проектом.
- Яндекс Станции, прошивка и библиотеки — собственность правообладателей;
  проект не распространяет их и не аффилирован с Яндексом.

## Товарные знаки

«Яндекс», «Алиса», «Станция» принадлежат их правообладателям. Упоминания
носят описательный характер.

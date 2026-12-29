# MCP и модель разрешений (Петрович 2.0)

Петрович 2.0 реализует стандарт **Model Context Protocol (MCP)** по JSON-RPC 2.0 (`2025-03-26` / `2024-11-05`) в обоих направлениях:

1. **Встроенный MCP-сервер** (`[mcp.server]`) — позволяет внешним облачным и локальным агентам (Dot, Hermes, OpenClaw, Claude, Codex и др.) управлять функциями Станции и читать её состояние.
2. **MCP-клиент** (`[mcp.clients.*]`) — подключает внешние MCP-серверы (Streamable HTTP и `stdio`) и делает их инструменты доступными самому Петровичу и остальным агентам.

Внутри самого процесса `petrovichd` аудиопотоки, VAD и вызов встроенных инструментов работают напрямую на Rust без накладных расходов MCP; все внешние протоколы попадают в **единый реестр инструментов** через `petrovich-control`.

## Три уровня разрешений (`[control]`)

| Уровень | Доступные инструменты и операции |
|---|---|
| `user` | `time`, `timer`, `alarm`, `wait`, `volume`, `music`, `youtube`, `emotion`, `weather`, `stop`, `reset_dialog`, `station_status`, `station_say`, `station_notify`, `station_timers` |
| `station_control` | всё из `user` + `smart_home`, `bluetooth`, `schedule`, `routine`, `remember`, `forget`, `web_search`, `web_fetch`, плагины, внешние MCP-инструменты, управление агентами (`station_ask`, `station_agents_list`, `station_agent_switch`, `station_agent_task`) |
| `admin` | всё из `station_control` + `run_code`, горячая перезагрузка конфига/плагинов/MCP |

> **Администрирование ОС** (shell, системные файлы, восстановление колонки) намеренно оставлено в отдельном процессе **Bridge** и не дублируется в `petrovichd`.

Для каждого агента (`[agents.<id>.permissions]`) и внешнего клиента (`[control.clients.<name>]`) можно задать индивидуальные `tier`, `allow_tools`, `deny_tools` (поддерживают маску `префикс*`) и `require_confirmation`.

## Встроенный MCP-сервер

Выключен по умолчанию. Включается в `config.toml`:

```toml
[mcp.server]
enabled = true
bind = "0.0.0.0:8081"
token_env = "PETROVICH_MCP_TOKEN"
permission_tier = "station_control"
expose_station_controls = true
```

- При прослушивании адреса вне `loopback` токен `PETROVICH_MCP_TOKEN` в `secrets.env` обязателен (проверяется за постоянное время через `Authorization: Bearer <token>` или `X-Token`).
- Endpoint: `POST /mcp` (Streamable HTTP JSON-RPC 2.0), `GET /mcp` (метаданные), `GET /health`.
- Ресурсы MCP: `station://status`, `station://agents`, `station://timers`, `station://memory`, `station://history`.

## Внешние MCP-клиенты

Поддерживаются два транспорта: `http` (Streamable HTTP) и `stdio` (локальный процесс):

```toml
[mcp.clients.home_server]
enabled = true
transport = "http"
url = "http://192.168.1.10:3000/mcp"
allow_lan_http = true
token_env = "MCP_HOME_TOKEN"
tool_prefix = "home_"
untrusted = true

[mcp.clients.local_script]
enabled = false
transport = "stdio"
command = ["/data/petrovich/bin/my-mcp-server"]
```

Результаты внешних MCP-инструментов с `untrusted = true` помечаются защитой `guard_after_web` так же, как данные из интернета.

## Команды `petrovichctl`

```bash
petrovichctl mcp status
petrovichctl mcp tools
petrovichctl mcp tools --caller web_ui
petrovichctl mcp tools --caller agent:muse
petrovichctl mcp reload
petrovichctl exec volume '{"action":"set","value":50}'
```

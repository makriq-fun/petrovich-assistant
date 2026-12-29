//! Реализация Model Context Protocol (MCP) для Петровича 2.0:
//! - встроенный MCP-сервер (Streamable HTTP) для управления Станцией внешними агентами;
//! - MCP-клиент (Streamable HTTP и stdio) для подключения внешних инструментов.

pub mod client;
pub mod protocol;
pub mod server;

pub use client::{McpClientManager, McpClientStatus};
pub use server::{start_http_server, McpDispatcher, McpServerGuard, StationBridge};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use anyhow::Result;
    use async_trait::async_trait;
    use petrovich_control::{AuthorizedToolExecutor, ExternalToolProvider, PermissionEngine};
    use petrovich_core::config::{
        ControlConfig, McpClientConfig, McpClientTransport, McpServerConfig, PermissionTier,
        ToolsConfig,
    };
    use petrovich_core::ports::{Chime, ChimeSound, VolumeControl, VolumeStatus};
    use petrovich_core::Secrets;
    use petrovich_tools::{AlarmManager, TimerManager, ToolContext, Web};
    use serde_json::{json, Value};
    use tokio::sync::mpsc;

    use super::*;

    struct DummyVolume;
    impl VolumeControl for DummyVolume {
        fn get(&self) -> petrovich_core::Result<VolumeStatus> {
            Ok(VolumeStatus {
                percent: 45,
                muted: false,
            })
        }
        fn set_percent(&self, percent: i32) -> petrovich_core::Result<VolumeStatus> {
            Ok(VolumeStatus {
                percent: percent.clamp(0, 100),
                muted: false,
            })
        }
        fn step(&self, delta: i32) -> petrovich_core::Result<VolumeStatus> {
            self.set_percent(45 + delta)
        }
    }

    struct DummyChime;
    impl Chime for DummyChime {
        fn play(&self, _name: ChimeSound) -> petrovich_core::Result<()> {
            Ok(())
        }
    }

    struct FakeStation;
    #[async_trait]
    impl StationBridge for FakeStation {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({"active_agent": "petrovich", "mode": "Idle"}))
        }
        async fn say(&self, text: String) -> Result<String> {
            Ok(format!("озвучено: {text}"))
        }
        async fn ask(&self, agent: Option<String>, text: String, _speak: bool) -> Result<Value> {
            Ok(
                json!({"agent": agent.unwrap_or_else(|| "petrovich".into()), "answer": format!("эхо: {text}")}),
            )
        }
        async fn agents_list(&self) -> Result<Value> {
            Ok(json!([{"id": "petrovich", "name": "Петрович"}]))
        }
        async fn agent_switch(&self, id: String) -> Result<String> {
            Ok(format!("переключено на {id}"))
        }
        async fn agent_start_task(&self, agent: String, task: String) -> Result<Value> {
            Ok(json!({"task_id": 1, "agent": agent, "task": task}))
        }
        async fn notify(&self, _agent: Option<String>, text: String) -> Result<String> {
            Ok(format!("уведомление: {text}"))
        }
        async fn timers_json(&self) -> Result<Value> {
            Ok(json!({"timers": [], "alarms": []}))
        }
        async fn memory_json(&self) -> Result<Value> {
            Ok(json!({"pinned": [], "facts": []}))
        }
        async fn history_json(&self, _agent: Option<String>) -> Result<Value> {
            Ok(json!([]))
        }
    }

    fn make_executor(tier: PermissionTier) -> AuthorizedToolExecutor {
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let (ann_tx, _ann_rx) = mpsc::channel(4);
        let (al_tx, _al_rx) = mpsc::channel(4);
        let tools = ToolContext::new(
            Arc::new(DummyVolume),
            None,
            TimerManager::new(ui_tx.clone(), ann_tx),
            AlarmManager::new(ui_tx.clone(), al_tx),
            Web::new(5_000, 65_536, false).unwrap(),
            Arc::new(DummyChime),
            ui_tx,
            ToolsConfig::default(),
            5,
        );
        let perms = PermissionEngine::new(ControlConfig::default(), BTreeMap::new(), tier);
        AuthorizedToolExecutor::new(tools, perms)
    }

    #[tokio::test]
    async fn mcp_http_server_and_client_roundtrip() {
        let executor = make_executor(PermissionTier::StationControl);
        let dispatcher =
            McpDispatcher::new(executor, Some(Arc::new(FakeStation)), "test_client", true);
        let cfg = McpServerConfig {
            enabled: true,
            bind: "127.0.0.1:0".into(),
            token_env: "TEST_MCP_TOKEN".into(),
            permission_tier: PermissionTier::StationControl,
            client_id: "test_client".into(),
            expose_station_controls: true,
        };
        let secrets = Secrets::from_map(BTreeMap::from([(
            "TEST_MCP_TOKEN".to_owned(),
            "super-secret-token-123456".to_owned(),
        )]));
        let guard = start_http_server(&cfg, &secrets, dispatcher).await.unwrap();
        let url = format!("http://{}/mcp", guard.local_addr());

        let manager = McpClientManager::new();
        let clients = BTreeMap::from([(
            "station".to_owned(),
            McpClientConfig {
                enabled: true,
                transport: McpClientTransport::Http,
                url,
                allow_lan_http: false,
                token_env: "TEST_MCP_TOKEN".into(),
                tool_prefix: Some("remote_".into()),
                ..McpClientConfig::default()
            },
        )]);

        let statuses = manager.sync_from_config(&clients, "", &secrets).await;
        assert_eq!(statuses.len(), 1);
        assert!(statuses[0].connected, "{:?}", statuses[0]);
        assert!(manager.contains("remote_volume"));
        assert!(manager.contains("remote_station_say"));

        let vol = manager
            .execute("remote_volume", r#"{"action":"set","value":70}"#)
            .await
            .unwrap();
        assert!(vol.contains("70"), "{vol}");

        let say = manager
            .execute("remote_station_say", r#"{"text":"Привет из MCP"}"#)
            .await
            .unwrap();
        assert!(say.contains("Привет из MCP"), "{say}");
    }
}

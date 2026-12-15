//! gh#195: operator-configurable effect class, permissions, and credentials.
//! Tools default to Mutation with confirmation; per-tool config wins over the
//! server default.

use mcp_client::{McpClient, McpServerConfig, McpTool, McpToolConfig, McpToolInfo};
use orchestrator_core::{EffectClass, NetworkPolicy, Permissions, ResourceCaps};

fn info(name: &str) -> McpToolInfo {
    McpToolInfo {
        name: name.to_string(),
        description: Some("test tool".to_string()),
        input_schema: serde_json::json!({"type": "object"}),
        annotations: serde_json::Value::Null,
    }
}

#[test]
fn default_tool_is_mutation_with_confirmation() {
    let tool = McpTool::new(info("echo"));
    let spec = tool.as_spec();
    assert_eq!(spec.effect_class, EffectClass::Mutation);
    assert!(
        tool.requires_confirmation(),
        "default must require confirmation"
    );
    assert_eq!(spec.permissions, Permissions::default());
    assert!(spec.credentials.is_empty());
}

#[test]
fn config_overrides_effect_permissions_credentials() {
    let config = McpToolConfig {
        effect_class: EffectClass::Observation,
        permissions: Permissions {
            paths: vec!["/workspace".to_string()],
            commands: Vec::new(),
            network: NetworkPolicy::Deny,
            caps: ResourceCaps::default(),
        },
        credentials: vec!["api-key".to_string()],
        confirm: false,
    };
    let tool = McpTool::with_config(info("echo"), config);
    let spec = tool.as_spec();
    assert_eq!(spec.effect_class, EffectClass::Observation);
    assert_eq!(spec.permissions.paths, vec!["/workspace".to_string()]);
    assert_eq!(spec.credentials, vec!["api-key".to_string()]);
    assert!(!tool.requires_confirmation());
}

#[test]
fn per_tool_override_beats_server_default() {
    let mut server = McpServerConfig::default();
    server.tools.insert(
        "echo".to_string(),
        McpToolConfig {
            effect_class: EffectClass::Observation,
            ..Default::default()
        },
    );
    assert_eq!(
        server.config_for("echo").effect_class,
        EffectClass::Observation
    );
    assert_eq!(
        server.config_for("other").effect_class,
        EffectClass::Mutation
    );
}

#[test]
fn default_protocol_version_is_current() {
    assert_eq!(McpServerConfig::default().protocol_version, "2024-11-05");
}

#[tokio::test]
async fn protocol_version_configurable_via_connect() {
    let server = env!("CARGO_BIN_EXE_mcp-mock-server");
    let version = env!("CARGO_PKG_VERSION");
    let config = McpServerConfig {
        protocol_version: "2025-01-01".to_string(),
        ..Default::default()
    };
    let mut client =
        McpClient::connect_with_config(server, &["strict", "2025-01-01", version], config)
            .await
            .expect("connect with matching protocol version");
    let tools = client.list_tools().await.expect("list");
    assert_eq!(tools.len(), 1);
    client.shutdown().await;

    let wrong = McpServerConfig {
        protocol_version: "2024-11-05".to_string(),
        ..Default::default()
    };
    assert!(
        McpClient::connect_with_config(server, &["strict", "2025-01-01", version], wrong)
            .await
            .is_err(),
        "mismatched protocol version must fail the handshake"
    );
}

//! gh#109: MCP tool calls succeed end-to-end (connect → list → call).

use mcp_client::McpClient;

#[tokio::test]
async fn mcp_list_and_call_round_trip() {
    let server = env!("CARGO_BIN_EXE_mcp-mock-server");
    let mut client = McpClient::connect(server, &[]).await.expect("connect");
    let tools = client.list_tools().await.expect("list");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");
    let out = client
        .call("echo", serde_json::json!({"text": "hello"}))
        .await
        .expect("call");
    assert!(out.to_string().contains("hello"), "echo round trip: {out}");
    client.shutdown().await;
}

#[test]
fn mcp_tool_maps_to_registry_spec() {
    let tool = mcp_client::McpTool {
        info: mcp_client::McpToolInfo {
            name: "echo".into(),
            description: Some("echoes".into()),
            input_schema: serde_json::json!({"type": "object"}),
            annotations: serde_json::Value::Null,
        },
    };
    let spec = tool.as_spec();
    assert_eq!(spec.name, "echo");
    assert!(spec.validate_args(&serde_json::json!({})).is_ok());
}

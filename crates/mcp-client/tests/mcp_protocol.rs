//! gh#195: stdio handshake, response matching, `isError`, and `nextCursor`
//! pagination against the mock server.

use mcp_client::McpClient;

fn server() -> &'static str {
    env!("CARGO_BIN_EXE_mcp-mock-server")
}

#[tokio::test]
async fn notifications_interleaved_call_succeeds() {
    let mut client = McpClient::connect(server(), &["notifications"])
        .await
        .expect("connect");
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

#[tokio::test]
async fn is_error_maps_to_failure() {
    let mut client = McpClient::connect(server(), &[]).await.expect("connect");
    let err = client
        .call("fail", serde_json::json!({}))
        .await
        .expect_err("isError must be a failure");
    assert!(
        err.to_string().contains("mock tool blew up"),
        "failure carries server text: {err}"
    );
    client.shutdown().await;
}

#[tokio::test]
async fn list_tools_paginates_next_cursor() {
    let mut client = McpClient::connect(server(), &["paginate"])
        .await
        .expect("connect");
    let tools = client.list_tools().await.expect("list");
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["first-page-tool", "second-page-tool"]);
    client.shutdown().await;
}

#[tokio::test]
async fn strict_handshake_requires_initialized() {
    let version = env!("CARGO_PKG_VERSION");
    let mut client = McpClient::connect(server(), &["strict", "2024-11-05", version])
        .await
        .expect("connect");
    let tools = client.list_tools().await.expect("list");
    assert_eq!(tools.len(), 1);
    let out = client
        .call("echo", serde_json::json!({"text": "hello"}))
        .await
        .expect("call");
    assert!(out.to_string().contains("hello"), "echo round trip: {out}");
    client.shutdown().await;
}

//! Minimal MCP client (stdio transport) for the sensei orchestrator
//! (gh#109): spawn a server, `initialize`, `tools/list`, `tools/call`.
//!
//! Wire format is newline-delimited JSON-RPC 2.0 (the stdio transport
//! contract). No external MCP crate: the protocol surface used here
//! (initialize + list + call) is small, and a hand-rolled client keeps the
//! dependency footprint at zero new crates.
//!
//! [`McpTool`] adapts one remote tool to orchestrator-core's [`ToolSpec`]
//! (for discovery/registration); [`McpClient::call`] executes it.

use std::process::Stdio;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;

use orchestrator_core::ToolSpec;

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("mcp io: {0}")]
    Io(#[from] std::io::Error),
    #[error("mcp json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("mcp rpc error: {0}")]
    Rpc(String),
    #[error("mcp protocol: {0}")]
    Protocol(String),
}

type McpResult<T> = Result<T, McpError>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub input_schema: Value,
    #[serde(default)]
    pub annotations: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: &'static str,
    id: u64,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct JsonRpcResponse {
    id: Option<Value>,
    result: Option<Value>,
    error: Option<Value>,
}

pub struct McpClient {
    child: Child,
    stdin: tokio::process::ChildStdin,
    stdout: BufReader<tokio::process::ChildStdout>,
    next_id: u64,
}

impl McpClient {
    /// Spawn `command` (+ `args`) as an MCP stdio server and `initialize`.
    pub async fn connect(command: &str, args: &[&str]) -> McpResult<Self> {
        let mut child = tokio::process::Command::new(command)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut client = Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
        };
        client
            .request(
                "initialize",
                serde_json::json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "sensei-mcp-client", "version": "0.14.0"}
                }),
            )
            .await?;
        Ok(client)
    }

    async fn request(&mut self, method: &str, params: Value) -> McpResult<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let req = JsonRpcRequest {
            jsonrpc: "2.0",
            id,
            method: method.to_string(),
            params: Some(params),
        };
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        let mut resp = String::new();
        let n = self.stdout.read_line(&mut resp).await?;
        if n == 0 {
            return Err(McpError::Protocol("server closed stdout".into()));
        }
        let parsed: JsonRpcResponse = serde_json::from_str(&resp)?;
        if parsed.id.as_ref().is_some_and(|v| v.as_u64() != Some(id)) {
            return Err(McpError::Protocol(format!(
                "response id mismatch: expected {id}, got {parsed:?}"
            )));
        }
        if let Some(err) = parsed.error {
            return Err(McpError::Rpc(err.to_string()));
        }
        parsed
            .result
            .ok_or_else(|| McpError::Protocol("response without result".into()))
    }

    pub async fn list_tools(&mut self) -> McpResult<Vec<McpToolInfo>> {
        let result = self.request("tools/list", serde_json::json!({})).await?;
        Ok(serde_json::from_value(
            result.get("tools").cloned().unwrap_or(Value::Null),
        )?)
    }

    pub async fn call(&mut self, name: &str, arguments: Value) -> McpResult<Value> {
        let result = self
            .request(
                "tools/call",
                serde_json::json!({"name": name, "arguments": arguments}),
            )
            .await?;
        Ok(result.get("content").cloned().unwrap_or(result))
    }

    /// Shut down the server process.
    pub async fn shutdown(mut self) {
        let _ = self.child.kill().await;
    }
}

/// One registered MCP tool, as orchestrator-core discovery sees it.
#[derive(Debug, Clone)]
pub struct McpTool {
    pub info: McpToolInfo,
}

impl McpTool {
    pub fn as_spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.info.name.clone(),
            description: self.info.description.clone(),
            input_schema: self.info.input_schema.clone(),
            effect_class: orchestrator_core::EffectClass::Observation,
            ttl_secs: None,
            source: None,
            permissions: orchestrator_core::Permissions::default(),
            activation: orchestrator_core::Activation::default(),
            credentials: vec![],
            llm_retry_on_failure: false,
        }
    }
}

/// An orchestrator [`Tool`](orchestrator::agent::tools::Tool) backed by one
/// MCP `tools/call`. Register with the executor's [`ToolRegistry`] to give
/// an agent remote tools (gh#109):
///
/// ```ignore
/// let adapter = McpToolAdapter::connect(server, &[], "echo").await?;
/// registry.register(Arc::new(adapter));
/// ```
pub struct McpToolAdapter {
    spec: ToolSpec,
    tool_name: String,
    client: tokio::sync::Mutex<Option<McpClient>>,
}

impl McpToolAdapter {
    pub async fn connect(command: &str, args: &[&str], tool: &str) -> Result<Self, McpError> {
        let mut client = McpClient::connect(command, args).await?;
        let tools = client.list_tools().await?;
        let info = tools
            .into_iter()
            .find(|t| t.name == tool)
            .ok_or_else(|| McpError::Protocol(format!("mcp tool {tool:?} not listed")))?;
        let spec = McpTool { info: info.clone() }.as_spec();
        Ok(Self {
            spec,
            tool_name: info.name,
            client: tokio::sync::Mutex::new(Some(client)),
        })
    }
}

impl orchestrator::agent::tools::Tool for McpToolAdapter {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn call(&self, _args: Value) -> Result<Value, orchestrator_core::OrchestratorError> {
        Err(orchestrator_core::OrchestratorError::Store(
            "mcp tools must be called via call_async (stdio transport)".into(),
        ))
    }

    fn call_async<'a>(
        &'a self,
        args: Value,
        _ctx: &'a orchestrator::agent::tools::ToolContext,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Value, orchestrator_core::OrchestratorError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let mut guard = self.client.lock().await;
            let client = guard
                .as_mut()
                .ok_or_else(|| orchestrator_core::OrchestratorError::Store("mcp closed".into()))?;
            client
                .call(&self.tool_name, args)
                .await
                .map_err(|e| orchestrator_core::OrchestratorError::Store(e.to_string()))
        })
    }
}

//! Minimal MCP client (stdio transport) for the sensei orchestrator
//! (gh#109, gh#195): spawn a server, `initialize` (+ `notifications/initialized`),
//! `tools/list` (paginated), `tools/call`.
//!
//! Wire format is newline-delimited JSON-RPC 2.0 (the stdio transport
//! contract). No external MCP crate: the protocol surface used here
//! (initialize + list + call) is small, and a hand-rolled client keeps the
//! dependency footprint at zero new crates.
//!
//! [`McpTool`] adapts one remote tool to orchestrator-core's [`ToolSpec`]
//! (for discovery/registration) under its operator-assigned [`McpToolConfig`]
//! (Mutation with confirmation by default); [`McpClient::call`] executes it.

use std::collections::HashMap;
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

/// The server's error text for an `isError` tool result: the `text` items of
/// `content`, joined; falls back to the whole result when it has none.
fn tool_error_text(result: &Value) -> String {
    result
        .get("content")
        .and_then(|c| c.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| result.to_string())
}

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

/// Operator-assigned MCP tool policy (gh#195): effect class, permissions,
/// credential refs, and whether the tool needs human confirmation. Carried on
/// [`McpTool`]; [`McpTool::as_spec`] projects it onto orchestrator-core's
/// [`ToolSpec`].
///
/// Safe default: `Mutation` with confirmation — an unknown remote tool is
/// treated as state-changing and the operator is asked before it runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolConfig {
    /// The tool's effect class. Defaults to `Mutation` (the cautious choice).
    #[serde(default = "default_effect_class")]
    pub effect_class: orchestrator_core::EffectClass,
    /// The tool's declared maximum surface (disclosure; the agent grant is the
    /// runtime ceiling). Defaults to deny-everything.
    #[serde(default)]
    pub permissions: orchestrator_core::Permissions,
    /// Credential refs the tool needs (resolved by the broker). Defaults to none.
    #[serde(default)]
    pub credentials: Vec<String>,
    /// Whether the operator should require human confirmation before this tool
    /// runs (i.e. list the tool in
    /// `orchestrator_core::AgentDefinition::confirm_tools`). Defaults to `true`.
    #[serde(default = "default_confirm")]
    pub confirm: bool,
}

fn default_effect_class() -> orchestrator_core::EffectClass {
    orchestrator_core::EffectClass::Mutation
}

fn default_confirm() -> bool {
    true
}

impl Default for McpToolConfig {
    fn default() -> Self {
        Self {
            effect_class: default_effect_class(),
            permissions: orchestrator_core::Permissions::default(),
            credentials: Vec::new(),
            confirm: default_confirm(),
        }
    }
}

/// Per-server MCP client configuration (gh#195): the protocol version offered
/// at `initialize`, the default tool policy, and per-tool overrides.
/// [`McpServerConfig::config_for`] resolves the policy for one tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// MCP protocol version offered at `initialize`. Defaults to `2024-11-05`.
    #[serde(default = "default_protocol_version")]
    pub protocol_version: String,
    /// The [`McpToolConfig`] applied to tools without an entry in [`Self::tools`].
    #[serde(default)]
    pub defaults: McpToolConfig,
    /// Per-tool overrides, keyed by tool name. Win over [`Self::defaults`].
    #[serde(default)]
    pub tools: HashMap<String, McpToolConfig>,
}

fn default_protocol_version() -> String {
    "2024-11-05".to_string()
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            protocol_version: default_protocol_version(),
            defaults: McpToolConfig::default(),
            tools: HashMap::new(),
        }
    }
}

impl McpServerConfig {
    /// The [`McpToolConfig`] for `tool`: its per-tool override when present,
    /// else the server default.
    pub fn config_for(&self, tool: &str) -> McpToolConfig {
        self.tools
            .get(tool)
            .cloned()
            .unwrap_or_else(|| self.defaults.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: &'static str,
    id: u64,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

#[derive(Debug, Serialize)]
struct JsonRpcNotification {
    jsonrpc: &'static str,
    method: String,
    params: Value,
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
    /// Spawn `command` (+ `args`) as an MCP stdio server and `initialize`
    /// with the default [`McpServerConfig`].
    pub async fn connect(command: &str, args: &[&str]) -> McpResult<Self> {
        Self::connect_with_config(command, args, McpServerConfig::default()).await
    }

    /// Like [`Self::connect`], but `initialize` offers
    /// `config.protocol_version` and the client reports `CARGO_PKG_VERSION`.
    pub async fn connect_with_config(
        command: &str,
        args: &[&str],
        config: McpServerConfig,
    ) -> McpResult<Self> {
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
                    "protocolVersion": config.protocol_version,
                    "capabilities": {},
                    "clientInfo": {"name": "sensei-mcp-client", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        client
            .notify("notifications/initialized", serde_json::json!({}))
            .await?;
        Ok(client)
    }

    async fn notify(&mut self, method: &str, params: Value) -> McpResult<()> {
        let n = JsonRpcNotification {
            jsonrpc: "2.0",
            method: method.to_string(),
            params,
        };
        let mut line = serde_json::to_string(&n)?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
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
        // Read until the response carrying THIS id arrives. Server notifications
        // (no id) and stray plain-text log lines before it are skipped.
        loop {
            let mut resp = String::new();
            let n = self.stdout.read_line(&mut resp).await?;
            if n == 0 {
                return Err(McpError::Protocol("server closed stdout".into()));
            }
            let parsed: JsonRpcResponse = match serde_json::from_str(&resp) {
                Ok(p) => p,
                // Not JSON-RPC (plain-text log line): keep waiting.
                Err(_) => continue,
            };
            if parsed.id.as_ref().and_then(|v| v.as_u64()) != Some(id) {
                // A notification or an unrelated message: keep waiting.
                continue;
            }
            if let Some(err) = parsed.error {
                return Err(McpError::Rpc(err.to_string()));
            }
            match parsed.result {
                Some(r) => return Ok(r),
                None => return Err(McpError::Protocol("response without result".into())),
            }
        }
    }

    pub async fn list_tools(&mut self) -> McpResult<Vec<McpToolInfo>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(c) => serde_json::json!({"cursor": c}),
                None => serde_json::json!({}),
            };
            let result = self.request("tools/list", params).await?;
            let page: Vec<McpToolInfo> =
                serde_json::from_value(result.get("tools").cloned().unwrap_or(Value::Null))?;
            tools.extend(page);
            match result.get("nextCursor").and_then(|v| v.as_str()) {
                Some(c) => cursor = Some(c.to_string()),
                None => break,
            }
        }
        Ok(tools)
    }

    pub async fn call(&mut self, name: &str, arguments: Value) -> McpResult<Value> {
        let result = self
            .request(
                "tools/call",
                serde_json::json!({"name": name, "arguments": arguments}),
            )
            .await?;
        if result.get("isError").and_then(|v| v.as_bool()) == Some(true) {
            return Err(McpError::Rpc(tool_error_text(&result)));
        }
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
    pub config: McpToolConfig,
}

impl McpTool {
    /// The tool with the default [`McpToolConfig`] (Mutation with confirmation).
    pub fn new(info: McpToolInfo) -> Self {
        Self {
            info,
            config: McpToolConfig::default(),
        }
    }

    /// The tool with an explicit [`McpToolConfig`].
    pub fn with_config(info: McpToolInfo, config: McpToolConfig) -> Self {
        Self { info, config }
    }

    /// Whether the operator should require human confirmation before this tool
    /// runs (list it in `orchestrator_core::AgentDefinition::confirm_tools`).
    pub fn requires_confirmation(&self) -> bool {
        self.config.confirm
    }

    pub fn as_spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.info.name.clone(),
            description: self.info.description.clone(),
            input_schema: self.info.input_schema.clone(),
            effect_class: self.config.effect_class,
            ttl_secs: None,
            source: None,
            permissions: self.config.permissions.clone(),
            activation: orchestrator_core::Activation::default(),
            credentials: self.config.credentials.clone(),
            llm_retry_on_failure: false,
        }
    }
}

/// An orchestrator `Tool` backed by one MCP `tools/call`. Register with the
/// executor's tool registry to give an agent remote tools (gh#109):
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
        Self::connect_with_config(command, args, tool, McpServerConfig::default()).await
    }

    pub async fn connect_with_config(
        command: &str,
        args: &[&str],
        tool: &str,
        config: McpServerConfig,
    ) -> Result<Self, McpError> {
        let mut client = McpClient::connect_with_config(command, args, config.clone()).await?;
        let tools = client.list_tools().await?;
        let info = tools
            .into_iter()
            .find(|t| t.name == tool)
            .ok_or_else(|| McpError::Protocol(format!("mcp tool {tool:?} not listed")))?;
        let spec = McpTool::with_config(info.clone(), config.config_for(tool)).as_spec();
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

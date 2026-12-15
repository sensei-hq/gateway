# sensei-mcp-client

MCP client (stdio JSON-RPC) for the sensei orchestrator — connects, lists tools, and calls them

Spawn a server, `initialize` (+ `notifications/initialized`), `tools/list`
(paginated), `tools/call`.

**Feature flags:** none — always available.

## Tool policy (gh#195)

MCP tools are operator-configured per server/tool via `McpServerConfig`
(default policy plus per-tool overrides). Each tool's `McpToolConfig` sets
its effect class, permissions, and credential refs, projected onto
orchestrator-core's `ToolSpec` by `McpTool::as_spec`.

The default is **Mutation with confirmation**: an unknown remote tool is
treated as state-changing, so the operator must list it in the agent's
`confirm_tools` (or set `confirm: false`).

```rust
let mut config = McpServerConfig::default();
config.tools.insert(
    "readonly_search".into(),
    McpToolConfig {
        effect_class: EffectClass::Observation,
        permissions: Permissions::default(),
        credentials: vec!["search-key".into()],
        confirm: false,
    },
);
let adapter =
    McpToolAdapter::connect_with_config("./mcp-server", &[], "readonly_search", config).await?;
registry.register(Arc::new(adapter)); // `McpToolAdapter` implements orchestrator's `Tool`
```

## Protocol

- `initialize` offers `McpServerConfig.protocol_version` (default `2024-11-05`)
  and the crate version (`CARGO_PKG_VERSION`), followed by
  `notifications/initialized`.
- The reader matches responses by id and skips server notifications and log
  lines between them.
- `tools/call` results with `isError: true` fail with the server's error text.
- `tools/list` follows `nextCursor` until exhausted.

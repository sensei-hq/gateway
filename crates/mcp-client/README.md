# sensei-mcp-client

MCP client (stdio JSON-RPC) for the sensei orchestrator — connects, lists tools, and calls them

Spawn a server, `initialize`, `tools/list`, `tools/call`.

**Feature flags:** none — always available.

See `docs/non-rust-surface.md` for the wire rationale; MCP servers register via:

```rust
let mut tool = McpToolAdapter::new(client, "echo").await?;
registry.register(Arc::new(tool)); // `McpToolAdapter` implements `Tool` + `ToolInfo`
```

---
title: MCP Client
doctype: feature
module: orchestrator
status: implemented
source: crates/mcp-client/src
---

# MCP Client

A Model Context Protocol client (stdio transport) for the orchestrator. It
spawns an MCP server as a child process, runs `initialize` (followed by
`notifications/initialized`), lists tools with `tools/list` (paginated until
`nextCursor` is exhausted), and executes them with `tools/call`. The wire
format is newline-delimited JSON-RPC 2.0; the reader matches responses by id
and skips server notifications and log lines between them.

`McpToolAdapter` adapts one remote tool to orchestrator's `Tool` trait, so an
MCP server's tool participates in an agent's tool set exactly like a built-in
tool. `McpTool::as_spec` projects the remote tool onto orchestrator-core's
`ToolSpec` under its operator-assigned `McpToolConfig` (effect class,
permissions, credential refs — gh#195).

## Tool policy

Tools are operator-configured per server and per tool via `McpServerConfig`
(a default policy plus per-tool overrides). The default is **Mutation with
confirmation**: an unknown remote tool is treated as state-changing, so it
executes only when the agent's `confirm_tools` lists it (or the override sets
`confirm: false`). A read-only tool is opted out by overriding it to
`EffectClass::Observation` with `confirm: false`.

## Scenarios

```gherkin
Feature: MCP client
  Scenario: Connect and list a server's tools
    Given an MCP server spawned over stdio
    When the client initializes
    Then it offers the configured protocol version and follows tools/list pagination to exhaustion

  Scenario: An unknown remote tool asks for confirmation
    Given a tool with no override in McpServerConfig
    When an agent tries to call it
    Then the default policy treats it as Mutation and requires confirmation

  Scenario: A read-only tool runs without confirmation
    Given an override setting EffectClass::Observation and confirm false for the tool
    When an agent calls it
    Then it executes without a confirm gate

  Scenario: A tool error fails with the server's error text
    Given a tools/call result with isError true
    When the call returns
    Then the call fails with the joined text content of the result
```

## Notes

- `initialize` offers `McpServerConfig.protocol_version` (default
  `2024-11-05`) and the crate version (`CARGO_PKG_VERSION`).
- No feature flags — the crate is always available. Built for gh#109/gh#195.

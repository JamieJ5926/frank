//! The MCP pack: the config of MCP servers (`mcp::config`: the `mcp.json` layers, the frank rows
//! and their validation), the OAuth grant store and refresh (`mcp::oauth`), the reload diff of
//! server rows (`mcp::reload`) and the child supervisor that runs stdio servers as process groups
//! (`supervisor`). The JSON-RPC client and its HTTP transport (`mcp::client`, `mcp::http`) and the
//! server registry that holds them (`mcp::McpServers`) live in the `mcp` module root.

pub mod supervisor;

pub mod mcp;

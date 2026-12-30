//! The two JSON-RPC-over-stdio servers a host program drives Frank through: the editor protocol
//! (`acp`) and the MCP stdio server (`mcp_serve`). Both read records from `stdin` (crate-private)
//! and write their replies through `reply`. The daemon is reached only through the seam traits
//! `acp::DaemonDial`, `mcp_serve::PromptDaemon` and `mcp_serve::HeldPrompt`, which the caller implements.

pub mod acp;
pub mod mcp_serve;
pub mod reply;
mod stdin;

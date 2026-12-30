//! Extension wire types: the stdio wire between Frank and its extension and MCP processes.
//! `ext` holds the `frank` capability's objects and method names; `rpc` holds the JSON-RPC 2.0 frames.
pub mod ext;
pub mod rpc;

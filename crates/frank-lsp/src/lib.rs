//! The language-server seam for agents. `lsp` is the client: a pool of language servers, the
//! JSON-RPC transport that talks to them, and the answers it gives for navigation queries. `tool`
//! is the `lsp` tool an agent calls to ask a language server about code.

pub mod lsp;
pub mod tool;

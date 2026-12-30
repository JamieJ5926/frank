//! Provider OAuth logins. `login` runs one login and stores it, over the Claude or ChatGPT browser
//! flow or the xAI device-code flow; `store` holds the file, `claude`, `chatgpt` and `xai` speak
//! each provider's wire,
//! `callback` catches the browser redirect, and `refresh` renews a stored token before it expires.
//! Frank reads a login from the store on every request, never from a shell command. `pkce` holds the
//! two random values a loopback login needs, shared with an MCP server's login in
//! `frank-mcp` (`mcp::oauth`).

pub mod callback;
pub mod chatgpt;
pub mod claude;
pub mod config;
pub mod login;
pub mod pkce;
pub mod refresh;
pub mod store;
pub mod usage;
pub mod xai;

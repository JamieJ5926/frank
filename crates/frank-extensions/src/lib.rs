//! The extension and hook host. `extension` is the registry of a session tree's extensions (MCP
//! servers, the TypeScript, Python and JavaScript kernels and the browser piece) and the staging of
//! the bundled sources from the assets beside the binary (`extension::plan`); `hooks` holds the
//! file and remote hooks and their tally; `command_hooks` runs a hook command as a process group.

pub mod command_hooks;
pub mod extension;
pub mod hooks;

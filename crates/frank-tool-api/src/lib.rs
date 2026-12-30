//! The tool contract. The names of the built-in tools, the card and entry types a tool declares,
//! the run's `ToolEnv` and `ToolHost` (generic over the settings and services the crate that
//! builds a run assembles), the tool filter, and the output, spill and schema helpers the tools
//! share. This crate names no settings, session or tool type.

pub mod alias_map;
pub mod anchor_paths;
pub mod api;
pub mod card;
pub mod dispatch;
pub mod doc_lookup;
pub mod file_mutation_queue;
pub mod grants;
pub mod lane_watcher;
pub mod names;
pub mod output;
pub mod path_refusal;
pub mod prefix;
pub mod schema;
pub mod spill;
pub mod todo;
pub mod untrusted;

/// The text table the tools print from, re-exported so a tools crate reaches it without naming the
/// config crate (`frank-tools` may not depend on `frank-config`).
pub use frank_config::text;

/// The role a run's root seat carries.
pub const ROOT_ROLE: &str = "root";

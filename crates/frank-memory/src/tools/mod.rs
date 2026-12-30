//! The tools an agent calls for memory, the knowledge base and earlier sessions. Each
//! file declares one `entry<C, H>()`, whose `build` turns the run's `ToolEnv` into a definition.

pub mod history;
pub mod kb;
pub mod memory;

/// The largest `limit` a `history_search` call may ask for.
pub const SEARCH_MAX_LIMIT: usize = 100;

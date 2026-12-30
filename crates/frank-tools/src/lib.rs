//! The base coding tools (L2): `read`, `write`, `edit`, `find`, `grep`, `ls`, `bash`, `jobs`, `todo`,
//! `snapshot`, `conflict`, `checkpoint`, `context_notes`, the address schemes `local`, `artifact`,
//! `fr`, `proc` and `docs`, and the device mounts `read` and `write` reach through. The run's
//! resolved config and its services live in `env`; a pack that owns a tool (lanes, web, memory,
//! language servers, browser, computer) fills a seam in `Services` instead of this crate naming it.
//! This crate depends on no lane, MCP, LSP, browser or runtime crate.

pub mod addr;
pub mod archive;
pub mod bash;
pub mod card_dispatch;
pub mod checkpoint;
pub mod conflict;
pub mod context_notes;
pub mod device;
pub mod edit;
pub mod edit_anchor;
pub mod edit_diff;
pub mod env;
pub mod find;
pub mod grep;
pub mod image;
pub mod jobs;
pub mod load_tools;
pub mod ls;
pub mod read;
mod read_formats;
pub mod snapshot;
pub mod todo;
mod tool_trees;
mod walk_limit;
pub mod write;

pub use tool_trees::limit_tool_trees;
pub use walk_limit::limit_walks;

/// The host surface a tool reaches its files through, for packs that do not depend on `frank-machine`.
pub use frank_machine::host;
use env::Entry;
use frank_tool_api::dispatch::Catalog;
use frank_types::ToolName;

/// The base tools this crate offers, in table order.
pub const ENTRIES: &[&Entry] = &[
    &read::ENTRY,
    &grep::ENTRY,
    &find::ENTRY,
    &ls::ENTRY,
    &edit::ENTRY,
    &write::ENTRY,
    &bash::ENTRY,
    &jobs::ENTRY,
    &todo::ENTRY,
    &context_notes::ENTRY,
    &checkpoint::ENTRY,
    &checkpoint::REWIND_ENTRY,
    &checkpoint::NEW_CONTEXT_ENTRY,
    &checkpoint::COMPACT_ENTRY,
    &snapshot::ENTRY,
];

/// The base tool an alias stands for, or `None` for a name that is not an alias. `glob` is `find`.
pub fn alias(name: &str) -> Option<&'static str> {
    match name {
        "glob" => Some(find::NAME.as_str()),
        _ => None,
    }
}

/// The base tool a name stands for, aliases first, or `None` for a name that is no base tool.
pub fn lookup(name: &str) -> Option<ToolName> {
    let name = alias(name).unwrap_or(name);
    ENTRIES
        .iter()
        .map(|entry| entry.name)
        .find(|tool| tool.as_str() == name)
}

/// Whether a base tool only reads.
pub fn is_read_only(name: ToolName) -> bool {
    ENTRIES
        .iter()
        .any(|entry| entry.name == name && entry.read_only)
}

/// The catalog a run's tool filter reads for this crate's tools.
pub fn catalog() -> Catalog {
    Catalog {
        lookup,
        read_only: is_read_only,
    }
}


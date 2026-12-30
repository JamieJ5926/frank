//! The live parts of the harness sources the Extensions tab lists. Each module reads one harness's folder and
//! keeps only the rows the tab draws: no skill body, tool schema, hook command or timeout is held here.

pub(crate) mod claude_home;
pub(crate) mod opencode_plugins;
pub(crate) mod pi_extensions;
pub(crate) mod script_text;
pub(crate) mod skill_files;

/// One row a harness source lists: the name the tab shows and how many tools the row declares.
pub(crate) struct SourceRow {
    pub(crate) name: String,
    pub(crate) tools: usize,
}

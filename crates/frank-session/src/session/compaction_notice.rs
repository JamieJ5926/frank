//! The words that follow a compaction summary in context: the summary may be wrong, and the tool
//! that finds the original messages.

use frank_types::ToolName;

const NOTICE: &str = include_str!("../../../../assets/prompts/compaction/notice.md");

/// The tool the notice sends the model to. The notice also names its `all_roles` option, without which
/// `history_search` returns user messages only, never a tool result.
pub const LOOKUP_TOOL: ToolName = frank_tool_api::names::HISTORY_SEARCH;

/// The notice for one compaction. `lookup` adds the sentence that names `LOOKUP_TOOL`.
pub fn compaction_notice(lookup: bool) -> String {
    let mut lines = NOTICE.lines();
    let unverified = lines.next().unwrap_or_default();
    if !lookup {
        return unverified.to_owned();
    }
    let find = lines.next().unwrap_or_default();
    format!(
        "{unverified} {}",
        find.replace("{tool}", LOOKUP_TOOL.as_str())
    )
}

//! A seat's `contextSections` (and the root's): the `## ` sections of the global `AGENTS.md` kept.

use frank_loader::context::ContextFile;
use frank_loader::Seat;

use crate::runtime::setup::Setup;

/// The seat's context files. A seat that sets `contextSections` keeps only the listed `## ` sections
/// of the global `AGENTS.md`, the copy under the agent directory; project files are kept whole, as
/// is a global file with none of the listed headings.
pub fn context_files_for_seat(setup: &Setup, seat: &Seat) -> Vec<ContextFile> {
    let files = setup.context_files_for(seat.context.as_deref());
    match seat.context_sections.as_deref() {
        Some(sections) => filter_agent_sections(files, &setup.agent_dir, sections),
        None => files,
    }
}

/// The root prompt's files: `setup.context_files()` narrowed by the root seat's `context_sections`.
/// Resolved via `Seats::load(&setup.role_roots())` so `extends` folding matches the lane path; no
/// root seat or no list falls back to the unfiltered files, and a skipped root seat is visible via
/// `Seats::skip_reason` diagnostics at load. Unlike `context_files_for_seat` the base set is
/// `context_files()`, which keeps the app's own context names.
pub fn root_context_files(setup: &Setup) -> Vec<ContextFile> {
    let files = setup.context_files();
    let sections = frank_loader::Seats::load(&setup.role_roots())
        .seats
        .iter()
        .find(|seat| seat.name == frank_tool_api::ROOT_ROLE)
        .and_then(|seat| seat.context_sections.clone());
    match sections {
        Some(sections) => filter_agent_sections(files, &setup.agent_dir, &sections),
        None => files,
    }
}

/// `files` with each agent-directory file's content narrowed by `keep_sections`.
/// Project files pass through whole. Used for a lane seat by `context_files_for_seat` and for the
/// root seat, whose files come from `setup.context_files()` (which keeps the app's own context
/// names the lane path excludes).
pub(crate) fn filter_agent_sections(
    mut files: Vec<ContextFile>,
    agent_dir: &std::path::Path,
    sections: &[String],
) -> Vec<ContextFile> {
    for file in files
        .iter_mut()
        .filter(|file| file.path.starts_with(agent_dir))
    {
        file.content = keep_sections(&file.content, sections);
    }
    files
}

/// The text under each `## ` heading whose title is in `sections`, in file order. Text before the
/// first heading is dropped. When `sections` is non-empty and no heading matches it, `content` is
/// returned unchanged; an empty `sections` yields an empty string.
fn keep_sections(content: &str, sections: &[String]) -> String {
    let mut out = String::new();
    let mut keep = false;
    let mut found = false;
    for line in content.split_inclusive('\n') {
        if let Some(title) = line.strip_prefix("## ") {
            keep = sections.iter().any(|section| section == title.trim());
            found |= keep;
        }
        if keep {
            out.push_str(line);
        }
    }
    if !found && !sections.is_empty() {
        return content.to_owned();
    }
    out
}

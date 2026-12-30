use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;
use frank_chat_state::refresh::Snapshot;
use std::collections::HashSet;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Changelog,
    timing: Timing::Immediate,
    name: "changelog",
    description: "Show the newest day of the embedded changelog",
    argument_hint: None,
    arguments: no_arguments,
}];

const PAGE: &str = "docs/CHANGELOG.md";

/// `/changelog`: the newest `## ` section of the embedded `docs/CHANGELOG.md`. The page is the
/// one `tools/changelog.py` writes; this command does not regenerate it.
pub(in crate) fn text() -> String {
    let Some(page) = frank_runtime::prompt::doc_page(PAGE) else {
        return "changelog is not installed in this binary".to_owned();
    };
    newest_section(page).unwrap_or_else(|| "changelog has no dated section".to_owned())
}

/// The sha at the start of a changelog entry line, `None` for any other line.
fn entry_sha(line: &str) -> Option<&str> {
    line.strip_prefix("- ")?.split('`').nth(1)
}

/// The sha of every entry in the embedded changelog, in page order. Empty when the page is not installed.
pub(in crate) fn entry_shas() -> Vec<String> {
    let Some(page) = frank_runtime::prompt::doc_page(PAGE) else {
        return Vec::new();
    };
    page.lines()
        .filter_map(entry_sha)
        .map(str::to_owned)
        .collect()
}

/// The changelog entries a refresh added: those the snapshot's build did not have.
pub(in crate) fn since(snapshot: &Snapshot) -> Option<String> {
    let page = frank_runtime::prompt::doc_page(PAGE)?;
    new_entries(page, snapshot)
}

/// The entries in `page` that the build that wrote `snapshot` did not have, in the page's shape.
/// Falls back to the newest day when the snapshot names no entry the page knows.
/// The recorded list decides what is already seen whenever it is present; the newest sha alone is
/// the cut only when the snapshot has no list.
fn new_entries(page: &str, snapshot: &Snapshot) -> Option<String> {
    let Some(old_sha) = snapshot.changelog_sha.as_deref() else {
        return newest_section(page);
    };
    if !page.lines().any(|line| entry_sha(line) == Some(old_sha)) {
        return newest_section(page);
    }
    let seen: HashSet<&str> = snapshot.changelog_shas.iter().map(String::as_str).collect();
    let mut out: Vec<&str> = Vec::new();
    let mut header = None;
    let mut day_emitted = false;
    let mut above = true;
    for line in page.lines() {
        if line.starts_with("## ") {
            header = Some(line);
            day_emitted = false;
            continue;
        }
        let Some(sha) = entry_sha(line) else {
            continue;
        };
        if sha == old_sha {
            above = false;
            continue;
        }
        let keep = if seen.is_empty() { above } else { !seen.contains(sha) };
        if !keep {
            continue;
        }
        if !day_emitted {
            if !out.is_empty() {
                out.push("");
            }
            if let Some(header) = header {
                out.push(header);
                out.push("");
            }
            day_emitted = true;
        }
        out.push(line);
    }
    (!out.is_empty()).then(|| out.join("\n"))
}

fn newest_section(page: &str) -> Option<String> {
    let mut lines = Vec::new();
    let mut in_section = false;
    for line in page.lines() {
        if line.starts_with("## ") {
            if in_section {
                break;
            }
            in_section = true;
        }
        if in_section {
            lines.push(line);
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// `/changelog`: prints the newest dated section. An argument is ignored; the page has one newest day.
pub(in crate) async fn run(ui: &mut Ui<'_>, _chat: &Chat, _rest: &str) -> bool {
    ui.state.push_notice(text());
    true
}

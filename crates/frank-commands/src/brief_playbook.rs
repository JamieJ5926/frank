//! Playbook resolution for the `frank prompt --brief` preview: the seat's row of
//! `task.seatPlaybooks`, else `task.defaultPlaybook`, with `none` meaning no playbook. Mirrors
//! the spawn path (`default_playbook` in `crates/frank-tools-lanes/src/tools/task/spawn.rs`,
//! `is_none_playbook` in its `params.rs`), which is private to that crate.

use anyhow::Result;
use frank_settings::task::TaskSettings;

/// Whether a playbook value means "no playbook": `none` or `n/a` in any case, or empty once
/// trimmed. Mirrors the spawn path's `is_none_playbook`, widened to the `n/a` token the
/// workflow check also reads as no playbook.
pub(crate) fn is_none_playbook(name: &str) -> bool {
    let name = name.trim();
    name.is_empty()
        || name.eq_ignore_ascii_case("none")
        || name.eq_ignore_ascii_case("n/a")
}

/// The playbook a child of `seat` gets when its launch names none: the seat's row of
/// `task.seatPlaybooks`, else `task.defaultPlaybook`. An empty result means no playbook, so
/// no `playbook:` line is written.
pub(crate) fn seat_default_playbook<'a>(seat: &str, task: &'a TaskSettings) -> &'a str {
    let named = task
        .seat_playbooks
        .get(seat)
        .map_or(task.default_playbook.as_str(), String::as_str)
        .trim();
    if is_none_playbook(named) { "" } else { named }
}

/// The plain brief for `goal`: the goal itself, then each of `--target`, `--change` and `--acceptance` given beside it, verbatim under its `# Heading`, so no part is dropped when no playbook's skeleton fills it. A part left out, or blank once trimmed, renders nothing.
fn plain_brief(goal: &str, named: &crate::config_show::NamedBrief<'_>) -> String { let mut text = goal.to_owned(); for (heading, part) in [("# Target", named.target), ("# Change", named.change), ("# Acceptance", named.acceptance)] { if let Some(part) = part.filter(|part| !part.trim().is_empty()) { if !text.is_empty() { text.push_str("\n\n"); } text.push_str(heading); text.push_str("\n"); text.push_str(part); } } text }

/// The goal text for a `--brief` preview, resolved as a launch resolves its playbook: an explicit name fills its skeleton, and `none` never does, so any parts stand verbatim under their headings in the plain brief; a blank `--playbook` value reads as absent, so with no explicit name, a goal that already names its own playbook is taken as written (parts likewise under their headings), else the seat default applies — prepending its `playbook:` line to the plain brief (parts, if any, verbatim under their headings), never filling its skeleton.
pub(crate) fn brief_goal_text(named: &crate::config_show::NamedBrief<'_>, goal: Option<&str>, role: &str, task: &TaskSettings, setup: &frank_runtime::runtime::setup::Setup, seed: &std::path::Path, globals: &frank_loader::template::Globals<'_>) -> Result<String> {
    let goal = goal.unwrap_or_default();
    let skeleton = |playbook: &str| -> Result<String> {
        let mut warnings = Vec::new();
        let playbooks = setup.playbooks_collecting(&mut warnings)?;
        for warning in warnings { eprintln!("{warning}"); }
        frank_loader::brief::named(Some(&setup.agent_dir.join(frank_loader::brief::BRIEFS)), seed, &playbooks, playbook, &frank_loader::brief::BriefParts { name: "", goal, target: named.target.unwrap_or_default(), change: named.change.unwrap_or_default(), acceptance: named.acceptance.unwrap_or_default() }, None, globals).map_err(anyhow::Error::from)
    };
    match named.playbook.map(str::trim).filter(|playbook| !playbook.is_empty()) {
        Some(playbook) if !is_none_playbook(playbook) => skeleton(playbook),
        Some(_) => Ok(plain_brief(goal, named)),
        None if frank_tools_lanes::tools::task::brief_check::playbook_of(goal).is_some() => Ok(plain_brief(goal, named)),
        None => match seat_default_playbook(role, task) {
            default if default.is_empty() => Ok(plain_brief(goal, named)),
            default => Ok(format!("playbook: {default}\n{}", plain_brief(goal, named))),
        },
    }
}

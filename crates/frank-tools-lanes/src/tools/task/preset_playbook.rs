//! The playbook a spawned child receives and the preset refusal on it: the seat
//! default (`task.seatPlaybooks`, else `task.defaultPlaybook`), the effective
//! playbook matching `spawn::brief_text`'s precedence, and the refusal of an item
//! whose preset restricts playbooks to a list the effective one is not in.

use std::collections::BTreeMap;

use frank_loader::Seat;
use frank_loader::brief::BRIEFS;
use frank_settings::task::{LaunchPreset, TaskSettings};
use frank_tool_api::dispatch::Catalog;
use frank_types::ToolName;

use super::NAME;
use super::brief_check;
use super::names::child_tool_names;
use super::panel_bind::sender_playbooks;
use super::params::{Form, TaskItem, agent_of, is_none_playbook, non_empty};
use super::spawn_text::brief_text;
use crate::spawn_host::SpawnHost;

/// The playbook a child of `seat` gets when its brief names none: the seat's row of
/// `task.seatPlaybooks`, else `task.defaultPlaybook`. An empty row means the seat owns its procedure,
/// so the result is empty and `brief_text` writes no `playbook:` line.
pub fn default_playbook<'a>(seat: &str, task: &'a TaskSettings) -> &'a str {
    let named = task
        .seat_playbooks
        .get(seat)
        .map_or(task.default_playbook.as_str(), String::as_str);
    if is_none_playbook(named) { "" } else { named }
}

/// Whether a brief for `seat` gets the full brief rules: when `factory` is on, when `task.seatPlaybooks` has a row for
/// `seat`, or when `default_playbook` names a playbook for it. Any other seat is a helper that needs only a `# Done when` line.
pub fn strict_brief(seat: &str, task: &TaskSettings, factory: bool) -> bool {
    factory || task.seat_playbooks.contains_key(seat) || !default_playbook(seat, task).is_empty()
}

/// A playbook name without decoration: the file name's stem, so `feature.md`, `feature`
/// and `playbooks/feature.md` name the same playbook. Matches the `rsplit`/`strip_suffix`
/// pairing `brief_check::playbook_of` uses.
fn playbook_stem(name: &str) -> &str {
    let trimmed = name.trim();
    let file = trimmed.rsplit(['/', ':']).next().unwrap_or(trimmed);
    file.strip_suffix(".md").unwrap_or(file)
}

/// The playbook the child receives, matching `brief_text`'s precedence exactly. A
/// free-text item's own `playbook:` label wins as-is — any token `playbook_of` returns,
/// `none` and `n/a` included — then its field, which counts unless it is `none`, then
/// the seat default. A named item's effective playbook is whatever its rendered
/// skeleton's first label names: a custom skeleton may place `{{playbook}}` after a
/// part, so only the rendered brief decides there, and a render failure yields no
/// playbook here because the later brief checks refuse that item anyway.
fn effective_playbook(
    item: &TaskItem,
    task: &TaskSettings,
    caller: &dyn SpawnHost,
    host: &dyn SpawnHost,
) -> Option<String> {
    let rendered = |item: &TaskItem| -> Option<String> {
        // The render below reads the item and the host exactly as `run_child`'s
        // `brief_text` call does, so the first label it finds is the child's.
        let agent = agent_of(item);
        let default = default_playbook(&agent, task);
        let brief = brief_text(
            item,
            sender_playbooks(caller, host, item),
            host.project_lookup(),
            caller.cwd(),
            Some(&host.agent_dir().join(BRIEFS)),
            host.seed(),
            &host.settings().template_globals(),
            default,
        )
        .ok()?;
        brief_check::playbook_of(&brief.text)
    };
    if matches!(item.form(), Ok(Form::Named(_))) {
        return rendered(item);
    }
    if let Some(text) = item.task.as_deref().filter(|text| !text.trim().is_empty())
        && let Some(label) = brief_check::playbook_of(text)
    {
        return Some(label);
    }
    if let Some(field) = item.playbook() {
        return (!is_none_playbook(field)).then(|| field.to_owned());
    }
    let agent = agent_of(item);
    let default = default_playbook(&agent, task);
    (!default.is_empty()).then(|| default.to_owned())
}

/// Refuses an item whose preset restricts playbooks unless the playbook the child will
/// receive, matched by stem, is listed. The refusal keeps the shape `with_preset` used:
/// it names the preset, its allowed list, and what the child would have run.
pub(super) fn preset_playbook_refusal(
    item: &TaskItem,
    presets: &BTreeMap<String, LaunchPreset>,
    task_now: &TaskSettings,
    caller: &dyn SpawnHost,
    host: &dyn SpawnHost,
) -> Result<(), String> {
    let Some(name) = non_empty(item.preset.as_deref()) else {
        return Ok(());
    };
    let Some(preset) = presets.get(name) else {
        return Ok(());
    };
    let Some(allowed) = &preset.playbooks else {
        return Ok(());
    };
    let effective = effective_playbook(item, task_now, caller, host);
    let listed = effective.as_ref().is_some_and(|got| {
        let stem = playbook_stem(got);
        allowed.iter().any(|entry| playbook_stem(entry) == stem)
    });
    if listed {
        return Ok(());
    }
    let got = effective.unwrap_or_else(|| "(no playbook)".to_owned());
    Err(format!(
        "preset \"{name}\" is only allowed for playbooks [{}], not \"{got}\"; name one of those playbooks, or drop the preset",
        allowed.join(", ")
    ))
}

/// Whether a child of `seat` keeps the `task` tool, so it can itself spawn. A seat that is not
/// configured cannot: its spawn is refused.
pub(super) fn seat_can_spawn(
    catalog: Catalog,
    seat: Option<&Seat>,
    defaults: &[ToolName],
    reader_roles: &[String],
    depth: u16,
    max_depth: u16,
) -> bool {
    seat.is_some_and(|seat| {
        child_tool_names(catalog, seat, defaults, reader_roles, depth, max_depth).contains(&NAME)
    })
}

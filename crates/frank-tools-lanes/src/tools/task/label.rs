//! The label a task child is known by: its explicit `name` preserved byte-for-byte, else a
//! label derived from its goal, else its seat. The one derivation every site (spawn, hub, child
//! result, card, transcript audit) uses, so they cannot disagree.

use serde_json::Value;

use super::params::{Form, TaskItem, agent_of, non_empty};

const LABEL_MAX_LEN: usize = 32;

/// A child's label for its id: its explicit `name` preserved byte-for-byte, else a CamelCase
/// label derived from the job's goal, else its seat. This is the one derivation every site
/// (spawn, hub, child result, card, transcript audit) uses, so they cannot disagree.
pub(super) fn label_of(item: &TaskItem) -> String {
    label_for(
        item.name.as_deref(),
        &agent_of(item),
        goal_source_of(item).as_deref(),
    )
}

/// The label for explicit `name`, derived-from-`goal` or `seat`, in that order. An explicit name
/// is preserved byte-for-byte; a blank name is absent, as `label_of` has always treated it.
pub(super) fn label_for(name: Option<&str>, seat: &str, goal: Option<&str>) -> String {
    if let Some(name) = name.filter(|name| non_empty(Some(name)).is_some()) {
        return name.to_owned();
    }
    goal.and_then(derived_label)
        .unwrap_or_else(|| seat.to_owned())
}

/// Whether a `label_for` result is the explicit `name` rather than a derived label or the seat
/// fallback: the same non-empty test `label_for` applies, so a blank name is never explicit.
pub(super) fn name_is_explicit(name: Option<&str>) -> bool {
    non_empty(name).is_some()
}

/// The label derived from a task item's goal, when it has no explicit name and a usable goal.
/// `None` means the seat fallback applies.
pub(super) fn derived_label_of(item: &TaskItem) -> Option<String> {
    if name_is_explicit(item.name.as_deref()) {
        return None;
    }
    goal_source_of(item).and_then(|goal| derived_label(&goal))
}

/// Whether `label_of(item)` is the caller's explicit name rather than a label derived from the
/// goal or the seat fallback. The cheap-label gate reads this: only an explicit name can mark a
/// row cheap, since a goal that happens to start `cheap review…` derives a `CheapReview…`
/// label nobody chose. Read before any derived name is materialized onto `item.name`.
pub(super) fn label_explicit(item: &TaskItem) -> bool {
    name_is_explicit(item.name.as_deref())
}

/// The goal text a derived label is built from: for a named item its `goal` field; for a text
/// item `brief_check::goal_of` of its task text, else its first meaningful line. A `playbook:`
/// line or a pure heading is never the source. The structured `goal` field goes through the
/// same first-meaningful-line filter as task text (`text_goal_source`), so a goal opening
/// `playbook: bug-fix` derives from its next real line and a meta-only goal yields no source
/// (the seat fallback / next source applies, as for task text).
fn goal_source_of(item: &TaskItem) -> Option<String> {
    match item.form() {
        Ok(Form::Named(named)) => text_goal_source(named.parts.goal)
            .or_else(|| named.free.and_then(text_goal_source)),
        Ok(Form::Text(text)) => text_goal_source(text),
        Err(_) => {
            // `form()` refused this item, so it never spawns; keep the old source order
            // (goal when a playbook is named, else task text then goal) but filter every
            // structured goal through `text_goal_source` like the Named arm.
            let playbook = item
                .playbook()
                .filter(|name| !super::params::is_none_playbook(name));
            let structured = non_empty(item.goal.as_deref()).and_then(text_goal_source);
            if playbook.is_some() {
                structured.or_else(|| item.task.as_deref().and_then(text_goal_source))
            } else {
                item.task
                    .as_deref()
                    .and_then(text_goal_source)
                    .or(structured)
            }
        }
    }
}

fn text_goal_source(text: &str) -> Option<String> {
    goal_body_meaningful_line(text).or_else(|| first_meaningful_line(text))
}

/// The first meaningful line of the `# Goal` body: meta lines (`playbook:`/`metric:`/
/// `placement:`/`surface:`) and headings in the body are skipped, as `first_meaningful_line` skips them,
/// so a goal body opening `playbook: bug-fix` derives from its next real line instead. A later
/// `# Goal` heading reopens the body, as `brief_check::sections` merges same-name sections.
fn goal_body_meaningful_line(text: &str) -> Option<String> {
    let mut in_goal = false;
    for line in text.lines() {
        let trimmed = line.trim_end();
        if let Some(name) = trimmed.strip_prefix("# ") {
            in_goal = name.trim() == "Goal";
            continue;
        }
        if !in_goal || trimmed.starts_with("```") {
            continue;
        }
        if let Some(line) = meaningful_line(trimmed) {
            return Some(line);
        }
    }
    None
}

/// `line` trimmed, when it carries words of its own rather than naming the brief's form.
fn meaningful_line(line: &str) -> Option<String> {
    let line = line.trim();
    let lower = line.to_ascii_lowercase();
    (!line.is_empty()
        && !line.starts_with('#')
        && !lower.starts_with("playbook:")
        && !lower.starts_with("metric:")
        && !lower.starts_with("placement:")
        && !lower.starts_with("surface:"))
    .then(|| line.to_owned())
}

/// The first line of `text` that carries words of its own: not blank, not a heading, and not a
/// `playbook:`/`metric:`/`placement:`/`surface:` meta line naming the brief's form rather than its job.
fn first_meaningful_line(text: &str) -> Option<String> {
    text.lines().find_map(meaningful_line)
}

/// A CamelCase label built from `goal`'s words: split on non-alphanumerics, drop empties and
/// words that do not start with a letter, PascalCase each word (first letter upper, rest
/// lower), and join under a 32-char cap that never cuts mid-word, except a single over-long
/// first word truncated to 32. `None` when no usable word exists, so the caller falls back
/// to the seat unchanged.
pub(super) fn derived_label(goal: &str) -> Option<String> {
    let mut words = goal
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().next().is_some_and(char::is_alphabetic))
        .filter_map(|word| {
            let mut chars = word.chars();
            let first = chars.next()?;
            let mut pascal: String = first.to_uppercase().collect();
            pascal.extend(chars.as_str().chars().flat_map(char::to_lowercase));
            Some(pascal)
        });
    let first = words.next()?;
    if first.chars().count() > LABEL_MAX_LEN {
        return Some(first.chars().take(LABEL_MAX_LEN).collect());
    }
    let mut label = first;
    for word in words {
        if label.chars().count() + word.chars().count() > LABEL_MAX_LEN {
            break;
        }
        label.push_str(&word);
    }
    Some(label)
}

/// The label a raw task-item JSON value carries: its `name`, else a label derived from its
/// `goal` field or its `task` text (same source rule as `label_of`), else `seat`. The card and
/// the transcript audit read items in this raw form, before any spawn materializes a name.
///
/// The `goal` field is the source only when a playbook is named, mirroring `TaskItem::form`:
/// an item with task text and no playbook is `Form::Text`, so its label derives from the task
/// text even when a stray `goal` field rides along. An item with a playbook but no skeleton
/// parts (`goal`/`target`/`change`/`acceptance` all blank) is likewise `Form::Text`.
pub(super) fn json_label(item: &Value, seat: &str) -> String {
    // A present-but-blank `task` is absent, as `TaskItem::text()` treats it: `label_of`'s
    // Err arm then falls through to the goal field, so `json_label` must do the same
    // instead of taking the seat fallback on a blank text.
    let text = non_empty(item.get(super::NAME.as_str()).and_then(Value::as_str));
    let playbook = item
        .get("playbook")
        .and_then(Value::as_str)
        .and_then(|name| non_empty(Some(name)))
        .filter(|name| !super::params::is_none_playbook(name));
    let parts_given = super::params::BRIEF_PARTS.iter().any(|part| {
        non_empty(item.get(*part).and_then(Value::as_str)).is_some()
    });
    let goal = match (text, playbook) {
        (Some(_), None) => text.and_then(text_goal_source),
        (_, Some(_)) if parts_given => {
            // `form()` refuses a Named item with a blank `goal`, and `label_of` then falls
            // back to the task text; mirror that so the two derivations agree on that shape.
            // The structured goal goes through the same first-meaningful-line filter as
            // task text (`text_goal_source`), as `goal_source_of` does, so a meta-only
            // goal yields no source here either.
            non_empty(item.get(super::params::BRIEF_PARTS[0]).and_then(Value::as_str))
                .and_then(text_goal_source)
                .or_else(|| text.and_then(text_goal_source))
        }
        (Some(_), Some(_)) => text.and_then(text_goal_source),
        (None, _) => non_empty(item.get(super::params::BRIEF_PARTS[0]).and_then(Value::as_str))
            .and_then(text_goal_source)
            .or_else(|| text.and_then(text_goal_source)),
    };
    label_for(
        item.get("name").and_then(Value::as_str),
        seat,
        goal.as_deref(),
    )
}

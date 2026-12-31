//! A brief's `Workers:` line, parsed at the brief boundary. The line overrides the playbook's
//! worker defaults. The task tool refuses a seat the line forbids with `no-<seat>`, and a model
//! token names the model that seat runs when the item sets none. Naming seats never narrows who
//! may spawn: a line listing the check seats once refused every explorer and implementer, and
//! Frank units did all reading and edits inline (user request, 2026-11-04).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use frank_settings::task::LaunchPreset;

use super::label::json_label;

const LABEL: &str = "Workers:";
const FORBID: &str = "no-";

/// The policy the first `Workers:` line names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkersLine {
    /// Seats a `no-<seat>` token forbids. The prefix is not part of the seat name.
    pub forbid: BTreeSet<String>,
    /// Model id a `<seat>=<model>` token binds. The item's own `model` wins over this.
    pub models: BTreeMap<String, String>,
    /// One sentence per token that is not a seat token. The token is dropped, so it binds nothing.
    pub dropped: Vec<String>,
}

impl WorkersLine {
    /// The first `Workers:` line outside a fence, or `None` when that line names nothing. A token
    /// that is not `no-<seat>`, `<seat>` or `<seat>=<model>` with `<seat>` a loaded seat name is
    /// dropped and listed in `dropped`, so a prose line binds no seat and says so.
    pub fn parse(text: &str, seats: &[String]) -> Option<Self> {
        let value = first_line(text)?;
        let mut forbid = BTreeSet::new();
        let mut named = false;
        let mut models = BTreeMap::new();
        let mut dropped = Vec::new();
        for token in value.split(',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            if let Some(seat) = token.strip_prefix(FORBID) {
                if seat.is_empty() || seat.contains('=') || !known_seat(seat, seats) {
                    dropped.push(dropped_note(token, seats));
                    continue;
                }
                forbid.insert(seat.to_owned());
                continue;
            }
            if let Some((seat, model)) = token.split_once('=') {
                let seat = seat.trim();
                let model = model.trim();
                if !known_seat(seat, seats) || model.is_empty() {
                    dropped.push(dropped_note(token, seats));
                    continue;
                }
                named = true;
                models.insert(seat.to_owned(), model.to_owned());
                continue;
            }
            if known_seat(token, seats) {
                named = true;
            } else {
                dropped.push(dropped_note(token, seats));
            }
        }
        if forbid.is_empty() && !named && dropped.is_empty() {
            return None;
        }
        Some(Self {
            forbid,
            models,
            dropped,
        })
    }

    /// `Err` when this line refuses `seat`. The text is the refusal `task` returns.
    pub fn refuse(&self, seat: &str) -> Result<(), String> {
        if self.forbid.contains(seat) {
            return Err(format!(
                "Cannot spawn '{seat}'. The brief's Workers: line forbids it."
            ));
        }
        Ok(())
    }

    /// The model the line binds for `seat`, when the item named none.
    pub fn model(&self, seat: &str) -> Option<&str> {
        self.models.get(seat).map(String::as_str)
    }

    /// The seats the line turns off with `no-<seat>`, in name order.
    pub fn forbidden(&self) -> impl Iterator<Item = &str> {
        self.forbid.iter().map(String::as_str)
    }
}

/// Whether `seat` is one of the loaded seat names. This is the only seat-name check Frank makes:
/// the same roster membership `start_child` and the daemon's resolver refuse an unknown seat with.
fn known_seat(seat: &str, seats: &[String]) -> bool {
    seats.iter().any(|known| known == seat)
}

/// The note a dropped token reads as: the token quoted, the grammar stated, and the loaded seats
/// named, so the brief's author sees what the line did not bind.
fn dropped_note(token: &str, seats: &[String]) -> String {
    format!(
        "the Workers: line's token '{token}' is not a seat token, so it was dropped; tokens are `no-<seat>`, \
         `<seat>` or `<seat>=<model>`, and <seat> must name a loaded seat. Loaded seats: {}.",
        seats.join(", ")
    )
}

/// The first `Workers:` line outside a fence. A fence line starts with three backticks or tildes.
fn first_line(text: &str) -> Option<&str> {
    let mut fenced = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        if let Some(value) = line.trim_start().strip_prefix(LABEL) {
            return Some(value.trim());
        }
    }
    None
}

/// A child the lane started, as the daemon's lane row records it. `model` is absent until the
/// child's first model call reports one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildSpawn {
    pub seat: String,
    pub model: Option<String>,
}

/// The `workers:` line `frank lane check` prints, and whether `--strict` should fail on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkersAudit {
    pub line: String,
    pub gap: bool,
}

/// Compare the brief's `Workers:` line with the spawns the lane started. `children` are the daemon
/// rows whose parent is this lane; the transcript supplies the task calls and which of them started
/// a lane. A session header with no `childComposition` is a root chat, not a brief, and carries no
/// policy. A started seat the line forbids is a gap. A bound seat whose recorded model differs from
/// the binding is a gap when no task item for that seat set that model: the item's `model` wins, so
/// a matching item excuses that child. `presets` is the `task.presets` table: a preset an item names
/// fills its seat and model where the item leaves them blank, as the task tool does at spawn.
pub fn audit_transcript(
    text: &str,
    seats: &[String],
    presets: &BTreeMap<String, LaunchPreset>,
    children: &[ChildSpawn],
) -> WorkersAudit {
    if !lane_header(text) {
        return WorkersAudit {
            line: "workers: none (not a lane brief)".to_owned(),
            gap: false,
        };
    }
    let Some(brief) = first_user_text(text) else {
        return WorkersAudit {
            line: "workers: none (the transcript has no user message)".to_owned(),
            gap: false,
        };
    };
    let Some(line) = WorkersLine::parse(&brief, seats) else {
        return WorkersAudit {
            line: "workers: none (the brief names no Workers: line)".to_owned(),
            gap: false,
        };
    };
    let started = started_from_transcript(text, presets);
    let mut gaps = Vec::new();
    let mut forbidden: BTreeSet<&str> = started
        .iter()
        .filter(|spawn| line.forbid.contains(&spawn.seat))
        .map(|spawn| spawn.seat.as_str())
        .collect();
    for child in children {
        if line.forbid.contains(&child.seat) {
            forbidden.insert(child.seat.as_str());
        }
    }
    for seat in &forbidden {
        gaps.push(format!("{seat} spawned though Workers: forbids it"));
    }
    for (seat, bound) in &line.models {
        let ran = children.iter().filter(|child| {
            child.seat == *seat
                && child
                    .model
                    .as_deref()
                    .is_some_and(|model| !models_match(model, bound))
        });
        let mut mismatched: BTreeSet<&str> = BTreeSet::new();
        for child in ran {
            let Some(model) = child.model.as_deref() else {
                continue;
            };
            let excused = started
                .iter()
                .filter(|spawn| {
                    spawn.seat == *seat
                        && spawn
                            .item_model
                            .as_deref()
                            .is_some_and(|item| models_match(model, item))
                })
                .count();
            let same = children
                .iter()
                .filter(|other| other.seat == *seat && other.model.as_deref() == Some(model))
                .count();
            if same > excused {
                mismatched.insert(model);
            }
        }
        for model in mismatched {
            gaps.push(format!("{seat} ran {model}; Workers: binds {seat}={bound}"));
        }
    }
    if gaps.is_empty() {
        let mut text = policy_text(&line);
        if children.is_empty() && !line.models.is_empty() {
            text.push_str("; model unchecked (no child row)");
        }
        WorkersAudit {
            line: format!("workers: ok ({text})"),
            gap: false,
        }
    } else {
        WorkersAudit {
            line: format!("workers: MISSING ({})", gaps.join("; ")),
            gap: true,
        }
    }
}

/// A bare catalog id and the lane row's `provider/id` name the same row. `Catalog::find` accepts
/// a bare id that names one row, and the daemon records `provider/id`. Two provider-qualified ids
/// match only when they are the same string.
pub(super) fn models_match(recorded: &str, bound: &str) -> bool {
    if recorded == bound {
        return true;
    }
    match (recorded.rsplit_once('/'), bound.rsplit_once('/')) {
        (Some((_, id)), None) => id == bound,
        (None, Some((_, id))) => id == recorded,
        _ => false,
    }
}

fn policy_text(line: &WorkersLine) -> String {
    let mut parts = Vec::new();
    if !line.forbid.is_empty() {
        parts.push(format!(
            "forbids {}",
            line.forbid.iter().cloned().collect::<Vec<_>>().join(",")
        ));
    }
    if !line.models.is_empty() {
        let binds: Vec<String> = line
            .models
            .iter()
            .map(|(seat, model)| format!("{seat}={model}"))
            .collect();
        parts.push(format!("binds {}", binds.join(",")));
    }
    if parts.is_empty() {
        "names no forbid and no model".to_owned()
    } else {
        parts.join("; ")
    }
}

struct Started {
    seat: String,
    item_model: Option<String>,
}

struct TaskItemSeen {
    label: String,
    seat: String,
    model: Option<String>,
}

/// `false` when the session header is present and records no `childComposition`. A file with no
/// header is treated as a lane transcript: `frank lane check` is given one.
fn lane_header(text: &str) -> bool {
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("session") {
            continue;
        }
        return value
            .get("childComposition")
            .is_some_and(|composition| !composition.is_null());
    }
    true
}

fn first_user_text(text: &str) -> Option<String> {
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let message = value.get("message")?;
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let text = text_of(message.get("content"));
        if !text.is_empty() {
            return Some(text);
        }
    }
    None
}

fn text_of(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// Task items whose tool result lists a started lane. The child id is `{owner}.{label}` or that
/// plus `-<n>`, and `label` is the item's `name`, its goal-derived label, or its seat.
fn started_from_transcript(text: &str, presets: &BTreeMap<String, LaunchPreset>) -> Vec<Started> {
    let mut calls: BTreeMap<String, Vec<TaskItemSeen>> = BTreeMap::new();
    let mut results: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(message) = value.get("message") else {
            continue;
        };
        match message.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                for part in message
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if part.get("type").and_then(Value::as_str) != Some("toolCall") {
                        continue;
                    }
                    if part.get("name").and_then(Value::as_str) != Some("task") {
                        continue;
                    }
                    let Some(id) = part.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    calls.insert(id.to_owned(), items_of(part.get("arguments"), presets));
                }
            }
            Some("toolResult")
                if message.get("toolName").and_then(Value::as_str) == Some("task") =>
            {
                if let Some(id) = message.get("toolCallId").and_then(Value::as_str) {
                    results.push((id.to_owned(), text_of(message.get("content"))));
                }
            }
            _ => {}
        }
    }
    let mut started = Vec::new();
    for (id, body) in results {
        let Some(items) = calls.get(&id) else {
            continue;
        };
        // Match in result-row order against item order: the spawn result lists one row
        // per item in item order, `lane: null` for a refused one, so row k is item k.
        // Invariant: rows are emitted in spawn/item order, so a row whose tail
        // dup-matches its positionally aligned item attributes to that item even when a
        // later item bears the exact tail. That aligned explanation wins over a later
        // exact match; without it, the X, X, X-2 allocation (owner.X, owner.X-2,
        // owner.X-2-2) would steal row 2 (tail X-2) for item 3 (exact X-2), dropping
        // item 2 and row 3. A refused (or id-less) row still consumes its aligned item
        // (and its would-be id), so a later started row cannot be attributed to it: the
        // old lane:null-filtered, exact-first matching attributed a second `probe`'s
        // started id to the refused first `probe`. The label still gates the aligned
        // match, and a row whose id does not match its aligned item falls back to the
        // old exact-then-dup search over untaken items (`id_matches_dup` keeps requiring
        // that no item bears the exact tail), consuming nothing on a miss.
        let rows = started_rows(&body);
        let mut taken = vec![false; items.len()];
        for (row_index, row) in rows.iter().enumerate() {
            let Some(child_id) = row.get("id").and_then(Value::as_str) else {
                if row_index < items.len() {
                    taken[row_index] = true;
                }
                continue;
            };
            let refused = row.get("lane").is_none_or(Value::is_null);
            if refused {
                if row_index < items.len() {
                    taken[row_index] = true;
                }
                continue;
            }
            let aligned = row_index < items.len()
                && !taken[row_index]
                && (id_tail(child_id) == items[row_index].label
                    || id_tail(child_id)
                        .strip_prefix(items[row_index].label.as_str())
                        .is_some_and(|rest| {
                            rest.starts_with('-')
                                && !rest[1..].is_empty()
                                && rest[1..].chars().all(|c| c.is_ascii_digit())
                        }));
            let index = if aligned {
                Some((row_index, &items[row_index]))
            } else {
                let exact = items
                    .iter()
                    .enumerate()
                    .find(|(index, item)| !taken[*index] && id_tail(child_id) == item.label);
                exact.or_else(|| {
                    items.iter().enumerate().find(|(index, item)| {
                        !taken[*index] && id_matches_dup(child_id, &item.label)
                    })
                })
            };
            if let Some((index, _)) = index {
                taken[index] = true;
                started.push(Started {
                    seat: items[index].seat.clone(),
                    item_model: items[index].model.clone(),
                });
            }
        }
    }
    started
}

fn items_of(
    arguments: Option<&Value>,
    presets: &BTreeMap<String, LaunchPreset>,
) -> Vec<TaskItemSeen> {
    let Some(tasks) = arguments
        .and_then(|value| value.get("tasks"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    tasks
        .iter()
        .map(|item| {
            // Blank tests trim, as `TaskItem::with_preset` does. The seat is kept raw, as `agent_of` keeps it at
            // spawn; the model is kept trimmed, as `model_of` passes it on.
            let preset = item
                .get("preset")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .and_then(|name| presets.get(name));
            let own_seat = item
                .get("agent")
                .and_then(Value::as_str)
                .filter(|seat| !seat.is_empty());
            let preset_seat = preset
                .and_then(|preset| preset.agent.as_deref())
                .filter(|seat| !seat.trim().is_empty());
            let seat = match own_seat.filter(|seat| !seat.trim().is_empty()) {
                Some(seat) => seat,
                None => preset_seat.or(own_seat).unwrap_or(super::DEFAULT_AGENT),
            }
            .to_owned();
            TaskItemSeen {
                // The same derivation the spawn used: explicit name, else goal-derived, else seat,
                // so `id_tail`/`id_matches_dup` below match the id the spawn actually allocated.
                label: json_label(item, &seat),
                seat,
                model: item
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                    .or_else(|| {
                        preset
                            .and_then(|preset| preset.model.as_deref())
                            .map(str::trim)
                            .filter(|model| !model.is_empty())
                    })
                    .map(str::to_owned),
            }
        })
        .collect()
}

/// The `Spawned children` rows a task result reports, or none.
fn started_rows(text: &str) -> Vec<Value> {
    let Some(rest) = text.split("Spawned children: ").nth(1) else {
        return Vec::new();
    };
    let json = rest
        .split(". Refused")
        .next()
        .unwrap_or(rest)
        .split("\nNotes:")
        .next()
        .unwrap_or(rest);
    match serde_json::from_str::<Value>(json.trim()) {
        Ok(Value::Array(rows)) => rows,
        _ => Vec::new(),
    }
}

/// The lane ids the task results of a transcript report started, in order.
pub fn started_lanes(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|value| value.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|value| value.get("message").cloned())
        .filter(|message| {
            message.get("role").and_then(Value::as_str) == Some("toolResult")
                && message.get("toolName").and_then(Value::as_str) == Some("task")
        })
        .flat_map(|message| started_rows(&text_of(message.get("content"))))
        .filter_map(|row| row.get("lane").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

/// The part of a child id after the last `.`: `{owner}.{label}` or `{owner}.{label}-<n>`.
fn id_tail(id: &str) -> &str {
    id.rsplit_once('.').map(|(_, tail)| tail).unwrap_or(id)
}

/// A duplicate id `label-<digits>` matches `label` only when no item is named that exact tail.
/// An earlier item named `probe` must not take the started id `probe-2`.
fn id_matches_dup(id: &str, label: &str) -> bool {
    let tail = id_tail(id);
    tail.strip_prefix(label).is_some_and(|rest| {
        rest.starts_with('-')
            && !rest[1..].is_empty()
            && rest[1..].chars().all(|c| c.is_ascii_digit())
    })
}


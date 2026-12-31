//! Daemon-backed Agents tab view derivations.
//!
//! The Agents tab renders the nested `root -> Frank units -> workers` tree the daemon
//! answers on its `agent_tree` op. `super::agent_subscribe` folds those wire
//! rows into `super::agents::Node`s; the folding is per-row. This module holds
//! the view-side arithmetic that needs the whole tree rather than one node:
//! the `Σ` total a lane row shows, the descendant total a batch row shows, and
//! the model a batch row reports.
//!
//! The wire rows carry `cached_tokens` and `action`. `action` stays on the node
//! and the wide row shows it; `cached_tokens` does not: it is a subset of the
//! input count, is never displayed, and has no `Node` field, so it lives only
//! on `crate::agent_tree_row::AgentTreeRow`. The per-row `tokens` value is the
//! TOTAL (input + output) only.

use super::agents::{Kind, Node};

/// Sum of every descendant worker's TOTAL tokens (input + output).
///
/// A worker's own total is the only per-row total on the wire, so summing the
/// leaves counts each token exactly once even when batches nest inside lanes.
/// A childless node falls back to its own total. This is the basis of a batch
/// row's value, not a lane's `Σ` (see `sum_label`).
pub(super) fn descendant_tokens(node: &Node) -> u64 {
    if node.kind == Kind::Worker || node.kids.is_empty() {
        return parse_tokens(&node.tokens);
    }
    node.kids.iter().map(descendant_tokens).sum()
}

/// The `Σ` a batch row shows: its members' token total, `-` when the members total zero.
pub(super) fn batch_sum_label(node: &Node) -> String {
    match descendant_tokens(node) {
        0 => "-".into(),
        total => sum_text(Some(total)),
    }
}

/// The `Σ <total>` value a lane row shows: the lane's OWN total, not its
/// descendants' (agents-tree.py:204, mock line 8 `Σ 53.4k`). The own total is
/// run through `compact_count`, which trims a zero decimal exactly as the
/// mock's Σ column does (`1m`, `612k`). A zero total renders as bare `0`; an
/// empty total is unknown and renders the `-` marker.
pub(super) fn sum_label(node: &Node) -> String {
    sum_text((!node.tokens.trim().is_empty()).then(|| parse_tokens(&node.tokens)))
}

/// The `Σ` text of a token total: `-` when the total is unknown, a bare `0` when it is measured zero.
pub fn sum_text(total: Option<u64>) -> String {
    match total {
        None => "-".into(),
        Some(0) => "0".into(),
        Some(total) => format!("Σ {}", compact_count(total)),
    }
}

/// Model a row reports. A batch has no model of its own on the wire, so it
/// borrows the first model any of its workers carries.
pub(super) fn row_model(node: &Node) -> String {
    if node.kind != Kind::Batch || !node.model.is_empty() {
        return node.model.clone();
    }
    walk_model(&node.kids).unwrap_or_default()
}

fn walk_model(nodes: &[Node]) -> Option<String> {
    for node in nodes {
        if !node.model.is_empty() {
            return Some(node.model.clone());
        }
        if let Some(found) = walk_model(&node.kids) {
            return Some(found);
        }
    }
    None
}

/// `53.4k` / `1m` / `612k` — one decimal, with a trailing `.0` trimmed, the way
/// the mock renders the Σ column.
fn compact_count(value: u64) -> String {
    let (scaled, unit) = if value >= 1_000_000 {
        (value as f64 / 1_000_000.0, "m")
    } else if value >= 1_000 {
        (value as f64 / 1_000.0, "k")
    } else {
        return value.to_string();
    };
    let text = format!("{scaled:.1}");
    let trimmed = text.strip_suffix(".0").unwrap_or(text.as_str());
    format!("{trimmed}{unit}")
}

/// Inverse of `super::agent_subscribe::compact_count`, exact for the compact
/// forms the wire produces.
fn parse_tokens(text: &str) -> u64 {
    let value = text.trim();
    let (number, multiplier) = match value.chars().last() {
        Some('k' | 'K') => (&value[..value.len() - 1], 1_000.0),
        Some('m' | 'M') => (&value[..value.len() - 1], 1_000_000.0),
        _ => (value, 1.0),
    };
    (number.parse::<f64>().unwrap_or(0.0) * multiplier).round() as u64
}


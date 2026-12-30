//! Pure time helpers for the Sessions tab. Every function takes the clock as an
//! argument, so the tab's output is a function of the document and `now_ms`.

use std::time::{Duration, UNIX_EPOCH};

use frank_panel_wire::SessionPhase;

/// A heading the Sessions tab draws over a run of rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    /// The phase is anything but idle or unloaded: a turn, a wait, a question or a fault.
    Active,
    /// Not running, and its last activity is before today.
    Idle,
    /// Not running, and its last activity is today.
    EarlierToday,
}

fn local(ms: u64) -> chrono::DateTime<chrono::Local> {
    chrono::DateTime::<chrono::Local>::from(UNIX_EPOCH + Duration::from_millis(ms))
}

/// Whether the activity falls on today's local calendar date.
pub fn is_today(activity_ms: u64, now_ms: u64) -> bool {
    local(activity_ms).date_naive() == local(now_ms).date_naive()
}

/// The group a row sits under, from its phase and its last activity.
pub fn group(state: SessionPhase, activity_ms: u64, now_ms: u64) -> Group {
    match state {
        SessionPhase::Idle | SessionPhase::Unloaded if is_today(activity_ms, now_ms) => {
            Group::EarlierToday
        }
        SessionPhase::Idle | SessionPhase::Unloaded => Group::Idle,
        _ => Group::Active,
    }
}

/// How long ago the session last had activity, in the donor's wording.
pub fn age_text(activity_ms: u64, now_ms: u64) -> String {
    let age = Duration::from_millis(now_ms.saturating_sub(activity_ms));
    if age < Duration::from_secs(60) {
        "just now".to_owned()
    } else if age < Duration::from_secs(3600) {
        format!("{}m ago", age.as_secs() / 60)
    } else if age < Duration::from_secs(86_400) {
        format!("{}h ago", age.as_secs() / 3600)
    } else {
        format!("{}d ago", age.as_secs() / 86_400)
    }
}

/// Characters of a session id the Sessions tab shows at least: what `frank --session` takes as an
/// id prefix.
const MIN_ID_CHARS: usize = 8;

/// How many leading characters tell every listed id apart, at least `MIN_ID_CHARS`. Two ids that
/// share a long prefix, as ids made in the same minute do, each need the characters past it.
pub fn id_prefix_len<'a>(ids: impl Iterator<Item = &'a str> + Clone) -> usize {
    let longest = ids.clone().map(|id| id.chars().count()).max().unwrap_or(0);
    (MIN_ID_CHARS..longest)
        .find(|len| {
            let mut seen = std::collections::HashSet::new();
            ids.clone().all(|id| seen.insert(id_prefix(id, *len)))
        })
        .unwrap_or(longest.max(MIN_ID_CHARS))
}

/// The first `len` characters of a session id.
pub fn id_prefix(id: &str, len: usize) -> &str {
    id.char_indices().nth(len).map_or(id, |(end, _)| &id[..end])
}

pub fn heading(group: Group) -> &'static str {
    match group {
        Group::Active => "active",
        Group::Idle => "idle",
        Group::EarlierToday => "earlier today",
    }
}

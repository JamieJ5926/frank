//! Ordering and paging helpers for `frank lane list` and `frank lane show --report`.

use frank_rpc::protocol::LaneRow;
use frank_types::LaneState;

/// Numeric suffix of a lane id such as `lane-example` -> `Some(35785)`.
fn lane_numeric_id(id: &str) -> Option<u64> {
    id.rsplit('-').next()?.parse::<u64>().ok()
}

/// Orders lanes with running lanes first, then newest first (by numeric lane id descending,
/// falling back to `settled_at` descending and id descending).
pub(crate) fn sort_lanes_newest_first(lanes: &mut [LaneRow]) {
    lanes.sort_by(|a, b| {
        let a_running = u8::from(a.state != LaneState::Running);
        let b_running = u8::from(b.state != LaneState::Running);
        a_running
            .cmp(&b_running)
            .then_with(|| lane_numeric_id(&b.lane).cmp(&lane_numeric_id(&a.lane)))
            .then_with(|| b.settled_at.cmp(&a.settled_at))
            .then_with(|| b.lane.cmp(&a.lane))
    });
}

/// Returns one page of a sorted lane list. `effective_limit == 0` means no cap.
pub(crate) fn page_lanes(
    lanes: Vec<LaneRow>,
    offset: usize,
    effective_limit: usize,
) -> Vec<LaneRow> {
    let iter = lanes.into_iter().skip(offset);
    if effective_limit == 0 {
        iter.collect()
    } else {
        iter.take(effective_limit).collect()
    }
}

/// Filter arguments passed to `frank lane list`, echoed into the next-page footer command.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ListFilterArgs<'a> {
    pub state: Option<&'a str>,
    pub seat: Option<&'a str>,
    pub project: Option<&'a str>,
}

/// Formats a shell-safe argument value, quoting only when it contains whitespace or shell metacharacters.
fn format_cli_arg(value: &str) -> String {
    if value.is_empty()
        || value.chars().any(|c| {
            c.is_whitespace() || matches!(c, '\'' | '"' | '\\' | '$' | '`' | '&' | '|' | ';' | '(' | ')' | '<' | '>' | '*' | '?' | '[')
        })
    {
        format!("'{}'", value.replace('\'', "'\\''"))
    } else {
        value.to_owned()
    }
}

/// Footer line for a paged `frank lane list`, or `None` when every row was shown from offset 0.
pub(crate) fn lane_list_page_footer(
    total: usize,
    shown: usize,
    offset: usize,
    effective_limit: usize,
    filters: &ListFilterArgs<'_>,
) -> Option<String> {
    if offset > 0 && offset >= total {
        return Some(format!("offset {offset} is past the end: {total} lanes"));
    }
    if total == 0 || (offset == 0 && shown >= total) {
        return None;
    }
    let start = if shown == 0 { offset } else { offset + 1 };
    let end = offset + shown;
    let remaining = total.saturating_sub(end);
    if remaining > 0 {
        let mut next = String::from("frank lane list");
        if let Some(state) = filters.state {
            next.push_str(" --state ");
            next.push_str(&format_cli_arg(state));
        }
        if let Some(seat) = filters.seat {
            next.push_str(" --seat ");
            next.push_str(&format_cli_arg(seat));
        }
        if let Some(project) = filters.project {
            next.push_str(" --project ");
            next.push_str(&format_cli_arg(project));
        }
        next.push_str(&format!(" --offset {end} --limit {effective_limit}"));
        Some(format!(
            "showing {start}..{end} of {total} lanes ({remaining} more; next: {next})"
        ))
    } else {
        Some(format!("showing {start}..{end} of {total} lanes"))
    }
}

/// Slices `text` by byte `offset` and `effective_limit` (`0` = no cap) on UTF-8 char boundaries.
/// Returns `(slice, start_byte, end_byte, remaining_bytes)`.
pub(crate) fn slice_report_page(
    text: &str,
    offset: usize,
    effective_limit: usize,
) -> (&str, usize, usize, usize) {
    let total = text.len();
    let mut start = offset.min(total);
    while start < total && !text.is_char_boundary(start) {
        start += 1;
    }
    let end = if effective_limit == 0 || start >= total {
        total
    } else {
        let mut candidate = start.saturating_add(effective_limit).min(total);
        while candidate > start && !text.is_char_boundary(candidate) {
            candidate -= 1;
        }
        if candidate == start {
            text[start..]
                .chars()
                .next()
                .map_or(start, |ch| start + ch.len_utf8())
        } else {
            candidate
        }
    };
    let remaining = total.saturating_sub(end);
    (&text[start..end], start, end, remaining)
}

/// Footer line for a capped `frank lane show LANE --report`, or `None` when no bytes remain.
pub(crate) fn report_page_footer(
    lane: &str,
    start: usize,
    end: usize,
    total: usize,
    remaining: usize,
    effective_limit: usize,
) -> Option<String> {
    if remaining == 0 {
        return None;
    }
    Some(format!(
        "--- {remaining} bytes remaining (showing {start}..{end} of {total} bytes; next: frank lane show {lane} --report --offset {end} --limit {effective_limit}) ---"
    ))
}


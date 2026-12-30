//! The mail section of the panel document: hub mail addressed to the root, read from the hub ring the
//! IRC tab reads. The lane receipts and outage notices are not in it yet (see the decided gaps).

use std::cmp::Reverse;

use frank_panel_wire::{IrcMessage, LaneInfo, MailLine, MailView};

/// The delivered hub messages to `root`, newest first, as the panel's mail. `None` when there are none.
pub fn view(
    irc: &[IrcMessage],
    lanes: &[LaneInfo],
    root: &str,
    excerpt_chars: usize,
) -> Option<MailView> {
    let mut rows: Vec<&IrcMessage> = irc
        .iter()
        .filter(|message| message.to == root && message.delivered)
        .collect();
    if rows.is_empty() {
        return None;
    }
    rows.sort_by_key(|message| Reverse(message.ts_ms));
    Some(MailView {
        items: rows
            .into_iter()
            .map(|message| MailLine {
                id: message.id.clone(),
                from: Some(message.from.clone()),
                from_label: super::lane_label(lanes, &message.from),
                from_lane: lanes.iter().any(|lane| lane.id == message.from),
                text: frank_tools_lanes::msg::excerpt(&message.body, excerpt_chars),
                time_ms: message.ts_ms,
                read: None,
            })
            .collect(),
    })
}


use std::path::Path;

use frank_panel_wire::{QueueItemView, QueueKind};
use frank_types::now_ms;

use crate::build_slots;
use crate::registry::Registry;

/// The Queue tab's rows, in display order: each loaded chat's steering then its follow-ups, then each
/// turn waiting for a running slot, each lane waiting on its group's admission semaphore, and each
/// build waiting for a build slot. A wait's age is the time since it began.
pub fn waiting_items(
    registry: &Registry,
    lane_waits: &[(String, u64)],
    build_tickets: &[build_slots::Ticket],
) -> Vec<QueueItemView> {
    let now = now_ms();
    let mut items = Vec::new();
    for entry in registry.loaded_entries() {
        let Some(chat) = entry.chat() else {
            continue;
        };
        let (steering, follow_up) = chat.queued_texts();
        let session = entry.id();
        items.extend(steering.into_iter().map(|text| QueueItemView {
            kind: QueueKind::Steering,
            text: format!("{session} · {text}"),
        }));
        items.extend(follow_up.into_iter().map(|text| QueueItemView {
            kind: QueueKind::FollowUp,
            text: format!("{session} · {text}"),
        }));
    }
    for entry in registry.queued_entries() {
        if let Some(since) = entry.queued_at_ms() {
            items.push(QueueItemView {
                kind: QueueKind::DaemonTurn,
                text: format!("daemon · {} · {}", entry.id(), age(now, since)),
            });
        }
    }
    for (lane, since) in lane_waits {
        items.push(QueueItemView {
            kind: QueueKind::Lane,
            text: format!("lane · {lane} · {}", age(now, *since)),
        });
    }
    for ticket in build_tickets {
        items.push(QueueItemView {
            kind: QueueKind::BuildSlot,
            text: format!("build · {} · {}", ticket.holder, age(now, ticket.since_ms)),
        });
    }
    items
}

/// The age of a wait for the Queue tab: `{n}s` under a minute, `{m}m{s:02}s` under an hour, else
/// `{h}h{m:02}m`.
fn age(now: u64, since: u64) -> String {
    let secs = now.saturating_sub(since) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, secs % 3600 / 60)
    }
}

/// The number of builds waiting for a build slot in `dir`: the live tickets `build_slots` reads.
pub(crate) fn build_slot_waiting(dir: &Path) -> usize {
    build_slots::live_tickets(dir).len()
}

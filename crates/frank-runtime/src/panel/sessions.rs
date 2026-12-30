use frank_panel_wire::{SessionPhase, SessionRowView};

use frank_session::session::SessionListing;

pub(super) fn sessions_section(
    listings: &[SessionListing],
    shown: usize,
    current: Option<&str>,
    phase: SessionPhase,
) -> Option<Vec<SessionRowView>> {
    let rows: Vec<SessionRowView> = listings
        .iter()
        .take(shown)
        .map(|listing| SessionRowView {
            id: listing.id.clone(),
            name: listing.name.clone(),
            first_message: {
                let own = crate::own_text(&listing.first_message);
                (!own.is_empty()).then(|| own.replace('\n', " "))
            },
            // Only the session the chat runs in carries the live phase; the others are idle.
            state: if current == Some(listing.id.as_str()) {
                phase
            } else {
                SessionPhase::Idle
            },
            last_event_ms: listing.activity_ms,
            message_count: Some(listing.message_count as u64),
            project: listing.project.clone(),
            repo_dir: None,
            model: None,
            tokens: None,
            cost_nano_usd: None,
            children: 0,
            asking: false,
            build: None,
            root: None,
        })
        .collect();
    (!rows.is_empty()).then_some(rows)
}

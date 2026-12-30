//! The panel document's live asks as the Work tab's ASKS block. The daemon publishes them from
//! every loaded root chat's ask list, so asks that rest while agents run stay in sight.

use frank_panel_wire::AskRowView;
use frank_sidebar::ask_live::{self, Ask};

use super::super::Ui;

pub(super) fn publish(ui: &Ui<'_>) {
    let Some(document) = ui.document.as_ref() else {
        return;
    };
    publish_rows(document.asks.as_deref().unwrap_or_default());
}

/// `frank panel` has no chat document; its feed hands the daemon's ask rows here too.
pub(crate) fn publish_rows(rows: &[AskRowView]) {
    ask_live::publish(
        rows.iter()
            .map(|row| Ask {
                text: row.text.clone(),
                phase: row.phase.clone(),
                times_asked: row.times_asked,
                note: row.note.clone(),
                chat: row.chat.clone(),
            })
            .collect(),
    );
}

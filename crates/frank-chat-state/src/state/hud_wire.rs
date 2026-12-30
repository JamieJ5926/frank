//! The wire inbox and mail views as the HUD draws them.

use frank_panel_wire::{InboxView, MailView};

/// The HUD's inbox view from the wire value: the open items with the fields the HUD draws. The counts
/// and the settled items are not carried over.
pub(super) fn hud_inbox(inbox: &InboxView) -> frank_tui_chat::hud::InboxView {
    frank_tui_chat::hud::InboxView {
        items: inbox
            .items
            .iter()
            .map(|line| frank_tui_chat::hud::InboxLine {
                id: line.id.clone(),
                kind: line.kind.clone(),
                title: line.title.clone(),
                urgent: line.urgent,
                options: line.options.clone(),
                default_option: line.default_option.clone(),
            })
            .collect(),
    }
}

/// The HUD's mail view from the wire value. The chat draws no mail fields, so the view is empty.
pub(super) fn hud_mail(_mail: &MailView) -> frank_tui_chat::hud::MailView {
    frank_tui_chat::hud::MailView {}
}

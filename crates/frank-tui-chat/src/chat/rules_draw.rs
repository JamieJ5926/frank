//! The card rows and height the transcript painter takes for a tool card. A Rules card the look hides
//! (`panel.rulesCard` off, or every rule on it has its own card) draws no rows and no height, and a Decisions card the look hides
//! (`chat.showDecisions` off) draws none either; every other card is the tool card's own.

use super::look::Look;
use super::model::{CardBody, ToolCard};
use super::selection::Row;
use super::tool_card;

pub(super) fn hidden(card: &ToolCard, look: &Look) -> bool {
    match card.body {
        CardBody::Rules(ref rows) => !look.rules_card || rows.iter().all(|row| row.count == row.stops),
        CardBody::Decisions(_) => !look.show_decisions,
        _ => false,
    }
}

/// The rows `card` draws at `width`; none when the look hides its card.
pub fn card_rows(card: &ToolCard, look: &Look, expanded: bool, width: u16) -> Vec<Row> {
    if hidden(card, look) {
        return Vec::new();
    }
    tool_card::card_rows(card, look, expanded, width)
}

/// The height `card` takes at `width`; zero when the look hides its card.
pub fn card_height(card: &ToolCard, look: &Look, expanded: bool, width: u16) -> usize {
    if hidden(card, look) {
        return 0;
    }
    tool_card::card_height(card, look, expanded, width)
}

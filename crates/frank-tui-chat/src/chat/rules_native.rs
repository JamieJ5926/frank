//! The native surface's entry filter for the Rules card: a Rules card the look hides (`panel.rulesCard` off) is
//! left out of the native tree, as the terminal chat draws no box for it.

use super::look::Look;
use super::model::Entry;
use super::rules_draw;

/// Whether `entry` is a Rules card the look hides, so the native tree leaves it out.
pub(super) fn hidden(entry: &Entry, look: &Look) -> bool {
    matches!(entry, Entry::Tool(card) if rules_draw::hidden(card, look))
}


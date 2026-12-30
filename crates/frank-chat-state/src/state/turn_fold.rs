//! Which turn a transcript row belongs to, for classic's turn fold. A harness message opens a turn
//! when none is open: the turn's machinery folds to one row up to the end of its reply, while the
//! assistant's reply text always draws plain. Thinking follows its own expand setting and key, so
//! a harness turn never folds it either. A message the user types opens their own turn, which folds
//! nothing. Live and replayed rows follow the same rules.

use super::*;

/// The turn the rows being added belong to.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnOwner {
    /// No turn is open, so rows draw as they always did.
    #[default]
    Idle,
    /// The user's message opened the turn, so nothing in it folds.
    User,
    /// A harness message opened the turn. `opened` is set once the turn's first row is drawn.
    Harness { opened: bool },
}

impl TurnOwner {
    /// A message the user typed starts their turn, also while a harness turn runs.
    pub(super) fn user(&mut self) {
        *self = Self::User;
    }

    /// A harness message opens a turn when none is open; it joins the open turn otherwise.
    pub(super) fn harness(&mut self) {
        if *self == Self::Idle {
            *self = Self::Harness { opened: false };
        }
    }

    /// A round Frank starts on its own opens a harness turn of its own, also when the rows before it
    /// left theirs open.
    pub(super) fn round(&mut self) {
        *self = Self::Harness { opened: false };
    }

    /// The turn ends with its reply.
    pub(super) fn end(&mut self) {
        *self = Self::Idle;
    }

    /// The fold of the next row added: the first row of a harness turn opens it with no folded tool
    /// rows counted yet, the rest are its members. Rows of an idle or user turn draw plain.
    pub(super) fn next_fold(&mut self) -> TurnFold {
        match self {
            Self::Idle | Self::User => TurnFold::Plain,
            Self::Harness { opened } if *opened => TurnFold::Member,
            Self::Harness { opened } => {
                *opened = true;
                TurnFold::Opener { tools: 0 }
            }
        }
    }

    /// The fold of a row holding `entry`: the assistant's reply text always draws plain, so the
    /// harness fold never hides what it wrote, and thinking draws plain too because it follows its
    /// own expand setting and key, never folded by a harness turn; a round's hand-over draws plain
    /// so the reply still shows it; an empty interrupted marker and every other row follow
    /// `next_fold`.
    pub(super) fn fold_of(&mut self, entry: &Entry) -> TurnFold {
        match entry {
            Entry::Assistant { text, .. } if !text.is_empty() => TurnFold::Plain,
            Entry::Thinking { .. } | Entry::Handover { .. } => TurnFold::Plain,
            _ => self.next_fold(),
        }
    }
}

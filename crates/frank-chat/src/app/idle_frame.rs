//! The idle loop's frame scheduling for child and tail wakes: one coalesced draw a frame later,
//! publishing the panel at most once per sample interval, so a child settlement burst cannot
//! take a full panel snapshot on every frame.

use frank_panel_wire::SessionPhase;
use frank_tui::fx::CardLoop;
use std::time::{Duration, Instant};

/// What an idle draw at the coalesced due time should do about the panel.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum IdleDraw {
    /// No child wake is pending: render only.
    RenderOnly,
    /// A child wake is pending and the panel is due: publish now.
    PublishNow,
    /// A child wake is pending but the sample interval has not elapsed: render only and hold
    /// the publish for the panel deadline. The caller sets `feed_held`, which is what arms
    /// `panel_deadline` at `last + sample` (panel.rs); without it a settled child in an
    /// otherwise quiet chat would strand the held state unpublished.
    HeldForDeadline,
}

/// The idle loop's coalesced frame state. Pure over explicit `Instant`s, like
/// `redial_deadline` in `app/redial.rs`.
#[derive(Debug, Default)]
pub(super) struct IdleFrame {
    due_at: Option<Instant>,
    pending_publish: bool,
}

impl IdleFrame {
    /// A child wake: ask for a panel publish on the next coalesced draw, armed one frame out.
    /// An already-armed due time does not move, preserving the coalescing.
    pub(super) fn on_child_wake(&mut self, now: Instant, frame: Duration) {
        self.pending_publish = true;
        self.due_at.get_or_insert(now + frame);
    }

    /// A task tail poll that grew: arm the coalesced draw only, without asking to publish.
    pub(super) fn on_tail_poll(&mut self, now: Instant, frame: Duration) {
        self.due_at.get_or_insert(now + frame);
    }

    /// The armed draw time, if any.
    pub(super) fn due_at(&self) -> Option<Instant> {
        self.due_at
    }

    pub(super) fn pending_publish(&self) -> bool {
        self.pending_publish
    }

    /// The coalesced draw fires: decide whether the pending child state publishes now or is
    /// held for the panel deadline at `last_publish + sample`. A held publish does not re-arm
    /// `due_at`; the deadline arm delivers it when the sample elapses.
    pub(super) fn on_draw(
        &mut self,
        now: Instant,
        last_publish: Option<Instant>,
        sample: Duration,
        shown_or_phase_changed: bool,
    ) -> IdleDraw {
        self.due_at = None;
        if !self.pending_publish {
            return IdleDraw::RenderOnly;
        }
        if shown_or_phase_changed
            || last_publish.is_none_or(|last| now >= last + sample)
        {
            self.pending_publish = false;
            IdleDraw::PublishNow
        } else {
            IdleDraw::HeldForDeadline
        }
    }

    /// The panel-deadline arm already delivered the held state, so nothing remains pending.
    pub(super) fn on_deadline_publish(&mut self) {
        self.pending_publish = false;
    }

    /// Another path already published the current roster (a feed snapshot, a forced publish, a
    /// turn end), so a held child wake no longer has anything unpublished to deliver. Clearing
    /// here keeps it from firing a redundant snapshot a sample later.
    pub(super) fn on_snapshot_published(&mut self) {
        self.pending_publish = false;
    }

    /// Re-arm the held wake after `publish_panel`'s due gate rejected the `PublishNow` attempt:
    /// the roster was not delivered, so the wake must not be dropped. The draw is not re-armed;
    /// the caller sets `feed_held`, which delivers it at the panel deadline.
    pub(super) fn on_publish_rejected(&mut self) {
        self.pending_publish = true;
    }
}

/// Whether `publish_panel` actually took a snapshot: `panel_last` moved. A rejected call leaves
/// it untouched, so the caller restores the held wake instead of dropping it.
pub(super) fn published_since(
    last: Option<(Instant, SessionPhase)>,
    before: Option<(Instant, SessionPhase)>,
) -> bool {
    last.map(|(at, _)| at) != before.map(|(at, _)| at)
}

/// The next frame a live effect paints: the sidebar's surface effect (`sidebar`) or a tool card's
/// loop. `None` when none is live, which arms no timer.
pub(super) fn fx_deadline(sidebar: Option<Instant>, loops: &[(String, CardLoop)]) -> Option<Instant> {
    let now = Instant::now();
    let cards = loops
        .iter()
        .filter(|(_, card)| !card.is_done())
        .map(|(_, card)| card.next_tick(now))
        .min();
    [sidebar, cards].into_iter().flatten().min()
}

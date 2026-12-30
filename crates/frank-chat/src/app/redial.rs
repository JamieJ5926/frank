//! The redial deadline of a cut connection. The idle loop sets it once and only clears it when the link is up, so a
//! wake that is not the redial's own (a feed document, a key, a look poll) does not push the redial back.

use std::time::Duration;

use tokio::time::Instant;

/// Sets `deadline` to `now + delay` on the first pass that sees a cut, keeps it on later cut passes, and clears it
/// once the link is up.
pub(in crate::app) fn redial_deadline(deadline: &mut Option<Instant>, cut: bool, now: Instant, delay: Duration) {
    if cut {
        deadline.get_or_insert(now + delay);
    } else {
        *deadline = None;
    }
}


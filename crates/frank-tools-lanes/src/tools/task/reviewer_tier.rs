//! The reviewer tier of the review hold: the newest counted reviewer verdict per model gates a head.
//!
//! A newer PASS supersedes an older FAIL from the same model, and a different model never
//! supersedes. Within a model the winner is decided by settle time (`started + duration_ms`
//! when both are present, else `started`, else 0), then the numeric child id, then the id
//! string, then lane; on exact key equality the later-scanned child wins. A still-running
//! child never supersedes a completed counted verdict for its model: it wins only when its
//! model has no completed counted verdict, so `pass_of` still refuses it. Only counted
//! verdicts compete (completed PASS/FAIL/FINDINGS, bare FINDINGS counted; see
//! `review_facts`): BLOCKED and no-word neither count nor supersede an older counted
//! verdict. A child with no model keys uniquely per
//! lane, so it supersedes only a same-lane child. Mirrors the per-model grouping in
//! `frank_archive::session_archive::head_review_outcome` and `tools/review-ready.py`.

use frank_archive::child_ledger::ChildEntry;

use super::review_facts::counted_word;

/// One winner per model among `children` (the hold's candidates, already filtered by
/// `counts_for_hold`), in the order their model key first appeared. A completed counted
/// verdict beats any non-counted child for its model; among counted children (or among
/// non-counted ones, when a model has no counted verdict) the settle-order key decides
/// (see the module doc). The returned winner is then judged by `pass_of`, which refuses a
/// still-running or otherwise non-completed/no-word child.
pub(super) fn newest_per_model<'a>(children: &[&'a ChildEntry]) -> Vec<&'a ChildEntry> {
    let mut winners: Vec<(String, &ChildEntry)> = Vec::new();
    for child in children.iter().copied() {
        let key = super::review_facts::model_key(child);
        let counted = child.duration_ms.is_some()
            && child.status == "completed"
            && counted_word(child).is_some();
        match winners.iter_mut().find(|(known, _)| *known == key) {
            Some((_, winner)) => {
                let winner_counted = winner.duration_ms.is_some()
                    && winner.status == "completed"
                    && counted_word(winner).is_some();
                // A non-counted child never replaces a counted winner, and a counted one
                // always replaces a non-counted one; two counted (or two non-counted)
                // children resolve by the order key, later-scanned winning exact ties.
                if winner_counted && !counted {
                    continue;
                }
                if counted && !winner_counted {
                    *winner = child;
                    continue;
                }
                if super::review_facts::order_key(*winner) > super::review_facts::order_key(child) {
                    continue;
                }
                *winner = child;
            }
            None => winners.push((key, child)),
        }
    }
    winners.into_iter().map(|(_, child)| child).collect()
}

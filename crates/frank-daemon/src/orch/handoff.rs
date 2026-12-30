//! The `handoff.tsv` sidecar beside `lanes.tsv`: each handoff lane's id, one per line.
//!
//! Kept off the 48-field row so a previous build still decodes rows this build writes, and a
//! 48-field row from the current fleet build decodes here. Every lane this build admits writes
//! one line recording the decision both ways (`lane<TAB>handoff` or `lane<TAB>final`): an
//! explicit `final` must not read as "predates the sidecar", or load derivation would flip a
//! lane the spawner marked Final (an operator spawn under a Delegate parent) to handoff.
//! Appends are set-once (see `append_handoff`), the last line for a lane wins, a malformed
//! line is skipped, a missing file is empty, and a failed append is printed, not fatal — the
//! same discipline as `starts.tsv` in lane-example.
//!
//! Load has three cases: a `handoff` line, a `final` line, or no line at all (the row predates
//! the sidecar); only the third derives from the parent's delegation. Tradeoff: a crash
//! between the row persist and the sidecar append loses the recorded decision, so the lane
//! falls to derivation at the next load — a lane whose spawner said Final under a Delegate
//! parent would flip to handoff. That window is one append wide and only for rows this build
//! just wrote; derivation is the backstop for older rows.

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

use frank_types::Delegation;

use super::archive::Archive;
use super::{orch_writer, registry::Lane};

const HANDOFF_FILE: &str = "handoff.tsv";
const HANDOFF_MARK: &str = "handoff";
const FINAL_MARK: &str = "final";

/// The `handoff.tsv` sidecar a store holds, read once at load: `lane<TAB>handoff|final` per
/// line, the last line for a lane winning. A missing file is empty; a malformed line is
/// skipped, and another read error is printed and starts empty, as the lane archive's open does.
pub(super) fn load_handoff(store: &Path) -> BTreeMap<String, bool> {
    let path = store.join(HANDOFF_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(err) => {
            eprintln!("frank-daemon: cannot read {}: {err}", path.display());
            String::new()
        }
    };
    let mut handoff = BTreeMap::new();
    for line in text.lines() {
        if let Some((lane, mark)) = line.split_once('\t')
            && !lane.is_empty()
            && (mark == HANDOFF_MARK || mark == FINAL_MARK)
        {
            handoff.insert(lane.to_owned(), mark == HANDOFF_MARK);
        }
    }
    handoff
}

fn append_handoff(store: &Path, lane: &str, handoff: bool) {
    let mark = if handoff { HANDOFF_MARK } else { FINAL_MARK };
    let store = store.to_owned();
    let job_lane = lane.to_owned();
    let submitted = orch_writer().submit(move || {
        let path = store.join(HANDOFF_FILE);
        // A torn last row gets its newline first, so this row starts on its own line.
        let line = if Archive::torn_tail(&path).unwrap_or(false) {
            format!("\n{job_lane}\t{mark}\n")
        } else {
            format!("{job_lane}\t{mark}\n")
        };
        if let Err(err) = fs::create_dir_all(&store).and_then(|()| {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut file| file.write_all(line.as_bytes()))
        }) {
            eprintln!("frank-daemon: lane handoff sidecar write failed for {job_lane}: {err}");
        }
    });
    if submitted.is_err() {
        eprintln!("frank-daemon: lane handoff sidecar write failed for {lane}: orch writer thread is gone");
    }
}

/// Record `lane`'s gate mode in the sidecar, set-once, both ways: only a lane not already
/// recorded appends, so a later persist of the same lane never rewrites the sidecar. A Final
/// lane writes its `final` line: absence must mean "predates the sidecar" (derive at load),
/// never "recorded Final" — otherwise an operator-spawned Final lane under a Delegate parent
/// would flip to handoff on reload.
pub(super) fn record_handoff(store: &Path, recorded: &mut BTreeMap<String, bool>, lane: &str, handoff: bool) {
    if !recorded.contains_key(lane) {
        recorded.insert(lane.to_owned(), handoff);
        append_handoff(store, lane, handoff);
    }
}

/// Fill every lane's `gate_handoff` at load, three cases: a recorded `handoff` line, a
/// recorded `final` line (both trusted as-is), or no line at all — the row predates the
/// sidecar — and only then derive from the parent: the child hands off exactly when its
/// parent's effective delegation gates children, `delegate` or `orchestrate` (the rule spawn
/// applies: a non-root spawner at that level; the root lands its own children, so they stay
/// Final). A lane with no parent row and no sidecar line derives Final (strict, fail-safe):
/// depth-0, peer-registered, and parent-retired lanes never invent a handoff. Parent
/// delegation is not a stored row field (no `delegation` column exists on the row — it lives
/// on the spawn wire and in the seat file), so effective levels are recomputed from the loaded
/// seats in admission order; a parent precedes its children in `order`, so one pass suffices.
pub(super) fn fill_handoff(
    order: &[String],
    lanes: &mut BTreeMap<String, Lane>,
    sidecar: &BTreeMap<String, bool>,
    seat_delegation: &dyn Fn(&str) -> Option<Delegation>,
) {
    let mut level_by_id: BTreeMap<String, Delegation> = BTreeMap::new();
    for id in order {
        // Snapshot the fields the pass needs so the borrow ends before the sidecar check.
        let (seat, parent, depth) = match lanes.get(id) {
            Some(lane) => (lane.seat.clone(), lane.parent.clone(), lane.depth),
            None => continue,
        };
        let parent_level = parent.as_deref().and_then(|p| level_by_id.get(p).copied());
        // This lane's own effective level, for its children's derivation: own seat level capped
        // at its parent's already-computed level (the cap spawn applies in chat.rs).
        if let Some(own) = seat_delegation(&seat) {
            let level = match parent_level {
                Some(cap) if cap.rank() < own.rank() => cap,
                _ => own,
            };
            level_by_id.insert(id.clone(), level);
        }
        if let Some(lane) = lanes.get_mut(id) {
            lane.gate_handoff = match sidecar.get(id) {
                Some(mode) => *mode,
                None => depth > 0 && parent_level.is_some_and(Delegation::gates_children),
            };
        }
    }
}

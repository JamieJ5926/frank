//! The `starts.tsv`, `spawn-tags.tsv` and `triggers.tsv` sidecars beside `lanes.tsv`: each lane's
//! start head, spawn tags and trigger, keyed by lane id.
//!
//! Moved out of `orch/mod.rs` verbatim, to hold the bloat ratchet; the sidecar functions keep
//! their names and the `Orch` methods that use them move here as a second `impl Orch` block.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

use frank_types::LaneTrigger;

use super::rows::lock;
use super::{Orch, archive::Archive, orch_writer, registry::Lane};

/// Sidecar beside `lanes.tsv` holding each lane's start head: one `lane<TAB>sha` line per
/// recorded lane, appended once when the head is set (set-once, so the last line for a lane is
/// its only line in practice). Kept out of the 48-field row so a previous build still decodes
/// rows this build writes; an older daemon ignores the file.
const STARTS_FILE: &str = "starts.tsv";

/// A sidecar's text: a missing file is empty, and another read error is printed and reads as empty.
fn read_sidecar(store: &Path, file: &str) -> String {
    let path = store.join(file);
    match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(err) => {
            eprintln!("frank-daemon: cannot read {}: {err}", path.display());
            String::new()
        }
    }
}

/// The `starts.tsv` sidecar a store holds, read once at load: `lane<TAB>sha` per line, the
/// last line for a lane winning (appends are set-once, so a lane normally has one line). A
/// missing file is empty; a malformed line is skipped, and another read error is printed and
/// starts empty, as the lane archive's open does.
pub(super) fn load_starts(store: &Path) -> BTreeMap<String, String> {
    let text = read_sidecar(store, STARTS_FILE);
    let mut starts = BTreeMap::new();
    for line in text.lines() {
        // A line whose sha column is not a commit sha is a torn row the next append glued
        // onto (the sha runs into the next lane's id), so it must never reach `git rev-list`.
        if let Some((lane, sha)) = line.split_once('\t')
            && !lane.is_empty()
            && is_commit_sha(sha)
        {
            starts.insert(lane.to_owned(), sha.to_owned());
        }
    }
    starts
}

/// A commit sha is the only value a start head can hold: a full 40 (SHA-1) or 64 (SHA-256) hex digits.
fn is_commit_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Append `row` (no newline) to the sidecar `file` on the orch writer. `what` names it in an error line.
/// Like a `lanes.tsv` append it carries no fsync: the event loop must not wait on the disk, and a lost
/// line only loses the sidecar value, never the row. A failed append is printed; the in-memory value
/// stands for this daemon's life.
fn append_row(store: &Path, file: &'static str, what: &'static str, lane: &str, row: String) {
    let store = store.to_owned();
    let job_lane = lane.to_owned();
    let submitted = orch_writer().submit(move || {
        let path = store.join(file);
        // A torn last row gets its newline first, so this row starts on its own line instead of
        // gluing onto the torn one.
        let line = if Archive::torn_tail(&path).unwrap_or(false) {
            format!("\n{row}\n")
        } else {
            format!("{row}\n")
        };
        if let Err(err) = fs::create_dir_all(&store).and_then(|()| {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut file| file.write_all(line.as_bytes()))
        }) {
            eprintln!("frank-daemon: lane {what} sidecar write failed for {job_lane}: {err}");
        }
    });
    if submitted.is_err() {
        eprintln!("frank-daemon: lane {what} sidecar write failed for {lane}: orch writer thread is gone");
    }
}

fn append_start(store: &Path, lane: &str, sha: &str) {
    append_row(store, STARTS_FILE, "start-head", lane, format!("{lane}\t{sha}"));
}

/// Sidecar beside `lanes.tsv` holding each lane's experiment tags, from `frank lane spawn
/// --experiment, --arm, --plan` or the `[experiments.NAME]` settings table the lane was spawned
/// under: one `lane<TAB>experiment<TAB>arm<TAB>plan` line per tagged lane, written once when the
/// lane is spawned. An absent tag is an empty column. Kept out of the 48-field row, as
/// `starts.tsv` is.
const SPAWN_TAGS_FILE: &str = "spawn-tags.tsv";

/// The experiment, arm and plan a lane was spawned with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnTags {
    pub experiment: Option<String>,
    pub arm: Option<String>,
    pub plan: Option<String>,
}

/// The lane and three tag columns of a sidecar line, `None` for a line that is not four columns
/// with a lane.
fn spawn_tags_row(line: &str) -> Option<(&str, [&str; 3])> {
    let mut columns = line.split('\t');
    let row = (columns.next()?, [columns.next()?, columns.next()?, columns.next()?]);
    (!row.0.is_empty() && columns.next().is_none()).then_some(row)
}

/// The `spawn-tags.tsv` sidecar a store holds, read once at load, the last line for a lane
/// winning. An empty column is an absent tag; a malformed line is skipped.
pub(super) fn load_spawn_tags(store: &Path) -> BTreeMap<String, SpawnTags> {
    read_sidecar(store, SPAWN_TAGS_FILE)
        .lines()
        .filter_map(spawn_tags_row)
        .map(|(lane, tags)| {
            let [experiment, arm, plan] = tags.map(|tag| (!tag.is_empty()).then(|| tag.to_owned()));
            (lane.to_owned(), SpawnTags { experiment, arm, plan })
        })
        .collect()
}

/// A tag as one sidecar cell: each tab, carriage return or newline becomes a space, so a tag
/// cannot add a column or a row.
fn tag_cell(tag: &str) -> String {
    tag.chars().map(|c| if matches!(c, '\t' | '\r' | '\n') { ' ' } else { c }).collect()
}

fn append_spawn_tags(store: &Path, lane: &str, tags: [&str; 3]) {
    let [experiment, arm, plan] = tags.map(tag_cell);
    let row = format!("{lane}\t{experiment}\t{arm}\t{plan}");
    append_row(store, SPAWN_TAGS_FILE, "spawn-tags", lane, row);
}

/// Sidecar beside `lanes.tsv` holding what started each lane: one `lane<TAB>trigger` line, written
/// once when the lane is spawned. A file of its own, not a fifth `spawn-tags.tsv` column, because an
/// older daemon skips and prunes a tag row that is not four columns.
const TRIGGERS_FILE: &str = "triggers.tsv";

/// The lane and trigger of a sidecar line, `None` for a line that is not those two columns.
fn trigger_row(line: &str) -> Option<(&str, LaneTrigger)> {
    let (lane, word) = line.split_once('\t')?;
    (!lane.is_empty() && !word.is_empty() && !word.contains('\t'))
        .then(|| (lane, LaneTrigger::from_word(word)))
}

/// The `triggers.tsv` sidecar a store holds, read once at load. A malformed line is skipped.
pub(super) fn load_triggers(store: &Path) -> BTreeMap<String, LaneTrigger> {
    read_sidecar(store, TRIGGERS_FILE)
        .lines()
        .filter_map(trigger_row)
        .map(|(lane, trigger)| (lane.to_owned(), trigger))
        .collect()
}

impl Orch {
    /// Record the experiment, arm and plan a spawn tagged `lane` with. A lane is spawned once, so
    /// its line is appended once; a spawn given none of the three writes nothing.
    pub fn set_spawn_tags(&mut self, lane: &str, tags: SpawnTags) {
        let values = [&tags.experiment, &tags.arm, &tags.plan];
        if values.iter().all(|tag| tag.is_none()) {
            return;
        }
        append_spawn_tags(&self.store, lane, values.map(|tag| tag.as_deref().unwrap_or("")));
        // Memory holds what a reload of the file reads: cleaned cells, an empty one absent.
        let [experiment, arm, plan] =
            values.map(|tag| tag.as_deref().map(tag_cell).filter(|cell| !cell.is_empty()));
        self.spawn_tags.insert(lane.to_owned(), SpawnTags { experiment, arm, plan });
    }

    /// The tags `lane` was spawned with, `None` for an untagged lane.
    pub fn spawn_tags(&self, lane: &str) -> Option<&SpawnTags> {
        self.spawn_tags.get(lane)
    }

    /// Record what started `lane`. A lane is spawned once, so its line is appended once.
    pub fn set_trigger(&mut self, lane: &str, trigger: LaneTrigger) {
        append_row(&self.store, TRIGGERS_FILE, "trigger", lane, format!("{lane}\t{}", trigger.as_str()));
        self.triggers.insert(lane.to_owned(), trigger);
    }

    /// What started `lane`, `None` for a lane with no recorded trigger.
    pub fn trigger(&self, lane: &str) -> Option<LaneTrigger> {
        self.triggers.get(lane).copied()
    }

    /// The trigger a new lane records. A revive takes its source's and a lane's child takes its
    /// parent's, so a whole tree carries its root's; any other lane takes `stated`, the one its
    /// caller names. A source or parent with no recorded trigger leaves the new lane without one
    /// rather than guessing from `stated`.
    pub fn new_lane_trigger(
        &self,
        revived_from: Option<&str>,
        parent: Option<&str>,
        stated: Option<LaneTrigger>,
    ) -> Option<LaneTrigger> {
        match revived_from.or_else(|| parent.filter(|id| self.lane_or_archived(id).is_some())) {
            Some(from) => self.trigger(from),
            None => stated,
        }
    }

    /// Record the commit a write lane's branch started on, when the row has none yet, so the
    /// first allocation win stands across a restart resume. The row does not carry the head
    /// (it stays 48 fields for a previous build to decode); the `starts.tsv` sidecar does, and
    /// the row is persisted as before so a previous build sees the lane's other fields move.
    pub fn set_start_head(&mut self, lane: &str, start_head: String) {
        let mut changed = false;
        if let Some(entry) = self.lanes.get_mut(lane)
            && entry.start_head.is_none()
        {
            entry.start_head = Some(start_head.clone());
            changed = true;
        }
        if changed {
            self.starts.insert(lane.to_owned(), start_head.clone());
            append_start(&self.store, lane, &start_head);
            self.persist(lane);
        }
    }

    /// The lane's row: the roster's, or the archived row once the roster retired it. The roster is read first,
    /// as `lane_by_key` does. An archived row carries neither sidecar value (the row stays 48
    /// fields); fill both here, the one materialization point for a row outside the roster.
    pub fn lane_or_archived(&self, lane: &str) -> Option<Cow<'_, Lane>> {
        if let Some(row) = self.lanes.get(lane) {
            return Some(Cow::Borrowed(row));
        }
        // The archive decodes its row for this call, so the sidecar fill is the `archived` one, on that owned row.
        self.archived(lane).map(Cow::Owned)
    }

    /// The archived row of a settled lane the roster retired, if the archive holds one. It answers
    /// `frank lane show` and is what a revive restores. Its sidecar values come from `starts.tsv`
    /// and `handoff.tsv` alike: the archive row does not carry either.
    pub fn archived(&self, lane: &str) -> Option<Lane> {
        self.archive.get(lane).map(|mut row| {
            if row.start_head.is_none() {
                row.start_head = self.starts.get(&row.id).cloned();
            }
            if let Some(mode) = self.handoff.get(&row.id) {
                row.gate_handoff = *mode;
            }
            row
        })
    }

    /// This lane's start head from the sidecar, for a row materialized outside the roster and
    /// the archive (see [`Orch::lane_or_archived`]). Kept beside the map so a caller materializing
    /// its own row does not need the map.
    pub(super) fn sidecar_start(&self, lane: &str) -> Option<String> {
        self.starts.get(lane).cloned()
    }

    /// Queue a rewrite of `starts.tsv`, `spawn-tags.tsv` and `triggers.tsv` without the lanes nothing can name any
    /// more, and shrink the in-memory maps to match. A lane survives when any of these knows it: the roster (`lanes`), the
    /// holds, `settling` (the lane whose settle is running this prune), the archive rows, the roster's
    /// order, or an id an undecodable `lanes.tsv` line names. Those are read here, at queue time. The
    /// job also reads `lanes.tsv` and the archive file (`LANES_ARCHIVE_FILE`) once on the writer,
    /// after every queued write, so it sees each row queued before this prune, and no queued write
    /// lands between its three sidecar prunes. A read error other than a missing file keeps the rows.
    ///
    /// Pruning an archived lane's start head would corrupt that lane's settle push: the archive row
    /// carries no start head of its own, so a revive (or a settle) of that lane reads the sidecar for
    /// it ([`Orch::lane_or_archived`], [`Orch::archived`]). This prune runs only as the tail of
    /// `prune_settled` and after a successful archive fold, never at load or record time, and it
    /// rewrites the file only when a row actually leaves it.
    pub(super) fn prune_starts(&mut self, settling: Option<&str>) {
        let mut keep: BTreeSet<String> = self.lanes.ids().cloned().collect();
        keep.extend(self.holds.iter().cloned());
        keep.extend(settling.map(str::to_owned));
        keep.extend(self.archive.ids().map(str::to_owned));
        keep.extend(self.order.iter().cloned());
        keep.extend(
            lock(&self.shared)
                .unread
                .iter()
                .filter_map(|line| line.split('\t').next())
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
        );
        self.starts.retain(|lane, _| keep.contains(lane));
        self.spawn_tags.retain(|lane, _| keep.contains(lane));
        self.triggers.retain(|lane, _| keep.contains(lane));
        let store = self.store.clone();
        let submitted = orch_writer().submit(move || {
            let Some(named) = Orch::named_on_disk(&store) else {
                return;
            };
            prune_sidecar(&store, STARTS_FILE, &keep, &named, |line| {
                line.split_once('\t')
                    .filter(|(lane, sha)| !lane.is_empty() && is_commit_sha(sha))
                    .map(|(lane, _)| lane)
            });
            prune_sidecar(&store, SPAWN_TAGS_FILE, &keep, &named, |line| {
                spawn_tags_row(line).map(|(lane, _)| lane)
            });
            prune_sidecar(&store, TRIGGERS_FILE, &keep, &named, |line| {
                trigger_row(line).map(|(lane, _)| lane)
            });
        });
        if submitted.is_err() {
            eprintln!(
                "frank-daemon: cannot prune the sidecars in {}: orch writer thread is gone",
                self.store.display()
            );
        }
    }
}

/// A sidecar prune, run on the orch writer after every write queued before it. `keep` is the set
/// the loop snapshotted; `named`, the lanes `lanes.tsv` and the archive file name, are kept too.
/// `row_lane` names the lane of a well-formed line. A missing sidecar returns silently; any other
/// read error keeps every row.
fn prune_sidecar(
    store: &Path,
    file: &str,
    keep: &BTreeSet<String>,
    named: &BTreeSet<String>,
    row_lane: fn(&str) -> Option<&str>,
) {
    let path = store.join(file);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return,
        Err(err) => {
            eprintln!("frank-daemon: cannot read {} to prune it: {err}", path.display());
            return;
        }
    };
    let mut body = String::new();
    let mut removed = false;
    for line in text.lines() {
        // A line that is not well-formed is a torn append: the rewrite drops it.
        if row_lane(line).is_some_and(|lane| keep.contains(lane) || named.contains(lane)) {
            body.push_str(line);
            body.push('\n');
        } else {
            removed = true;
        }
    }
    if !removed {
        return;
    }
    // durable_write, not atomic_replace: a power loss after a lossy replace could empty the sidecar.
    if let Err(err) = frank_fs::durable_write::durable_write(&path, body.as_bytes()) {
        eprintln!("frank-daemon: cannot prune {}: {err}", path.display());
    }
}

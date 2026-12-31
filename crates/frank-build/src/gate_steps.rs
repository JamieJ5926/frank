//! The reuse of a published green record.

use std::path::Path;

use crate::profile::LoadedProfile;
use crate::record::{self, GreenRecord};
use crate::refusal::{Refusal, failed};
use crate::settings::Settings;

/// Copies the objects of `head` from the clone into `repo`, so a record naming it can be read there. The gate's
/// `fetch_objects` does the same copy for a new head; the reuse lookup needs it for a head the clone's merge made.
fn fetch_objects(repo: &Path, clone: &Path, settings: &Settings, head: &str) -> Result<(), Refusal> {
    let clone = clone.to_str().ok_or_else(|| Refusal::Failed(format!("path {} is not UTF-8", clone.display())))?;
    settings.git.text(repo, &["fetch", "-q", "--no-tags", "--no-write-fetch-head", "--", clone, head]).map_err(failed)?;
    Ok(())
}

/// The published green record for `checked` when it proves exactly this gate: same head, same tree, the trunk just
/// merged (full-sha equality), and the current profiles' `(path, blob_sha)` pairs. `None` on any mismatch, absence,
/// or read error, so the caller falls through to a full gate.
///
/// Reuse is solo-only: a batch gate never reuses. The record's `mode=` line says whether the gate that published it
/// ran solo or pooled over the merged tree (a batch gate forwards `FRANK_GATE_HEADS` to the fix-ledger check,
/// `gate.rs` `step`); a solo record for this exact head therefore cannot prove the per-head checks a batch gate owes,
/// and a batch-published record must not be reused either, so this also returns `None` unless the parsed record's mode
/// is solo — a record with `mode=batch`, or with no `mode=` line at all (every record written before the mode line
/// existed, which parses as batch), is never reused. So when this run
/// is batch — `FRANK_GATE_HEADS_FROM=land-batch` on any `FRANK_GATE_HEADS` value (including empty: `tools/land-batch.sh`
/// sets the marker for its gate runs, and the fix-ledger check fails a marked-but-empty batch closed, so reuse must not
/// preempt that check by returning green), or `FRANK_GATE_HEADS` set and non-empty — this returns `None` and the full
/// gate runs; only an unmarked solo run reuses. A solo rerun or a solo probe thus re-reads the record and a batch gate
/// always re-runs its checks on the merged tree.
///
/// Reuse also requires the record's `ledger=` source head to equal this run's `FRANK_FIX_LEDGER_SOURCE_HEAD`
/// (both absent matches): a record gated under one source head (`tools/root-land.sh` sets it to the Frank unit head for
/// its squash gate) must not reuse under another source head or none, where fix-use-check's ledger ancestry for
/// that head was never checked.
///
/// The ref is resolved once to a commit sha and exactly that sha's blob is parsed and published, so a record parsed
/// from the first resolution is never paired with the sha of a later one (the read-then-re-resolve TOCTOU): the blob
/// is read by the resolved sha, whose content is fixed, and checked against `record::read`'s parse of the same name;
/// on any mismatch the lookup falls through. The resolved sha's tree must also hold only `RECORD_FILE`, as
/// `record::read` requires of the ref: a moved ref whose tree carries extra files beside an identical record blob would
/// otherwise pass reuse here and then be refused by `land`'s reader. `record::read` fetches the ref from the remote
/// first, so its object is present, and when there is no remote the local ref must already hold it — the resolved sha's
/// blob is then read locally, not through the ref name.
pub(crate) fn reused_record(
    repo: &Path,
    settings: &Settings,
    initial_head: &str,
    clone: &Path,
    checked: &str,
    checked_tree: &str,
    base: &str,
    profiles: &[LoadedProfile],
) -> Option<(GreenRecord, String)> {
    // Batch mode never reuses (see above): `FRANK_GATE_HEADS_FROM=land-batch` bars reuse on any `FRANK_GATE_HEADS`
    // value, including empty, and `FRANK_GATE_HEADS` set and non-empty bars it too; both are read the same way `step`
    // forwards them.
    match std::env::var_os("FRANK_GATE_HEADS_FROM") {
        Some(value) if value.to_str() == Some("land-batch") => return None,
        _ => {}
    }
    match std::env::var_os("FRANK_GATE_HEADS") {
        Some(value) if !value.is_empty() => return None,
        _ => {}
    }
    // A record for this head can only exist after a publish, and `publish` mirrors it locally in the shared ref store
    // (`mirror_record`). With no local mirror, spend no `ls-remote` round trip on a fresh head: fall through to the full gate.
    let refname = format!("refs/gate/green/{checked}");
    if !settings.git.ok(repo, &["show-ref", "--verify", "--quiet", &refname]).unwrap_or(false) {
        return None;
    }
    // The checked head may exist only in the clone (the trunk merge made it); bring its objects into `repo` to read its record.
    if checked != initial_head && fetch_objects(repo, clone, settings, checked).is_err() {
        return None;
    }
    let record = record::read(repo, settings, checked).ok().flatten()?;
    if !record.solo() {
        return None;
    }
    if record.ledger() != record::ledger_from_env().as_deref() {
        return None;
    }
    if record.head() != checked || record.tree() != checked_tree || record.trunk() != base {
        return None;
    }
    // GreenRecord sorts its profiles by path, so sort the current pairs the same way before comparing.
    let mut current: Vec<(String, String)> = profiles.iter().map(|p| (p.path.clone(), p.blob_sha.clone())).collect();
    current.sort_by(|a, b| a.0.cmp(&b.0));
    if record.profiles() != current.as_slice() {
        return None;
    }
    // Resolve the ref once; the blob at that sha is immutable, so the parsed record and the published sha cannot be
    // paired from different resolutions. Reading the blob by sha also proves the object `record::read` fetched is the
    // one named: a blob that is not this record's serialization falls through.
    let blob_sha = settings.git.text(repo, &["rev-parse", "--verify", "--quiet", &refname]).ok()?;
    let blob_sha = blob_sha.trim();
    if blob_sha.is_empty() {
        return None;
    }
    // The resolved sha must be a commit, as `record::read` requires of the ref (`cat-file -t` == `commit`): a raw
    // tree sha passes the `ls-tree` and blob checks below but is not a green-record commit `land` will read.
    let obj_type = settings.git.text(repo, &["cat-file", "-t", blob_sha]).ok()?;
    if obj_type.trim() != "commit" {
        return None;
    }
    // The published sha must hold only the record file, exactly as `record::read` requires of the ref: a moved ref
    // whose tree adds a file beside an identical record blob passes the blob check below but `land` refuses it.
    let entries = settings.git.text(repo, &["ls-tree", "--name-only", blob_sha]).ok()?;
    if entries != record::RECORD_FILE {
        return None;
    }
    let body = settings.git.blob(repo, &format!("{blob_sha}:{}", record::RECORD_FILE)).ok()?;
    if body != record.serialize() {
        return None;
    }
    Some((record, blob_sha.to_string()))
}

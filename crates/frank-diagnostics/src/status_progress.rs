//! `frank status`'s Progress section: every request the archive knows. Two evidence kinds
//! are kept apart. Delivery stage (gate verdicts, landings) says how far a lane's commit
//! travelled; installed behavior (the verifier's `verdict` rows, which ran the real thing)
//! says what the installed change did. Only installed-behavior checks may classify
//! new/retained/restored/regressed; a landed-only or gate-only record with no comparable
//! installed check is `unknown`, with the missing behavior check named. A lane's report
//! word (READY, ROUTINE, BLOCKED) is recorded as `workflow_word` but never counts either.
//! Rows group by key — the unit when the lane names one, else the label with its trailing
//! retry/repeat suffix stripped — so retries and repeats of one request collapse to one row.
//! Lane runs stream in run order and fold into their request as they arrive; a request keeps
//! only its newest run's facts and its behavior checks, and the text form keeps only the
//! requests it prints.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use frank_archive::session_archive;
use frank_archive::session_archive::progress_rows;
use frank_archive::session_archive::progress_rows::{BehaviorCheck, ProgressRow};
use frank_archive::session_archive::tracked_asks::Tracked;
use frank_rpc::protocol::LaneRow;

/// The archive connection type, named through frank-archive's re-export so this crate
/// needs no rusqlite dependency of its own.
use session_archive::Connection;

/// How much thread CPU time one archive-backed status section may use.
const ARCHIVE_READ_DEADLINE: Duration = Duration::from_secs(2);

/// The text form prints at most this many requests: the first non-retained ones in display order.
const PRINTED: usize = 20;

/// Opens the archive read-only and runs `read` on it, failures flattened to one string.
/// status uses it for both archive-backed sections (open asks, progress) so the open
/// chain lives once, here.
pub(crate) fn read_archive<R>(
    agent_dir: &Path,
    archive_path: Option<&str>,
    busy_timeout_ms: u32,
    read: impl FnOnce(&Connection) -> anyhow::Result<R>,
) -> Result<R, String> {
    with_archive_deadline(agent_dir, archive_path, busy_timeout_ms, |conn, tripped| {
        let result = read(conn);
        // A verdict scan can swallow the interrupt. Never print incomplete counts.
        if tripped.load(Ordering::Relaxed) {
            anyhow::bail!("archive read interrupted at the {ARCHIVE_READ_DEADLINE:?} deadline");
        }
        result
    })
}

/// This thread's CPU time spent so far: the archive deadline counts work, not time the
/// process was scheduled out on a loaded machine.
fn thread_cpu_time() -> Duration {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime writes one timespec; a failed call returns -1 and ts stays zero.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } != 0 {
        return Duration::ZERO;
    }
    Duration::new(ts.tv_sec.max(0) as u64, ts.tv_nsec.max(0) as u32)
}

/// Opens the archive read-only and runs `read` on it, which gets the trip flag and returns its value
/// with the notes it wants printed. For sections that print what they can when a statement fails or
/// the deadline trips: only a failed open or handler install is Err; a read that fails or trips is
/// the closure's to report, through its own notes.
pub(crate) fn read_archive_partial<R>(
    agent_dir: &Path,
    archive_path: Option<&str>,
    busy_timeout_ms: u32,
    read: impl FnOnce(&Connection, &AtomicBool) -> (R, Vec<String>),
) -> Result<(R, Vec<String>), String> {
    with_archive_deadline(agent_dir, archive_path, busy_timeout_ms, |conn, tripped| {
        Ok(read(conn, tripped))
    })
}

fn with_archive_deadline<R>(
    agent_dir: &Path,
    archive_path: Option<&str>,
    busy_timeout_ms: u32,
    read: impl FnOnce(&Connection, &AtomicBool) -> anyhow::Result<R>,
) -> Result<R, String> {
    let started_cpu = thread_cpu_time();
    session_archive::archive_path(agent_dir, archive_path)
        .and_then(|archive| {
            session_archive::open_read_only_at(&archive, busy_timeout_ms).map_err(Into::into)
        })
        .and_then(|conn| {
            let tripped = std::sync::Arc::new(AtomicBool::new(false));
            let trip = tripped.clone();
            conn.progress_handler(1000, Some(move || {
                let past = thread_cpu_time().saturating_sub(started_cpu) >= ARCHIVE_READ_DEADLINE;
                if past {
                    trip.store(true, Ordering::Relaxed);
                }
                past
            }))
            .map_err(anyhow::Error::from)?;
            let result = read(&conn, &tripped);
            let _ = conn.progress_handler(0, None::<fn() -> bool>);
            result
        })
        .map_err(|error| format!("{error:#}"))
}

/// Both archive-backed status sections from two read-only opens: open asks and progress.
/// Either may fail alone (its section prints unavailable); neither fails the status. `keep_all`
/// is `--json`, which lists every request; the text form lists only the ones it prints.
pub(crate) fn archive_sections(
    agent_dir: &Path,
    archive_path: Option<&str>,
    busy_timeout_ms: u32,
    keep_all: bool,
) -> (Result<Tracked, String>, Result<ProgressSummary, String>) {
    // A fresh install has no archive yet: no asks and no progress, not a database error.
    if session_archive::archive_path(agent_dir, archive_path).is_ok_and(|path| matches!(path.try_exists(), Ok(false))) {
        let asks = Tracked { asks: Vec::new(), no_source: 0 };
        let progress = ProgressSummary {
            counts: ProgressClass::ALL.map(|class| (class, 0)),
            requests: Vec::new(),
        };
        return (Ok(asks), Ok(progress));
    }
    let asks = read_archive(agent_dir, archive_path, busy_timeout_ms, session_archive::tracked_asks::tracked);
    let progress = read_archive(agent_dir, archive_path, busy_timeout_ms, |conn| {
        requests(conn, &lane_classes(agent_dir), keep_all)
    });
    (asks, progress)
}

/// How one request's installed-behavior checks leave it. The brief's six classes;
/// `Unknown` also covers the delivery-only requests (landed/gated, never behavior-checked).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgressClass {
    Unfinished,
    Unknown,
    Regressed,
    Restored,
    Retained,
    New,
}

impl ProgressClass {
    fn label(self) -> &'static str {
        match self {
            Self::Unfinished => "unfinished",
            Self::Unknown => "unknown",
            Self::Regressed => "regressed",
            Self::Restored => "restored",
            Self::Retained => "retained",
            Self::New => "new",
        }
    }

    const ALL: [Self; 6] = [
        Self::Unfinished,
        Self::Unknown,
        Self::Regressed,
        Self::Restored,
        Self::Retained,
        Self::New,
    ];
}

/// One installed-behavior check: a verifier verdict on real behavior, at its lane's order.
/// Gate and landing facts are delivery stage and never appear here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BehaviorKind {
    Pass,
    Fail,
}

impl BehaviorKind {
    fn label(&self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
        }
    }
}

/// Delivery stage distinct from behavior: how far a commit travelled (landed, gate green,
/// held for review…), shown for drill-through and never classifying on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeliveryStage {
    pub lane: String,
    pub stage: String,
    pub sha: Option<String>,
}

/// A reference to one installed-behavior check: which lane, what it observed, at which sha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BehaviorRef {
    pub lane: String,
    pub kind: BehaviorKind,
    pub sha: Option<String>,
}

/// One deduped request's progress from its lane runs' installed proofs.
#[derive(Debug, Clone)]
pub(crate) struct RequestProgress {
    pub key: String,
    /// `None` when the label is the key: the output reads the key then.
    pub label: Option<String>,
    pub latest_class: ProgressClass,
    /// The class label shown: `latest_class`'s label, or the shared classifier row's class.
    pub class: String,
    pub workflow_word: Option<String>,
    /// Installed-behavior checks only; gate/landing facts live in `delivery`.
    pub behavior_checks: Vec<BehaviorRef>,
    /// Empty unless every request is listed (`--json`): the text form never prints it.
    pub delivery: Vec<DeliveryStage>,
    pub had_pass: bool,
    pub had_fail: bool,
    pub had_landed: bool,
    pub next_missing_proof: Option<String>,
    pub source: String,
    pub owner_lane: String,
    pub cause: String,
    pub milestone: Option<String>,
    pub reason: Option<String>,
    pub last_observed_at_ms: Option<i64>,
}

/// What one archive read yields for the Progress section: the six class counts over every
/// request, and the requests the caller prints. `--json` prints every request; the text form
/// prints the first `PRINTED` non-retained ones, in display order.
pub(crate) struct ProgressSummary {
    pub(crate) counts: [(ProgressClass, usize); 6],
    pub(crate) requests: Vec<RequestProgress>,
}

/// The dedup key for one lane run: its unit when it names one, else its label with one
/// trailing repeat marker stripped, so repeats of one request collapse. The marker is a
/// `(<digits>)` counter (`Fix (2)` keys as `Fix`) or a `retry`/`repeat` word behind a
/// space, `-` or `_` (`OmpIssue18250-retry` keys as `OmpIssue18250`). A trailing dash-number
/// is not stripped: `ReviewGlm-2` is a distinct parallel sibling and keeps its label verbatim.
/// A lane with neither falls back to its lane id.
fn key_of<'a>(row: &ProgressRow<'a>) -> &'a str {
    if let Some(unit) = row.unit.map(str::trim).filter(|s| !s.is_empty()) {
        return unit;
    }
    let base = strip_repeat_suffix(label_of(row));
    if base.is_empty() { row.lane } else { base }
}

fn label_of<'a>(row: &ProgressRow<'a>) -> &'a str {
    row.label.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(row.lane)
}

/// Strips one trailing repeat marker: `(<digits>)`, or the words `retry`/`repeat`
/// with an optional number, each behind a space, `-` or `_`. A trailing dash-number
/// (`-<digits>`) is deliberately not stripped: dash-number units are distinct parallel
/// siblings, not retries, and each keeps its own key.
fn strip_repeat_suffix(label: &str) -> &str {
    let trimmed = label.trim_end();
    if let Some(at) = trimmed.rfind([' ', '-', '_', '(']) {
        let sep = trimmed[at..].chars().next().unwrap_or(' ');
        let tail = trimmed[at + 1..].trim_end_matches(')');
        let word = tail.split_whitespace().next().unwrap_or(tail);
        // A bare number after `(` reads as an attempt counter (`fix (2)`); after a
        // space it is usually part of the request itself (`fix an earlier issue`) and must not merge.
        // After `-` it names a distinct dash-number unit (`fix-2`), kept verbatim above.
        if matches!(sep, '(')
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit())
            && trimmed[..at].trim().len() >= 2
        {
            return before(trimmed, at);
        }
        if word.eq_ignore_ascii_case("retry") || word.eq_ignore_ascii_case("repeat") {
            return before(trimmed, at);
        }
    }
    trimmed
}

/// The text before `at`, without the separators that end it.
fn before(text: &str, at: usize) -> &str {
    text[..at].trim_end_matches([' ', '-', '_'])
}

/// The lane that owns a lane run's request: the run's lane, or its parent for a run with no lane id.
fn owner_of<'a>(row: &ProgressRow<'a>) -> &'a str {
    if row.lane.is_empty() { row.parent.unwrap_or("") } else { row.lane }
}

/// The sha a run is known by: its gated, ready or head sha, the first one set, trimmed.
fn head_candidate<'a>(row: &ProgressRow<'a>) -> Option<&'a str> {
    [row.gated_sha, row.ready_sha, row.head]
        .into_iter()
        .flatten()
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// One row's delivery stage, borrowed from the row: how far its commit travelled. Landing beats gate.
struct Stage<'a> {
    stage: &'a str,
    sha: Option<&'a str>,
}

/// The delivery stage one lane run reached, if any: landing beats gate (it is the later
/// event). Delivery says the commit travelled; it says nothing about installed behavior.
fn delivery_of<'a>(row: &ProgressRow<'a>) -> Option<Stage<'a>> {
    let stage = if row.landed || row.land_status == Some("landed") {
        "landed"
    } else if let Some(status) = row.land_status.filter(|s| !s.is_empty()) {
        return Some(Stage {
            stage: status,
            sha: row.head.or(row.ready_sha),
        });
    } else {
        match row.gate_status {
            Some("green") => "gate green",
            Some("red" | "timeout") => "gate red",
            _ => return None,
        }
    };
    let sha = if stage == "landed" {
        row.landed_sha.or(row.ready_sha)
    } else {
        row.gated_sha.or(row.ready_sha)
    };
    Some(Stage {
        stage,
        sha: sha.map(str::trim).filter(|s| !s.is_empty()),
    })
}

/// The shared copies of the few distinct `source` and `state` values: a group holds an `Rc` to
/// one copy instead of a string of its own.
#[derive(Default)]
struct Shared(BTreeSet<Rc<str>>);

impl Shared {
    fn get(&mut self, value: &str) -> Rc<str> {
        if let Some(shared) = self.0.get(value) {
            return Rc::clone(shared);
        }
        let shared: Rc<str> = Rc::from(value);
        self.0.insert(Rc::clone(&shared));
        shared
    }
}

/// One request's lane runs folded as they stream in, oldest run first. It holds the newest
/// run's facts (rows overwrite them in order), every installed-behavior check, the running
/// maxima and the flags `classify` reads, and never a row. Delivery stages are kept only when
/// every request is listed (`--json`).
#[derive(Default)]
struct RequestGroup {
    /// `None` when the label is the key, which `classify` reads back.
    label: Option<Box<str>>,
    /// `None` when the owner is the label (the key when `label` is `None`).
    owner: Option<Box<str>>,
    /// Set by every run; each group shares one copy per distinct value.
    source: Option<Rc<str>>,
    state: Option<Rc<str>>,
    /// The latest run's head candidate, `None` when no run had one.
    head: Option<Box<str>>,
    /// The newest run's start, `i64::MIN` when it has none.
    newest: i64,
    /// The newest run has no installed-behavior check attached.
    checkless: bool,
    /// The newest run has no delivery stage.
    undelivered: bool,
    /// The newest run's report says BLOCKED.
    blocked: bool,
    workflow_word: Option<&'static str>,
    /// Boxed: most requests have no installed-behavior check and no delivery stage.
    behavior: Option<Box<Vec<BehaviorRef>>>,
    delivery: Option<Box<Vec<DeliveryStage>>>,
    had_landed: bool,
    max_updated: Option<i64>,
    max_started: Option<i64>,
}

impl RequestGroup {
    /// Folds one run in, after every run before it. `checks` are the verdict rows attached to the run.
    fn push(
        &mut self,
        key: &str,
        row: &ProgressRow<'_>,
        checks: &[BehaviorCheck],
        keep_delivery: bool,
        shared: &mut Shared,
    ) {
        let label = label_of(row);
        let owner = owner_of(row);
        // A label that is the key, and an owner that is the label, are not stored: `classify` reads them back.
        self.label = (label != key).then(|| Box::from(label));
        self.owner = (owner != label).then(|| Box::from(owner));
        self.source = Some(shared.get(row.source));
        self.state = Some(shared.get(row.state.unwrap_or("")));
        self.newest = row.started_ms.unwrap_or(i64::MIN);
        self.blocked = row.report_blocked;
        self.checkless = checks.is_empty();
        let stage = delivery_of(row);
        self.undelivered = stage.is_none();
        // The newest run's report word wins; a word never becomes behavior evidence.
        self.workflow_word = if row.report_blocked {
            Some("BLOCKED")
        } else if row.report_routine {
            Some("ROUTINE")
        } else if stage.is_none() && row.ready_sha.is_some() {
            Some("READY")
        } else {
            self.workflow_word
        };
        for check in checks {
            let kind = match check.pass {
                Some(1) => BehaviorKind::Pass,
                Some(0) => BehaviorKind::Fail,
                _ => continue,
            };
            self.behavior
                .get_or_insert_with(Default::default)
                .push(BehaviorRef {
                    lane: check.lane.clone(),
                    kind,
                    sha: check.sha.clone(),
                });
        }
        if let Some(stage) = stage {
            self.had_landed |= stage.stage == "landed";
            if keep_delivery {
                self.delivery
                    .get_or_insert_with(Default::default)
                    .push(DeliveryStage {
                        lane: row.lane.to_owned(),
                        stage: stage.stage.to_owned(),
                        sha: stage.sha.map(str::to_owned),
                    });
            }
        }
        if let Some(head) = head_candidate(row) {
            self.head = Some(Box::from(head));
        }
        self.max_updated = self.max_updated.max(row.updated_at_ms);
        self.max_started = self.max_started.max(row.started_ms);
    }

    /// Whether the newest run is still in flight: running, pending, queued or unknown, with no
    /// installed-behavior check and no delivery stage yet; or blocked with no landing. A landed
    /// request is terminal even if its stored state lagged behind.
    fn unfinished(&self) -> bool {
        if matches!(
            self.state.as_deref().unwrap_or_default(),
            "running" | "pending" | "queued" | "unknown"
        )
            && self.checkless
            && self.undelivered
        {
            return true;
        }
        self.blocked && !self.had_landed
    }
}

/// Classifies one request's folded runs. Pure: the same runs always give the same class.
fn classify(key: String, group: RequestGroup) -> RequestProgress {
    let unfinished = group.unfinished();
    let behavior = group.behavior.map(|checks| *checks).unwrap_or_default();
    let delivery = group.delivery.map(|stages| *stages).unwrap_or_default();
    let had_pass = behavior.iter().any(|b| b.kind == BehaviorKind::Pass);
    let had_fail = behavior.iter().any(|b| b.kind == BehaviorKind::Fail);
    let latest_fail = behavior.last().is_some_and(|b| b.kind == BehaviorKind::Fail);
    let class = if unfinished {
        ProgressClass::Unfinished
    } else if behavior.is_empty() {
        ProgressClass::Unknown
    } else if latest_fail {
        // Regressed requires a comparable prior behavior pass; a lone fail has no
        // baseline to regress from and stays unknown.
        if had_pass { ProgressClass::Regressed } else { ProgressClass::Unknown }
    } else if had_fail {
        ProgressClass::Restored
    } else if behavior.len() == 1 {
        ProgressClass::New
    } else {
        ProgressClass::Retained
    };
    let head = group.head.as_deref();
    let next_missing_proof = match class {
        ProgressClass::Unfinished => {
            head.map(|head| format!("installed behavior check on {head} (verdict row)"))
        }
        ProgressClass::Unknown => Some(match head {
            Some(head) => format!("installed behavior check on {head} (verdict row)"),
            None => "any installed behavior check (verdict row)".to_owned(),
        }),
        ProgressClass::Regressed => Some("passing installed behavior check on latest head".to_owned()),
        ProgressClass::Restored | ProgressClass::Retained | ProgressClass::New => None,
    };
    let state = group.state.as_deref().unwrap_or_default();
    let cause = if state.is_empty() {
        class.label().to_owned()
    } else {
        state.to_owned()
    };
    let label = group.label.map(String::from);
    let owner_lane = match group.owner {
        Some(owner) => String::from(owner),
        None => label.as_deref().unwrap_or(key.as_str()).to_owned(),
    };
    RequestProgress {
        key,
        label,
        latest_class: class,
        class: class.label().to_owned(),
        workflow_word: group.workflow_word.map(str::to_owned),
        behavior_checks: behavior,
        delivery,
        had_pass,
        had_fail,
        had_landed: group.had_landed,
        next_missing_proof,
        source: group.source.as_deref().unwrap_or_default().to_owned(),
        owner_lane,
        cause,
        milestone: None,
        reason: None,
        last_observed_at_ms: group.max_updated.or(group.max_started),
    }
}

/// One row of the classifier's shared `lane-classes.tsv`, keyed by its owner lane.
struct LaneClass {
    class: String,
    cause: String,
    next_action: Option<String>,
    milestone: Option<String>,
    reason: Option<String>,
}

/// The classifier's rows under `agent_dir`, keyed by owner. The file is a header line then one
/// tab-separated row per lane; a row without exactly 8 fields is skipped. A missing or unreadable
/// file gives no rows, so no request is overridden.
fn lane_classes(agent_dir: &Path) -> BTreeMap<String, LaneClass> {
    let text = std::fs::read_to_string(agent_dir.join("data").join("lane-classes.tsv")).unwrap_or_default();
    let mut rows = BTreeMap::new();
    for line in text.lines().skip(1) {
        let fields: Vec<&str> = line.split('\t').collect();
        let &[_lane, class, cause, owner, milestone, reason, next_action, _generated_ms] = fields.as_slice() else {
            continue;
        };
        rows.insert(
            owner.to_owned(),
            LaneClass {
                class: class.to_owned(),
                cause: cause.to_owned(),
                next_action: optional(next_action),
                milestone: optional(milestone),
                reason: optional(reason),
            },
        );
    }
    rows
}

/// A tab-separated field as an optional value: empty is absent.
fn optional(field: &str) -> Option<String> {
    (!field.is_empty()).then(|| field.to_owned())
}

/// A request whose owner lane has a classifier row takes that row's class, cause, next action,
/// milestone and reason. A request with no row keeps its own values, with milestone and reason null.
fn apply_lane_class(request: &mut RequestProgress, classes: &BTreeMap<String, LaneClass>) {
    let Some(row) = classes.get(&request.owner_lane) else {
        return;
    };
    request.class = row.class.clone();
    request.cause = row.cause.clone();
    request.next_missing_proof = row.next_action.clone();
    request.milestone = row.milestone.clone();
    request.reason = row.reason.clone();
}

/// Folds every lane run into its request and classifies each. Runs stream in run order and each
/// is folded into its request as it arrives; a request is classified once the runs end, and a
/// classified request the caller does not print is dropped at once. The requests are kept in
/// display order: newest run first, then key.
fn requests(
    conn: &Connection,
    classes: &BTreeMap<String, LaneClass>,
    keep_all: bool,
) -> anyhow::Result<ProgressSummary> {
    let mut groups: BTreeMap<Box<str>, Box<RequestGroup>> = BTreeMap::new();
    let mut shared = Shared::default();
    progress_rows::for_each(conn, |row, checks| {
        let key = key_of(row);
        if let Some(group) = groups.get_mut(key) {
            group.push(key, row, checks, keep_all, &mut shared);
        } else {
            let mut group = Box::new(RequestGroup::default());
            group.push(key, row, checks, keep_all, &mut shared);
            groups.insert(Box::from(key), group);
        }
    })?;
    let mut counts: [(ProgressClass, usize); 6] = ProgressClass::ALL.map(|class| (class, 0));
    let mut listed: Vec<(i64, RequestProgress)> = Vec::new();
    // Groups arrive in key order, so an equal newest run keeps the smaller key ahead.
    for (key, group) in groups {
        let newest = group.newest;
        let mut request = classify(String::from(key), *group);
        apply_lane_class(&mut request, classes);
        if let Some(entry) = counts.iter_mut().find(|(class, _)| *class == request.latest_class) {
            entry.1 += 1;
        }
        if keep_all {
            listed.push((newest, request));
        } else if request.class != ProgressClass::Retained.label() {
            let at = listed.partition_point(|(kept, kept_request)| {
                *kept > newest || (*kept == newest && kept_request.key < request.key)
            });
            if at < PRINTED {
                listed.insert(at, (newest, request));
                listed.truncate(PRINTED);
            }
        }
    }
    if keep_all {
        listed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.key.cmp(&b.1.key)));
    }
    Ok(ProgressSummary {
        counts,
        requests: listed.into_iter().map(|(_, request)| request).collect(),
    })
}

/// The text form: the six-class counts line, then one line per printed request, each naming
/// its class, key, next missing proof and source.
pub(crate) fn print_progress(progress: &ProgressSummary) {
    let line: Vec<String> = progress
        .counts
        .iter()
        .map(|(class, count)| format!("{} {count}", class.label()))
        .collect();
    println!("progress: {}", line.join(", "));
    for request in &progress.requests {
        println!(
            "  {:<10} {} missing {} source {} owner={} cause={}",
            request.class,
            request.key,
            request.next_missing_proof.as_deref().unwrap_or("-"),
            request.source,
            request.owner_lane,
            request.cause,
        );
    }
}

/// The text form when the archive could not be read.
pub(crate) fn print_unavailable(error: &str) {
    println!("progress: unavailable ({error})");
}

/// The `progress` json, written straight to `out`: per-class counts, then every deduped request, with
/// the keys and order the value tree had. No tree of values is built; each string, number and flag goes
/// through serde_json, so its bytes are the ones the tree printed. On an unreadable archive the caller
/// writes `{"error": …}` under this same key instead.
pub(crate) fn write_progress_json(out: &mut impl Write, progress: &ProgressSummary) -> io::Result<()> {
    out.write_all(b"{\"counts\":{")?;
    for (i, &(class, count)) in progress.counts.iter().enumerate() {
        if i > 0 {
            out.write_all(b",")?;
        }
        serde_json::to_writer(&mut *out, class.label())?;
        out.write_all(b":")?;
        serde_json::to_writer(&mut *out, &count)?;
    }
    out.write_all(b"},\"requests\":[")?;
    for (i, request) in progress.requests.iter().enumerate() {
        if i > 0 {
            out.write_all(b",")?;
        }
        write_request(&mut *out, request)?;
    }
    out.write_all(b"]}")
}

/// One request's object: the keys `write_progress_json` writes for every request, in that order.
fn write_request(out: &mut impl Write, request: &RequestProgress) -> io::Result<()> {
    out.write_all(b"{\"key\":")?;
    serde_json::to_writer(&mut *out, &request.key)?;
    out.write_all(b",\"label\":")?;
    serde_json::to_writer(&mut *out, request.label.as_deref().unwrap_or(request.key.as_str()))?;
    out.write_all(b",\"class\":")?;
    serde_json::to_writer(&mut *out, &request.class)?;
    out.write_all(b",\"workflowWord\":")?;
    serde_json::to_writer(&mut *out, &request.workflow_word)?;
    out.write_all(b",\"behaviorChecks\":[")?;
    for (i, check) in request.behavior_checks.iter().enumerate() {
        if i > 0 {
            out.write_all(b",")?;
        }
        out.write_all(b"{\"lane\":")?;
        serde_json::to_writer(&mut *out, &check.lane)?;
        out.write_all(b",\"kind\":")?;
        serde_json::to_writer(&mut *out, check.kind.label())?;
        out.write_all(b",\"sha\":")?;
        serde_json::to_writer(&mut *out, &check.sha)?;
        out.write_all(b"}")?;
    }
    out.write_all(b"],\"delivery\":[")?;
    for (i, stage) in request.delivery.iter().enumerate() {
        if i > 0 {
            out.write_all(b",")?;
        }
        out.write_all(b"{\"lane\":")?;
        serde_json::to_writer(&mut *out, &stage.lane)?;
        out.write_all(b",\"stage\":")?;
        serde_json::to_writer(&mut *out, &stage.stage)?;
        out.write_all(b",\"sha\":")?;
        serde_json::to_writer(&mut *out, &stage.sha)?;
        out.write_all(b"}")?;
    }
    out.write_all(b"],\"hadPass\":")?;
    serde_json::to_writer(&mut *out, &request.had_pass)?;
    out.write_all(b",\"hadFail\":")?;
    serde_json::to_writer(&mut *out, &request.had_fail)?;
    out.write_all(b",\"hadLanded\":")?;
    serde_json::to_writer(&mut *out, &request.had_landed)?;
    out.write_all(b",\"nextMissingProof\":")?;
    serde_json::to_writer(&mut *out, &request.next_missing_proof)?;
    out.write_all(b",\"source\":")?;
    serde_json::to_writer(&mut *out, &request.source)?;
    out.write_all(b",\"ownerLane\":")?;
    serde_json::to_writer(&mut *out, &request.owner_lane)?;
    out.write_all(b",\"cause\":")?;
    serde_json::to_writer(&mut *out, &request.cause)?;
    out.write_all(b",\"milestone\":")?;
    serde_json::to_writer(&mut *out, &request.milestone)?;
    out.write_all(b",\"reason\":")?;
    serde_json::to_writer(&mut *out, &request.reason)?;
    out.write_all(b",\"lastObservedAtMs\":")?;
    serde_json::to_writer(&mut *out, &request.last_observed_at_ms)?;
    out.write_all(b"}")
}

/// The rows of `project`'s lanes; every row when `project` is `None`.
pub(crate) fn in_project(rows: Vec<LaneRow>, project: Option<&Path>) -> Vec<LaneRow> {
    let Some(root) = project else {
        return rows;
    };
    let root = root.to_string_lossy().into_owned();
    rows.into_iter()
        .filter(|row| row.project.as_deref() == Some(root.as_str()))
        .collect()
}

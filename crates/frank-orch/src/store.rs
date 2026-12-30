// Ported from the orchestrate skill's scripts/orch/store.ts so `frank orch` and
// `bun scripts/orch/orch.ts` hold one byte-exact contract. Constants,
// messages and sort orders mirror that file. Where the JS sorts with
// localeCompare over values that are lowercase ASCII (verdicts, state words)
// or ASCII name fragments (ISO timestamps, pids, UUIDs in inbox filenames),
// a codepoint sort gives the same order; each such site names that
// assumption. Unhappy-path messages for spawned tools only approximate the
// Node error text (the store contract there is "<command> failed", exit 1).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const UNIT_HEADER: &str = "id\ttrack\tstate\tbranch\tpr\tsha\tbrief";
/// The units.tsv header of the one build that wrote the note as column 8, before the note moved to
/// unit-notes.tsv. Such a file still reads; the next save writes UNIT_HEADER.
const UNIT_HEADER_NOTE_COLUMN: &str = "id\ttrack\tstate\tbranch\tpr\tsha\tbrief\tnote";

/// The sidecar that holds each unit's note: `unit TAB note`, one row per unit with a note. The
/// note is the reason a landing refused the unit; units.tsv keeps its seven columns, which the
/// orchestrate skill's script reads byte for byte.
const UNIT_NOTES: &str = "unit-notes.tsv";
const UNIT_NOTES_HEADER: &str = "unit\tnote";
pub(crate) const LEDGER_HEADER: &str = "pr\tsha\tverdict\tevidence\tverifier\tts";
const LOCK_FILE: &str = ".orch.lock";
/// The sidecar every unit state change appends one row to, beside `units.tsv`: `ts TAB unit TAB
/// from TAB to TAB writer`. It lives here, not beside `pool.rs`'s ATTEMPTS, because the store is
/// its only writer and must append it under the lock it writes `units.tsv` under.
pub(crate) const UNIT_AUDIT: &str = "unit-audit.tsv";
const UNIT_AUDIT_HEADER: &str = "ts\tunit\tfrom\tto\twriter";
/// The lane a pool launch gave each running unit: one `unit TAB lane TAB daemon_pid` row per unit.
/// A `frank orch unit set` that changes a live-owned unit's state is refused while the row lives.
const UNIT_OWNERS: &str = "unit-owners.tsv";
/// The writer's command line is cut to this many characters in the audit row.
const AUDIT_COMMAND_CHARS: usize = 200;

/// The unit states that put a pointer in the inbox: a unit set to one of them is waiting on a person.
const INBOX_STATES: &[&str] = &["blocked", "awaiting-look"];

pub(crate) const VERDICTS: &[&str] = &[
    "gated-green",
    "live-ui-verified",
    "unit-test-verified",
    "type-check-only",
    "verifier-blocked",
    "verifier-failed",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub id: String,
    pub track: String,
    pub state: String,
    pub branch: String,
    pub pr: String,
    pub sha: String,
    pub brief: String,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerEntry {
    pub pr: String,
    pub sha: String,
    pub verdict: String,
    pub evidence: String,
    pub verifier: String,
    pub ts: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxPointer {
    pub ts: String,
    pub agent: String,
    pub unit: String,
    pub status: String,
    pub report: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxPushResult {
    pub pointer: InboxPointer,
    pub filename: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenGate {
    pub id: String,
    pub question: String,
    pub options: String,
    pub default_answer: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGate {
    pub id: String,
    pub question: String,
    pub options: String,
    pub default_answer: String,
    pub answer: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Open(OpenGate),
    Resolved(ResolvedGate),
}

impl Gate {
    pub(crate) fn id(&self) -> &str {
        match self {
            Gate::Open(gate) => &gate.id,
            Gate::Resolved(gate) => &gate.id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontierPrState {
    Open,
    Merged,
    Closed,
}

impl FrontierPrState {
    pub fn label(self) -> &'static str {
        match self {
            FrontierPrState::Open => "OPEN",
            FrontierPrState::Merged => "MERGED",
            FrontierPrState::Closed => "CLOSED",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontierPr {
    pub pr: i64,
    pub branches: String,
    pub sha: String,
    pub state: FrontierPrState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frontier {
    pub generation: i64,
    pub prs: Vec<FrontierPr>,
    pub lowest_unmerged: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingLine {
    pub number: i64,
    pub line: String,
}

/// Ordered string -> count record. countValues orders keys with
/// localeCompare; the values that reach it (verdicts, state words) are
/// lowercase ASCII where codepoint order and locale order agree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Counts(pub Vec<(String, i64)>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusSummary {
    pub unit_states: Counts,
    pub ledger_verdicts: Counts,
    pub frontier_generation: i64,
    pub open_gate_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReport {
    pub units: Vec<Unit>,
    pub ledger: Vec<LedgerEntry>,
    pub frontier: Frontier,
    pub gates: Vec<Gate>,
    pub summary: StatusSummary,
    pub changed: String,
}

pub enum OrchError {
    /// `error: <message>` on stderr plus the root help, exit 1.
    Usage(String),
    /// `error: <message>` on stderr, exit 1.
    User(String),
    /// Exit 2; with output the CLI emits it on stdout instead of stderr.
    NotFound(String, Option<Json>),
}

pub type StoreResult<T> = Result<T, OrchError>;

/// A unit brief as the refill pool reads it: an absolute path as given, else joined onto the store
/// directory. `unit add` and the daemon log share this so a relative brief is judged once.
pub fn resolve_brief(store_dir: &Path, brief: &str) -> PathBuf {
    let path = Path::new(brief);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        store_dir.join(path)
    }
}

/// The JSON value behind a store result or `--json` output, kept in
/// construction order the way JSON.stringify walks an object literal.
pub enum Json {
    Str(String),
    Int(i64),
    Null,
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn counts(value: &Counts) -> Json {
        Json::Obj(
            value
                .0
                .iter()
                .map(|(name, count)| (name.clone(), Json::Int(*count)))
                .collect(),
        )
    }
    pub fn unit(value: &Unit) -> Json {
        Json::Obj(vec![
            ("id".into(), Json::Str(value.id.clone())),
            ("track".into(), Json::Str(value.track.clone())),
            ("state".into(), Json::Str(value.state.clone())),
            ("branch".into(), Json::Str(value.branch.clone())),
            ("pr".into(), Json::Str(value.pr.clone())),
            ("sha".into(), Json::Str(value.sha.clone())),
            ("brief".into(), Json::Str(value.brief.clone())),
            ("note".into(), Json::Str(value.note.clone())),
        ])
    }
    pub fn ledger(value: &LedgerEntry) -> Json {
        Json::Obj(vec![
            ("pr".into(), Json::Str(value.pr.clone())),
            ("sha".into(), Json::Str(value.sha.clone())),
            ("verdict".into(), Json::Str(value.verdict.clone())),
            ("evidence".into(), Json::Str(value.evidence.clone())),
            ("verifier".into(), Json::Str(value.verifier.clone())),
            ("ts".into(), Json::Str(value.ts.clone())),
        ])
    }
    pub fn gate(value: &Gate) -> Json {
        match value {
            Gate::Open(gate) => Json::Obj(vec![
                ("kind".into(), Json::Str("open".into())),
                ("id".into(), Json::Str(gate.id.clone())),
                ("question".into(), Json::Str(gate.question.clone())),
                ("options".into(), Json::Str(gate.options.clone())),
                (
                    "defaultAnswer".into(),
                    Json::Str(gate.default_answer.clone()),
                ),
            ]),
            Gate::Resolved(gate) => Json::Obj(vec![
                ("kind".into(), Json::Str("resolved".into())),
                ("id".into(), Json::Str(gate.id.clone())),
                ("question".into(), Json::Str(gate.question.clone())),
                ("options".into(), Json::Str(gate.options.clone())),
                (
                    "defaultAnswer".into(),
                    Json::Str(gate.default_answer.clone()),
                ),
                ("answer".into(), Json::Str(gate.answer.clone())),
            ]),
        }
    }
    pub fn frontier(value: &Frontier) -> Json {
        Json::Obj(vec![
            ("generation".into(), Json::Int(value.generation)),
            (
                "prs".into(),
                Json::Arr(
                    value
                        .prs
                        .iter()
                        .map(|row| {
                            Json::Obj(vec![
                                ("pr".into(), Json::Int(row.pr)),
                                ("branches".into(), Json::Str(row.branches.clone())),
                                ("sha".into(), Json::Str(row.sha.clone())),
                                ("state".into(), Json::Str(row.state.label().to_owned())),
                            ])
                        })
                        .collect(),
                ),
            ),
            (
                "lowestUnmerged".into(),
                value.lowest_unmerged.map(Json::Int).unwrap_or(Json::Null),
            ),
        ])
    }
    pub(crate) fn summary(value: &StatusSummary) -> Json {
        Json::Obj(vec![
            ("unitStates".into(), Json::counts(&value.unit_states)),
            (
                "ledgerVerdicts".into(),
                Json::counts(&value.ledger_verdicts),
            ),
            (
                "frontierGeneration".into(),
                Json::Int(value.frontier_generation),
            ),
            (
                "openGateIds".into(),
                Json::Arr(
                    value
                        .open_gate_ids
                        .iter()
                        .map(|id| Json::Str(id.clone()))
                        .collect(),
                ),
            ),
        ])
    }
    pub fn status(value: &StatusReport) -> Json {
        Json::Obj(vec![
            (
                "units".into(),
                Json::Arr(value.units.iter().map(Json::unit).collect()),
            ),
            (
                "ledger".into(),
                Json::Arr(value.ledger.iter().map(Json::ledger).collect()),
            ),
            ("frontier".into(), Json::frontier(&value.frontier)),
            (
                "gates".into(),
                Json::Arr(value.gates.iter().map(Json::gate).collect()),
            ),
            ("summary".into(), Json::summary(&value.summary)),
            ("changed".into(), Json::Str(value.changed.clone())),
        ])
    }
    pub fn standing(value: &StandingLine) -> Json {
        Json::Obj(vec![
            ("number".into(), Json::Int(value.number)),
            ("line".into(), Json::Str(value.line.clone())),
        ])
    }
    pub fn pointer(value: &InboxPointer) -> Json {
        Json::Obj(vec![
            ("ts".into(), Json::Str(value.ts.clone())),
            ("agent".into(), Json::Str(value.agent.clone())),
            ("unit".into(), Json::Str(value.unit.clone())),
            ("status".into(), Json::Str(value.status.clone())),
            ("report".into(), Json::Str(value.report.clone())),
        ])
    }
    fn render(&self, out: &mut String) {
        match self {
            Json::Str(value) => push_js_string(out, value),
            Json::Int(value) => out.push_str(&value.to_string()),
            Json::Null => out.push_str("null"),
            Json::Arr(values) => {
                out.push('[');
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    value.render(out);
                }
                out.push(']');
            }
            Json::Obj(entries) => {
                out.push('{');
                for (index, (name, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    push_js_string(out, name);
                    out.push(':');
                    value.render(out);
                }
                out.push('}');
            }
        }
    }
    fn indented(&self, out: &mut String, depth: usize) {
        let pad = |out: &mut String, depth: usize| {
            for _ in 0..depth {
                out.push_str("  ");
            }
        };
        match self {
            Json::Arr(values) if !values.is_empty() => {
                out.push('[');
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push('\n');
                    pad(out, depth + 1);
                    value.indented(out, depth + 1);
                }
                out.push('\n');
                pad(out, depth);
                out.push(']');
            }
            Json::Obj(entries) if !entries.is_empty() => {
                out.push('{');
                for (index, (name, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push('\n');
                    pad(out, depth + 1);
                    push_js_string(out, name);
                    out.push_str(": ");
                    value.indented(out, depth + 1);
                }
                out.push('\n');
                pad(out, depth);
                out.push('}');
            }
            other => other.render(out),
        }
    }
    pub(crate) fn stringify(&self) -> String {
        let mut out = String::new();
        self.render(&mut out);
        out
    }
    pub fn stringify_indented(&self) -> String {
        let mut out = String::new();
        self.indented(&mut out, 0);
        out
    }
}

/// JSON.stringify's string rules: quote, backslash and control characters
/// escape; everything else is literal.
fn push_js_string(out: &mut String, value: &str) {
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            character if (character as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => out.push(character),
        }
    }
    out.push('"');
}

pub fn parse_verdict(value: &str) -> StoreResult<String> {
    if VERDICTS.contains(&value) {
        Ok(value.to_owned())
    } else {
        // Built from VERDICTS so the message cannot drift from the set it names.
        let (last, rest) = VERDICTS.split_last().expect("VERDICTS is not empty");
        Err(OrchError::User(format!(
            "verdict must be {}, or {last}",
            rest.join(", ")
        )))
    }
}

fn clean_cell(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|character| {
            if matches!(character, '\t' | '\n' | '\r') {
                ' '
            } else {
                character
            }
        })
        .collect();
    // A bare `-` is the no-value cell (a ledger row with no PR, an earlier issue): text, not a formula.
    if cleaned != "-" && cleaned.starts_with(['=', '+', '-', '@']) {
        format!("'{cleaned}")
    } else {
        cleaned
    }
}

fn required_cell(value: &str, label: &str) -> StoreResult<String> {
    let cleaned = clean_cell(value);
    if cleaned.trim().is_empty() {
        return Err(OrchError::User(format!("{label} must not be empty")));
    }
    Ok(cleaned)
}

fn required_line(value: &str, label: &str) -> StoreResult<String> {
    let cleaned: String = value
        .chars()
        .map(|character| {
            if matches!(character, '\n' | '\r') {
                ' '
            } else {
                character
            }
        })
        .collect();
    let cleaned = cleaned.trim().to_owned();
    if cleaned.is_empty() {
        return Err(OrchError::User(format!("{label} must not be empty")));
    }
    Ok(cleaned)
}

fn positive_integer(value: i64, label: &str) -> StoreResult<i64> {
    if value < 1 {
        return Err(OrchError::User(format!(
            "{label} must be a positive integer"
        )));
    }
    Ok(value)
}

fn uuid_next() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn pid_next() -> u32 {
    std::process::id()
}

/// Create `path` with `contents` already in it: the contents go to a temp file that is then hard-linked
/// to `path`, which fails with AlreadyExists when `path` is there, as `create_new` does. A lock is
/// never visible empty, even to a writer that dies right after it is created.
fn create_exclusive(path: &Path, contents: &str) -> Result<(), std::io::Error> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let temp = path.with_file_name(format!(
        "{LOCK_FILE}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut handle = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let written = handle.write_all(contents.as_bytes());
    drop(handle);
    let linked = written.and_then(|()| fs::hard_link(&temp, path));
    let _ = fs::remove_file(&temp);
    linked
}

fn write_durable(path: &Path, contents: &str) -> StoreResult<()> {
    frank_fs::durable_write::durable_write(path, contents.as_bytes())
        .map_err(|error| OrchError::User(format!("{error:#}")))
}

fn write_if_missing(path: &Path, contents: &str) -> StoreResult<()> {
    if !path.exists() {
        write_durable(path, contents)?;
    }
    Ok(())
}

/// requiredFile: a missing file reads as "not initialized", naming the
/// directory that holds it.
fn required_file(path: &Path) -> StoreResult<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let directory = path
                .parent()
                .map(|parent| parent.to_string_lossy().into_owned())
                .unwrap_or_default();
            Err(OrchError::User(format!(
                "store is not initialized at {directory}; run orch init"
            )))
        }
        Err(error) => Err(OrchError::User(error.to_string())),
    }
}

/// holderIsDead: `kill(pid, 0)` success or any non-ESRCH outcome reads alive; ESRCH reads dead.
/// An empty holder reads dead: `create_exclusive` never leaves one, so a dead writer left it.
pub(crate) fn holder_is_dead(holder: &str) -> bool {
    if holder.is_empty() {
        return true;
    }
    let Ok(pid) = holder.parse::<u32>() else {
        return false;
    };
    if pid == 0 || pid.to_string() != holder {
        return false;
    }
    // A pid above i32::MAX wraps in `as c_int` and kill(negative, 0) probes a process group.
    let Ok(pid) = i32::try_from(pid) else {
        return true;
    };
    let killed = unsafe { libc::kill(pid, 0) };
    if killed == 0 {
        return false;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

struct LockState {
    path: PathBuf,
    pid: String,
    /// Set only once this process created the lock file, so a failed acquire never releases a lock.
    owned: bool,
}

/// The store-lock-held error, naming whoever the lock file at `path` names now.
fn held_by(path: &Path) -> OrchError {
    let holder = fs::read_to_string(path)
        .map(|text| text.trim().to_owned())
        .map(|holder| {
            if holder.is_empty() {
                "unknown".to_owned()
            } else {
                holder
            }
        })
        .unwrap_or_else(|_| "unknown".to_owned());
    OrchError::User(format!("store lock held by pid {holder}"))
}

impl LockState {
    fn create(&self) -> Result<(), std::io::Error> {
        create_exclusive(&self.path, &format!("{}\n", self.pid))
    }
    /// Replace the lock whose text was `judged` (the holder this writer found dead, or stole with
    /// force). Takeovers are serialised by an OS lock on `store`, which the kernel releases when its
    /// holder dies. The `<LOCK_FILE>.takeover` claim stays because older binaries honour only it and
    /// ignore the OS lock. They only ever remove their own claim and create it exclusively, so under
    /// the OS lock a dead claim can be removed: no current writer is between judging and removing it,
    /// and an older one cannot create while it exists.
    fn take_over(&self, store: &Path, judged: &str) -> StoreResult<()> {
        let directory =
            fs::File::open(store).map_err(|error| OrchError::User(error.to_string()))?;
        match directory.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(OrchError::User(
                    "store lock takeover is claimed by another writer".to_owned(),
                ));
            }
            Err(fs::TryLockError::Error(error)) => {
                return Err(OrchError::User(error.to_string()));
            }
        }
        let claim = PathBuf::from(format!("{}.takeover", self.path.display()));
        let line = format!("{}\n", self.pid);
        let mut claimed = create_exclusive(&claim, &line);
        if claimed
            .as_ref()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists)
            && fs::read_to_string(&claim).is_ok_and(|text| holder_is_dead(text.trim()))
        {
            let _ = fs::remove_file(&claim);
            claimed = create_exclusive(&claim, &line);
        }
        match claimed {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(OrchError::User(format!(
                    "store lock takeover is claimed by another writer; if none is running, remove {}",
                    claim.display()
                )));
            }
            Err(error) => return Err(OrchError::User(error.to_string())),
        }
        let outcome = self.replace_judged(judged);
        let _ = fs::remove_file(&claim);
        outcome
    }
    /// Under the claim: unlink the lock only while it still names `judged`, then create our own.
    fn replace_judged(&self, judged: &str) -> StoreResult<()> {
        match fs::read_to_string(&self.path) {
            Ok(text) if text.trim() == judged => {
                let _ = fs::remove_file(&self.path);
            }
            Ok(_) => return Err(held_by(&self.path)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(OrchError::User(error.to_string())),
        }
        match self.create() {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(held_by(&self.path))
            }
            Err(error) => Err(OrchError::User(error.to_string())),
        }
    }
    /// release unlinks the file only while it still names this pid.
    fn release(&self) {
        if let Ok(holder) = fs::read_to_string(&self.path)
            && holder.trim() == self.pid
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Drop for LockState {
    fn drop(&mut self) {
        if self.owned {
            self.release();
        }
    }
}

fn acquire_lock(
    store: &Path,
    force: bool,
    warn: &mut impl FnMut(String),
) -> StoreResult<LockState> {
    let mut state = LockState {
        path: store.join(LOCK_FILE),
        pid: format!("{}", pid_next()),
        owned: false,
    };
    let created = state.create();
    if let Err(error) = &created
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        // store.ts rethrows the non-EEXIST create error.
        return Err(OrchError::User(error.to_string()));
    }
    if created.is_ok() {
        state.owned = true;
        return Ok(state);
    }
    // An empty holder is tested as empty (dead) before it is labelled `unknown` for the messages.
    let raw = fs::read_to_string(&state.path).map(|text| text.trim().to_owned());
    let dead = raw.as_deref().is_ok_and(holder_is_dead);
    let judged = raw.as_deref().unwrap_or_default().to_owned();
    let holder = match raw {
        Ok(text) if !text.is_empty() => text,
        _ => "unknown".to_owned(),
    };
    if dead {
        warn(format!("replacing stale store lock (pid {holder} is dead)"));
    } else if force {
        warn(format!("stealing store lock held by pid {holder}"));
    } else {
        return Err(OrchError::User(format!("store lock held by pid {holder}")));
    }
    state.take_over(store, &judged)?;
    state.owned = true;
    Ok(state)
}

/// Read a TSV file whose header is one of `accepted`, each with the row width that header implies.
fn read_tsv(path: &Path, accepted: &[(&str, usize)]) -> StoreResult<Vec<Vec<String>>> {
    let text = required_file(path)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let remainder = text.replace('\r', "");
    let mut lines = remainder.split('\n');
    let header = lines.next().unwrap_or("");
    let Some(&(_, width)) = accepted.iter().find(|(known, _)| *known == header) else {
        return Err(OrchError::User(format!("{name} has an invalid header")));
    };
    lines
        .filter(|line| !line.is_empty())
        .map(|line| {
            let cells: Vec<String> = line.split('\t').map(str::to_owned).collect();
            if cells.len() != width {
                return Err(OrchError::User(format!("{name} has a malformed row")));
            }
            Ok(cells)
        })
        .collect()
}

fn write_tsv(path: &Path, header: &str, rows: &[Vec<String>]) -> StoreResult<()> {
    let body = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| clean_cell(cell))
                .collect::<Vec<_>>()
                .join("\t")
        })
        .collect::<Vec<_>>()
        .join("\n");
    write_durable(
        path,
        &format!(
            "{header}\n{body}{}",
            if body.is_empty() { "" } else { "\n" }
        ),
    )
}

/// The notes sidecar's text; an absent file reads as no notes.
fn read_unit_notes(store: &Path) -> StoreResult<HashMap<String, String>> {
    let text = match fs::read_to_string(store.join(UNIT_NOTES)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(OrchError::User(format!("reading {UNIT_NOTES}: {error}"))),
    };
    let mut notes = HashMap::new();
    for line in text.lines().skip(1).filter(|line| !line.is_empty()) {
        let Some((unit, note)) = line.split_once('\t') else {
            return Err(OrchError::User(format!(
                "{UNIT_NOTES}: malformed row {line:?}"
            )));
        };
        notes.insert(unit.to_owned(), note.to_owned());
    }
    Ok(notes)
}

fn read_units(store: &Path) -> StoreResult<Vec<Unit>> {
    // units.tsv is read before the notes: save_units writes the notes first, so a row this read
    // sees in its new state always finds its note in the notes file read next.
    let rows = read_tsv(
        &store.join("units.tsv"),
        &[(UNIT_HEADER, 7), (UNIT_HEADER_NOTE_COLUMN, 8)],
    )?;
    let notes = read_unit_notes(store)?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let id = row.first().cloned().unwrap_or_default();
            // A file written with the note as column 8 keeps it until the next save moves it.
            let note = notes
                .get(&id)
                .cloned()
                .or_else(|| row.get(7).cloned())
                .unwrap_or_default();
            Unit {
                note,
                track: row.get(1).cloned().unwrap_or_default(),
                state: row.get(2).cloned().unwrap_or_default(),
                branch: row.get(3).cloned().unwrap_or_default(),
                pr: row.get(4).cloned().unwrap_or_default(),
                sha: row.get(5).cloned().unwrap_or_default(),
                brief: row.get(6).cloned().unwrap_or_default(),
                id,
            }
        })
        .collect())
}

/// The lane the pool launched for a running unit, and the daemon pid that launched it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitOwner {
    pub lane: String,
    pub pid: u32,
}

/// The text of the owner sidecar; an absent file reads as empty.
fn read_unit_owners_text(store: &Path) -> StoreResult<String> {
    match fs::read_to_string(store.join(UNIT_OWNERS)) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(OrchError::User(format!("reading {UNIT_OWNERS}: {error}"))),
    }
}

pub(crate) fn read_unit_owners(store: &Path) -> StoreResult<Vec<(String, UnitOwner)>> {
    let text = read_unit_owners_text(store)?;
    text.lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let malformed = || OrchError::User(format!("{UNIT_OWNERS}: malformed row {line:?}"));
            let [unit, lane, pid] = line.split('\t').collect::<Vec<_>>()[..] else {
                return Err(malformed());
            };
            let pid = pid.parse().map_err(|_| malformed())?;
            Ok((
                unit.to_owned(),
                UnitOwner {
                    lane: lane.to_owned(),
                    pid,
                },
            ))
        })
        .collect()
}

/// The sidecar text for `rows`.
fn unit_owners_text(rows: &[(String, UnitOwner)]) -> String {
    rows.iter()
        .map(|(unit, owner)| format!("{unit}\t{}\t{}\n", owner.lane, owner.pid))
        .collect()
}

fn save_unit_owners(store: &Path, rows: &[(String, UnitOwner)]) -> StoreResult<()> {
    let text = unit_owners_text(rows);
    frank_fs::durable_write::durable_write(&store.join(UNIT_OWNERS), text.as_bytes())
        .map_err(|error| OrchError::User(format!("writing {UNIT_OWNERS}: {error:#}")))
}

/// The owner row of unit `id` when its daemon is alive.
pub(crate) fn live_unit_owner(store: &Path, id: &str) -> StoreResult<Option<UnitOwner>> {
    Ok(read_unit_owners(store)?
        .into_iter()
        .find(|(unit, _)| unit == id)
        .map(|(_, owner)| owner)
        .filter(|owner| !holder_is_dead(&owner.pid.to_string())))
}

fn unit_cells(unit: &Unit) -> Vec<String> {
    vec![
        unit.id.clone(),
        unit.track.clone(),
        unit.state.clone(),
        unit.branch.clone(),
        unit.pr.clone(),
        unit.sha.clone(),
        unit.brief.clone(),
    ]
}

/// Writes the notes first and units.tsv second. A failed write returns before the row that the
/// note belongs to is published, so a retry still sees the unit in its old state and rewrites both.
fn save_units(store: &Path, rows: &[Unit]) -> StoreResult<()> {
    let mut notes = format!("{UNIT_NOTES_HEADER}\n");
    for unit in rows.iter().filter(|unit| !unit.note.is_empty()) {
        notes.push_str(&format!("{}\t{}\n", unit.id, clean_cell(&unit.note)));
    }
    frank_fs::durable_write::durable_write(&store.join(UNIT_NOTES), notes.as_bytes())
        .map_err(|error| OrchError::User(format!("writing {UNIT_NOTES}: {error:#}")))?;
    write_tsv(
        &store.join("units.tsv"),
        UNIT_HEADER,
        &rows.iter().map(unit_cells).collect::<Vec<_>>(),
    )
}

/// One unit row's state change: the unit, the state it left (empty for a new row) and the state
/// it reached.
struct UnitChange<'a> {
    id: &'a str,
    from: &'a str,
    to: &'a str,
}

/// Who wrote the change: this process's id, its parent's id, and its command line cut to
/// `AUDIT_COMMAND_CHARS` characters.
fn writer_next() -> String {
    let command: String = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(AUDIT_COMMAND_CHARS)
        .collect();
    // SAFETY: getppid takes no arguments and cannot fail.
    let parent = unsafe { libc::getppid() };
    format!("pid={} ppid={} cmd={}", std::process::id(), parent, command)
}

/// Append one audit row per change, writing the header first when the file is new. Callers hold
/// the store lock and have just written `units.tsv`. A failed append is logged, not returned: the
/// change is already written, and a claim must not report failure for a state it has set.
fn append_unit_audit(store: &Path, changes: &[UnitChange]) {
    if changes.is_empty() {
        return;
    }
    let path = store.join(UNIT_AUDIT);
    let mut text = if path.exists() {
        String::new()
    } else {
        format!("{}\n", UNIT_AUDIT_HEADER)
    };
    let ts = now_iso();
    let writer = writer_next();
    for change in changes {
        text.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            clean_cell(&ts),
            clean_cell(change.id),
            clean_cell(change.from),
            clean_cell(change.to),
            clean_cell(&writer),
        ));
    }
    let appended = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(text.as_bytes()));
    if let Err(error) = appended {
        eprintln!(
            "frank-coding: {} not appended, the unit change stands: {}",
            UNIT_AUDIT, error
        );
    }
}

fn read_ledger(store: &Path) -> StoreResult<Vec<LedgerEntry>> {
    read_tsv(&store.join("ledger.tsv"), &[(LEDGER_HEADER, 6)]).and_then(|rows| {
        rows.into_iter()
            .map(|row| {
                let raw_verdict = row.get(2).cloned().unwrap_or_default();
                if !VERDICTS.contains(&raw_verdict.as_str()) {
                    return Err(OrchError::User(format!(
                        "ledger.tsv has invalid verdict {raw_verdict}"
                    )));
                }
                Ok(LedgerEntry {
                    pr: row.first().cloned().unwrap_or_default(),
                    sha: row.get(1).cloned().unwrap_or_default(),
                    verdict: raw_verdict,
                    evidence: row.get(3).cloned().unwrap_or_default(),
                    verifier: row.get(4).cloned().unwrap_or_default(),
                    ts: row.get(5).cloned().unwrap_or_default(),
                })
            })
            .collect()
    })
}

/// The pr cell of a ledger row: the PR number, or `-` for a unit with no PR.
const LEDGER_NO_PR: &str = "-";

fn ledger_pr_cell(pr: Option<i64>) -> StoreResult<String> {
    match pr {
        Some(number) => Ok(positive_integer(number, "PR")?.to_string()),
        None => Ok(LEDGER_NO_PR.to_owned()),
    }
}

fn ledger_cells(row: &LedgerEntry) -> Vec<String> {
    vec![
        row.pr.clone(),
        row.sha.clone(),
        row.verdict.clone(),
        row.evidence.clone(),
        row.verifier.clone(),
        row.ts.clone(),
    ]
}

fn save_ledger(store: &Path, rows: &[LedgerEntry]) -> StoreResult<()> {
    write_tsv(
        &store.join("ledger.tsv"),
        LEDGER_HEADER,
        &rows.iter().map(ledger_cells).collect::<Vec<_>>(),
    )
}

/// readPointers lists `*.tsv` files sorted by name; their names are
/// ISO-timestamp, pid and UUID fragments, ASCII where localeCompare is the
/// codepoint order.
/// The `.inbox-drain-*` directory a drain left, the first by name when several are there.
/// `inbox_drain` renames `inbox/` to one of these before it recreates `inbox/`.
fn inbox_orphan(root: &Path) -> StoreResult<Option<PathBuf>> {
    if !root.is_dir() {
        return Ok(None);
    }
    let entries = fs::read_dir(root).map_err(|error| OrchError::User(error.to_string()))?;
    let mut orphans = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| OrchError::User(error.to_string()))?;
        if entry.file_name().to_string_lossy().starts_with(".inbox-drain-") {
            orphans.push(entry.path());
        }
    }
    orphans.sort();
    Ok(orphans.into_iter().next())
}

fn not_initialized(root: &Path) -> OrchError {
    OrchError::User(format!(
        "store is not initialized at {}; run orch init",
        root.to_string_lossy()
    ))
}

/// The inbox directory a write uses. Callers hold the store lock, so no drain is running: a missing
/// `inbox/` with a `.inbox-drain-*` directory is a drain that died between its rename and its create,
/// and that directory becomes `inbox/` again.
fn inbox_dir(root: &Path) -> StoreResult<PathBuf> {
    let inbox = root.join("inbox");
    if inbox.exists() {
        return Ok(inbox);
    }
    let orphan = inbox_orphan(root)?.ok_or_else(|| not_initialized(root))?;
    fs::rename(&orphan, &inbox).map_err(|error| OrchError::User(error.to_string()))?;
    Ok(inbox)
}

/// The directory a read lists. A read never renames: a `.inbox-drain-*` directory may be a drain
/// that is still running, and the reader lists its pointers as they are.
fn inbox_read_dir(root: &Path) -> StoreResult<PathBuf> {
    let inbox = root.join("inbox");
    if inbox.exists() {
        return Ok(inbox);
    }
    inbox_orphan(root)?.ok_or_else(|| not_initialized(root))
}

fn read_pointers(directory: &Path) -> StoreResult<Vec<InboxPointer>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = directory
                .parent()
                .map(|parent| parent.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Err(OrchError::User(format!(
                "store is not initialized at {parent}; run orch init"
            )));
        }
        Err(error) => return Err(OrchError::User(error.to_string())),
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_file())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tsv"))
        .collect();
    names.sort();
    let mut result = Vec::new();
    for name in &names {
        let raw = fs::read_to_string(directory.join(name))
            .map_err(|error| OrchError::User(error.to_string()))?;
        // replace(/\r?\n$/, ""): one trailing newline pair, not a burst.
        let stripped = raw.strip_suffix('\n').unwrap_or(&raw);
        let stripped = stripped.strip_suffix('\r').unwrap_or(stripped);
        let row: Vec<&str> = stripped.split('\t').collect();
        if stripped.contains(['\r', '\n']) || row.len() != 5 {
            return Err(OrchError::User(format!(
                "inbox pointer {name} is malformed"
            )));
        }
        result.push(InboxPointer {
            ts: row[0].to_owned(),
            agent: row[1].to_owned(),
            unit: row[2].to_owned(),
            status: row[3].to_owned(),
            report: row[4].to_owned(),
        });
    }
    Ok(result)
}

fn render_gates(rows: &[Gate]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let blocks = rows
        .iter()
        .map(|gate| match gate {
            Gate::Open(gate) => format!(
                "## {}\n\n- Status: open\n- Question: {}\n- Options: {}\n- Default: {}",
                gate.id, gate.question, gate.options, gate.default_answer
            ),
            Gate::Resolved(gate) => format!(
                "## {}\n\n- Status: resolved\n- Question: {}\n- Options: {}\n- Default: {}\n- Answer: {}",
                gate.id, gate.question, gate.options, gate.default_answer, gate.answer
            ),
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    format!("# Gates\n\n{blocks}\n")
}

/// readGates: an empty file parses to no gates; anything else must carry the
/// `# Gates` heading with one `## id` block per gate.
fn read_gates(raw: &str) -> StoreResult<Vec<Gate>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    const PREFIX: &str = "# Gates\n\n## ";
    if !raw.starts_with(PREFIX) {
        return Err(OrchError::User(
            "gates.md has an invalid heading".to_owned(),
        ));
    }
    let mut result = Vec::new();
    for block in raw[PREFIX.len()..].split("\n\n## ") {
        result.push(parse_gate(block)?);
    }
    let mut ids: Vec<&str> = result.iter().map(Gate::id).collect();
    ids.sort();
    ids.dedup();
    if ids.len() != result.len() {
        return Err(OrchError::User(
            "gates.md has duplicate gate ids".to_owned(),
        ));
    }
    Ok(result)
}

/// One gate block: the `## id` line, then `- Name: value` lines. The field
/// name runs to the first ": ", the value is the rest.
fn parse_gate(block: &str) -> StoreResult<Gate> {
    let lines: Vec<&str> = block
        .split('\n')
        .filter(|value| !value.is_empty())
        .collect();
    let id = lines.first().copied().unwrap_or("").to_owned();
    let mut fields: HashMap<String, String> = HashMap::new();
    for value in lines.iter().skip(1) {
        let Some(rest) = value.strip_prefix("- ") else {
            return Err(OrchError::User(format!(
                "gates.md has a malformed gate {id}"
            )));
        };
        let Some((name, field)) = rest.split_once(": ") else {
            return Err(OrchError::User(format!(
                "gates.md has a malformed gate {id}"
            )));
        };
        fields.insert(name.to_owned(), field.to_owned());
    }
    let question = fields.get("Question");
    let options = fields.get("Options");
    let default = fields.get("Default");
    let (Some(question), Some(options), Some(default)) = (question, options, default) else {
        return Err(OrchError::User(format!(
            "gates.md has a malformed gate {id}"
        )));
    };
    let status = fields.get("Status").map(String::as_str).unwrap_or("");
    match (status, fields.get("Answer")) {
        ("open", _) => Ok(Gate::Open(OpenGate {
            id: id.clone(),
            question: question.clone(),
            options: options.clone(),
            default_answer: default.clone(),
        })),
        ("resolved", Some(answer)) => Ok(Gate::Resolved(ResolvedGate {
            id: id.clone(),
            question: question.clone(),
            options: options.clone(),
            default_answer: default.clone(),
            answer: answer.clone(),
        })),
        (status, _) => Err(OrchError::User(format!(
            "gates.md has invalid status {status}"
        ))),
    }
}

fn parse_frontier(raw: &str) -> StoreResult<Frontier> {
    let value: serde_json::Value = match serde_json::from_str(raw) {
        Ok(value) => value,
        Err(_) => {
            return Err(OrchError::User(
                "frontier.json is not valid JSON".to_owned(),
            ));
        }
    };
    let Some(object) = value.as_object() else {
        return Err(OrchError::User(
            "frontier.json must contain an object".to_owned(),
        ));
    };
    if object.is_empty() {
        return Ok(Frontier {
            generation: 0,
            prs: Vec::new(),
            lowest_unmerged: None,
        });
    }
    let Some(generation) =
        valid_frontier_number(object.get("generation")).filter(|generation| *generation >= 0)
    else {
        return Err(OrchError::User(
            "frontier.json has an invalid shape".to_owned(),
        ));
    };
    let Some(rows) = object.get("prs").and_then(serde_json::Value::as_array) else {
        return Err(OrchError::User(
            "frontier.json has an invalid shape".to_owned(),
        ));
    };
    let lowest_unmerged = match object.get("lowestUnmerged") {
        Some(serde_json::Value::Null) => None,
        Some(value) => match valid_frontier_number(Some(value)) {
            Some(pr) => Some(pr),
            None => {
                return Err(OrchError::User(
                    "frontier.json has an invalid shape".to_owned(),
                ));
            }
        },
        None => {
            return Err(OrchError::User(
                "frontier.json has an invalid shape".to_owned(),
            ));
        }
    };
    let mut prs = Vec::new();
    for row in rows {
        let Some(pr) = frontier_pr(row) else {
            return Err(OrchError::User(
                "frontier.json has an invalid PR row".to_owned(),
            ));
        };
        prs.push(pr);
    }
    Ok(Frontier {
        generation,
        prs,
        lowest_unmerged,
    })
}

fn valid_frontier_number(value: Option<&serde_json::Value>) -> Option<i64> {
    value.and_then(serde_json::Value::as_i64)
}

fn frontier_pr_state_or_null(value: &serde_json::Value) -> Option<FrontierPrState> {
    match value.as_str() {
        Some("OPEN") => Some(FrontierPrState::Open),
        Some("MERGED") => Some(FrontierPrState::Merged),
        Some("CLOSED") => Some(FrontierPrState::Closed),
        _ => None,
    }
}

fn frontier_pr(row: &serde_json::Value) -> Option<FrontierPr> {
    let object = row.as_object()?;
    let pr = object.get("pr")?.as_i64()?;
    let branches = object.get("branches")?.as_str()?;
    let sha = object.get("sha")?.as_str()?;
    let state = frontier_pr_state_or_null(object.get("state")?)?;
    if pr < 1 || branches.is_empty() {
        return None;
    }
    Some(FrontierPr {
        pr,
        branches: branches.to_owned(),
        sha: sha.to_owned(),
        state,
    })
}

fn read_frontier(store: &Path) -> StoreResult<Frontier> {
    parse_frontier(&required_file(&store.join("frontier.json"))?)
}

/// readStanding: `N. line` lines whose numbers are 1..n in order.
fn read_standing(raw: &str) -> StoreResult<Vec<StandingLine>> {
    let raw = raw.replace('\r', "");
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for value in raw.split('\n').filter(|item| !item.is_empty()) {
        match capture_standing(value) {
            Some((number, line)) if number == result.len() as i64 + 1 => {
                result.push(StandingLine { number, line });
            }
            _ => {
                return Err(OrchError::User(
                    "preferences.md has malformed numbering".to_owned(),
                ));
            }
        }
    }
    Ok(result)
}

/// The `/^([1-9]\d*)\. (.+)$/` capture.
fn capture_standing(value: &str) -> Option<(i64, String)> {
    let (head, line) = value.split_once(". ")?;
    if head.is_empty() || !head.bytes().all(|byte| byte.is_ascii_digit()) || head.starts_with('0') {
        return None;
    }
    let number: i64 = head.parse().ok()?;
    if number.to_string() != head {
        return None;
    }
    Some((number, line.to_owned()))
}

/// countValues: aggregate, then key order by localeCompare.
fn count_values(values: &[String]) -> Counts {
    let mut counts: HashMap<String, i64> = HashMap::new();
    for value in values {
        *counts.entry(value.clone()).or_insert(0) += 1;
    }
    let mut entries: Vec<(String, i64)> = counts.into_iter().collect();
    entries.sort_by(|(left, _), (right, _)| locale_compare(left, right));
    Counts(entries)
}

/// Stand-in for localeCompare over the store's lowercase, hyphenated ASCII
/// values and names, where the locale order is the codepoint order.
fn locale_compare(left: &str, right: &str) -> std::cmp::Ordering {
    left.cmp(right)
}

fn summarize(
    unit_rows: &[Unit],
    ledger_rows: &[LedgerEntry],
    frontier: &Frontier,
    gate_rows: &[Gate],
) -> StatusSummary {
    StatusSummary {
        unit_states: count_values(
            &unit_rows
                .iter()
                .map(|unit| unit.state.clone())
                .collect::<Vec<_>>(),
        ),
        ledger_verdicts: count_values(
            &ledger_rows
                .iter()
                .map(|row| row.verdict.clone())
                .collect::<Vec<_>>(),
        ),
        frontier_generation: frontier.generation,
        open_gate_ids: {
            let mut open_gate_ids: Vec<String> = gate_rows
                .iter()
                .filter_map(|gate| match gate {
                    Gate::Open(gate) => Some(gate.id.clone()),
                    Gate::Resolved(_) => None,
                })
                .collect();
            open_gate_ids.sort();
            open_gate_ids
        },
    }
}

/// previousSummary: the `<!-- orch-summary ... -->` marker on its own line,
/// with a greedy match to the last ` -->` on that line.
fn previous_summary(raw: &str) -> Option<StatusSummary> {
    let (_, after) = raw.split_once("<!-- orch-summary ")?;
    let line = after.split('\n').next()?;
    let (middle, _) = line.rsplit_once(" -->")?;
    let value: serde_json::Value = serde_json::from_str(middle).ok()?;
    let unit_states = previous_counts(value.get("unitStates"))?;
    let ledger_verdicts = previous_counts(value.get("ledgerVerdicts"))?;
    let frontier_generation = valid_frontier_number(value.get("frontierGeneration"))
        .filter(|generation| *generation >= 0)?;
    let mut open_gate_ids = Vec::new();
    value
        .get("openGateIds")
        .and_then(serde_json::Value::as_array)?;
    for id in value
        .get("openGateIds")
        .and_then(serde_json::Value::as_array)
        .unwrap_or(&Vec::new())
    {
        open_gate_ids.push(id.as_str()?.to_owned());
    }
    Some(StatusSummary {
        unit_states,
        ledger_verdicts,
        frontier_generation,
        open_gate_ids,
    })
}

fn previous_counts(value: Option<&serde_json::Value>) -> Option<Counts> {
    let object = value?.as_object()?;
    let mut entries: Vec<(String, i64)> = object
        .iter()
        .map(|(name, count)| {
            count
                .as_i64()
                .filter(|count| *count >= 0)
                .map(|count| (name.clone(), count))
        })
        .collect::<Option<Vec<_>>>()?;
    entries.sort_by(|(left, _), (right, _)| locale_compare(left, right));
    Some(Counts(entries))
}

fn changed(before: Option<&StatusSummary>, after: &StatusSummary) -> String {
    let Some(before) = before else {
        return "first render".to_owned();
    };
    let mut result: Vec<String> = Vec::new();
    let groups: [(&str, &Counts, &Counts); 2] = [
        ("units", &before.unit_states, &after.unit_states),
        ("ledger", &before.ledger_verdicts, &after.ledger_verdicts),
    ];
    for (label, old_counts, new_counts) in groups {
        let mut names: Vec<&String> = old_counts
            .0
            .iter()
            .map(|(name, _)| name)
            .chain(new_counts.0.iter().map(|(name, _)| name))
            .collect();
        names.sort();
        names.dedup();
        for name in names {
            let old = old_counts
                .0
                .iter()
                .find(|entry| entry.0 == *name)
                .map(|entry| entry.1)
                .unwrap_or(0);
            let new = new_counts
                .0
                .iter()
                .find(|entry| entry.0 == *name)
                .map(|entry| entry.1)
                .unwrap_or(0);
            if old != new {
                result.push(format!("{label} {name} {old}->{new}"));
            }
        }
    }
    if before.frontier_generation != after.frontier_generation {
        result.push(format!(
            "frontier generation {}->{}",
            before.frontier_generation, after.frontier_generation
        ));
    }
    if before.open_gate_ids != after.open_gate_ids {
        result.push(format!(
            "open gates {}->{}",
            before.open_gate_ids.len(),
            after.open_gate_ids.len()
        ));
    }
    if result.is_empty() {
        "no derived changes".to_owned()
    } else {
        result.join("; ")
    }
}

fn markdown(value: &str) -> String {
    value.replace('\\', "\\\\").replace('|', "\\|")
}

fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    if rows.is_empty() {
        return "(none)".to_owned();
    }
    let mut lines: Vec<String> = vec![format!("| {} |", headers.join(" | "))];
    lines.push(format!(
        "| {} |",
        headers
            .iter()
            .map(|_| "---")
            .collect::<Vec<_>>()
            .join(" | ")
    ));
    for row in rows {
        lines.push(format!(
            "| {} |",
            row.iter()
                .map(|cell| markdown(cell))
                .collect::<Vec<_>>()
                .join(" | ")
        ));
    }
    lines.join("\n")
}

fn status_markdown(
    unit_rows: &[Unit],
    ledger_rows: &[LedgerEntry],
    frontier: &Frontier,
    gate_rows: &[Gate],
    summary: &StatusSummary,
) -> String {
    let generated = now_iso();
    let units_table = table(
        &["ID", "Track", "State", "Branch", "PR", "SHA", "Brief"],
        &unit_rows.iter().map(unit_cells).collect::<Vec<_>>(),
    );
    let ledger_table = table(
        &["PR", "SHA", "Verdict", "Evidence", "Verifier", "Timestamp"],
        &ledger_rows.iter().map(ledger_cells).collect::<Vec<_>>(),
    );
    let frontier_table = table(
        &["Branch", "PR", "SHA", "State"],
        &frontier
            .prs
            .iter()
            .map(|row| {
                vec![
                    row.branches.clone(),
                    row.pr.to_string(),
                    row.sha.clone(),
                    row.state.label().to_owned(),
                ]
            })
            .collect::<Vec<_>>(),
    );
    let gates_table = table(
        &["ID", "Status", "Question", "Options", "Default", "Answer"],
        &gate_rows
            .iter()
            .map(|gate| match gate {
                Gate::Open(gate) => vec![
                    gate.id.clone(),
                    "open".to_owned(),
                    gate.question.clone(),
                    gate.options.clone(),
                    gate.default_answer.clone(),
                    String::new(),
                ],
                Gate::Resolved(gate) => vec![
                    gate.id.clone(),
                    "resolved".to_owned(),
                    gate.question.clone(),
                    gate.options.clone(),
                    gate.default_answer.clone(),
                    gate.answer.clone(),
                ],
            })
            .collect::<Vec<_>>(),
    );
    let marker = Json::summary(summary).stringify();
    format!(
        "# Orchestrate status\n\nGenerated: {generated}\n\n## Units\n\nStates: {}\n\n{}\n\n## Verification ledger\n\nVerdicts: {}\n\n{}\n\n## Frontier\n\nGeneration: {}\nLowest unmerged: {}\n\n{}\n\n## Gates\n\n{}\n\n<!-- orch-summary {} -->\n",
        count_line(&summary.unit_states),
        units_table,
        count_line(&summary.ledger_verdicts),
        ledger_table,
        frontier.generation,
        frontier
            .lowest_unmerged
            .map(|pr| pr.to_string())
            .unwrap_or_else(|| "none".to_owned()),
        frontier_table,
        gates_table,
        marker
    )
}

pub fn count_line(value: &Counts) -> String {
    if value.0.is_empty() {
        return "none".to_owned();
    }
    value
        .0
        .iter()
        .map(|(name, count)| format!("{name}={count}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn now_iso() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    format_iso_millis(millis.max(0) as u64)
}

/// new Date().toISOString(): UTC civil time with millisecond precision.
fn format_iso_millis(millis: u64) -> String {
    let seconds = millis / 1_000;
    let days = (seconds / 86_400) as i64;
    let seconds_of_day = (seconds % 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 {
        z / 146_097
    } else {
        z.div_euclid(146_097)
    };
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += if month <= 2 { 1 } else { 0 };
    let hour = seconds_of_day / 3_600;
    let minute = seconds_of_day % 3_600 / 60;
    let second = seconds_of_day % 60;
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{:03}Z",
        millis % 1_000
    )
}

/// The pull-request chain walk against `gh` or `origin`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Forge {
    Gh,
    Origin,
}

impl Forge {
    fn command(self) -> &'static str {
        match self {
            Forge::Gh => "gh",
            Forge::Origin => "origin",
        }
    }
    /// (stateField, headField, baseField) and the `--json` field list.
    fn query(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Forge::Gh => ("state", "headRefName", "baseRefName"),
            Forge::Origin => ("status", "headRef", "baseRef"),
        }
    }
    fn state(self, raw: &str) -> Option<FrontierPrState> {
        match (self, raw) {
            (Forge::Gh, "OPEN") => Some(FrontierPrState::Open),
            (Forge::Gh, "MERGED") => Some(FrontierPrState::Merged),
            (Forge::Gh, "CLOSED") => Some(FrontierPrState::Closed),
            (Forge::Origin, "open") => Some(FrontierPrState::Open),
            (Forge::Origin, "draft") => Some(FrontierPrState::Open),
            (Forge::Origin, "merged") => Some(FrontierPrState::Merged),
            (Forge::Origin, "closed") => Some(FrontierPrState::Closed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct ForgePullRequest {
    pr: i64,
    state: FrontierPrState,
    branch: String,
    base: String,
}

fn run_tool(command: &str, args: &[&str], repo: &Path) -> StoreResult<String> {
    let output = Command::new(command)
        .args(args)
        .current_dir(repo)
        .output()
        .map_err(|error| {
            OrchError::User(format!("{command} {} failed: {error}", args.join(" ")))
        })?;
    if !output.status.success() {
        return Err(OrchError::User(format!(
            "{command} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn list_pull_requests(
    filter: &str,
    branch: &str,
    forge: Forge,
    repo: &Path,
) -> StoreResult<Vec<ForgePullRequest>> {
    let command = forge.command();
    let (state_field, head_field, base_field) = forge.query();
    let command_line = format!("{command} pr list {filter} {branch}");
    let raw = run_tool(
        command,
        &[
            "pr",
            "list",
            filter,
            branch,
            "--state",
            "all",
            "--json",
            &["number", state_field, head_field, base_field].join(","),
        ],
        repo,
    )?;
    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(_) => {
            return Err(OrchError::User(format!(
                "{command_line} output is not valid JSON"
            )));
        }
    };
    let Some(rows) = value.as_array() else {
        return Err(OrchError::User(format!(
            "{command_line} output is not a JSON array"
        )));
    };
    rows.iter()
        .map(|row| {
            let state = row
                .get(state_field)
                .and_then(serde_json::Value::as_str)
                .and_then(|value| forge.state(value));
            let head = row
                .get(head_field)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let base = row
                .get(base_field)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let number = row.get("number").and_then(serde_json::Value::as_i64);
            match (number, state, head, base) {
                (Some(pr), Some(state), Some(branch), Some(base))
                    if pr >= 1 && !branch.is_empty() && !base.is_empty() =>
                {
                    Ok(ForgePullRequest {
                        pr,
                        state,
                        branch,
                        base,
                    })
                }
                _ => Err(OrchError::User(format!(
                    "{command_line} output has an invalid PR row"
                ))),
            }
        })
        .collect()
}

fn branch_pull_request(branch: &str, forge: Forge, repo: &Path) -> StoreResult<ForgePullRequest> {
    let rows = list_pull_requests("--head", branch, forge, repo)?;
    if rows.is_empty() {
        return Err(OrchError::User(format!(
            "branch {branch} has no pull request; open one with {} pr create, or resolve the frontier from a branch whose chain is fully submitted",
            forge.command()
        )));
    }
    if rows.len() > 1 {
        let listed = rows
            .iter()
            .map(|row| format!("#{}", row.pr))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(OrchError::User(format!(
            "branch {branch} has multiple pull requests ({listed}); close the stale ones first"
        )));
    }
    Ok(rows.into_iter().next().unwrap())
}

fn open_children(branch: &str, forge: Forge, repo: &Path) -> StoreResult<Vec<ForgePullRequest>> {
    Ok(list_pull_requests("--base", branch, forge, repo)?
        .into_iter()
        .filter(|row| row.state == FrontierPrState::Open)
        .collect())
}

fn branch_sha(branch: &str, repo: &Path) -> StoreResult<String> {
    let sha = run_tool("git", &["rev-parse", branch], repo)?
        .trim()
        .to_owned();
    if sha.len() < 40
        || sha.len() > 64
        || !sha.chars().all(|character| character.is_ascii_hexdigit())
    {
        return Err(OrchError::User(format!(
            "git rev-parse {branch} returned an invalid SHA"
        )));
    }
    Ok(sha)
}

fn current_branch(repo: &Path) -> StoreResult<String> {
    run_tool("git", &["symbolic-ref", "--short", "HEAD"], repo).map(|out| out.trim().to_owned())
}

/// trunkBranch: origin/HEAD minus the "origin/" prefix; fixtures without it
/// fall back to "main".
fn trunk_branch(repo: &Path) -> String {
    match run_tool(
        "git",
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        repo,
    ) {
        Ok(head) => head
            .trim()
            .strip_prefix("origin/")
            .unwrap_or(head.trim())
            .to_owned(),
        Err(_) => "main".to_owned(),
    }
}

/// path.resolve(directory): absolute, dot-segment normalized, no symlinks.
pub(crate) fn join_resolve(directory: &str) -> PathBuf {
    let path = Path::new(directory);
    let mut joined = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_default()
    };
    if joined.as_os_str().is_empty() {
        joined.push("/");
    }
    for component in path.components() {
        match component {
            Component::RootDir => {
                joined = PathBuf::from("/");
            }
            Component::CurDir => {}
            Component::ParentDir => {
                joined.pop();
            }
            Component::Normal(name) => {
                joined.push(name);
            }
            Component::Prefix(prefix) => joined.push(prefix.as_os_str()),
        }
    }
    joined
}

fn resolve_frontier(repo: &Path, forge: Forge) -> StoreResult<Vec<FrontierPr>> {
    let trunk = trunk_branch(repo);
    let current = current_branch(repo)?;
    if current == trunk {
        return Ok(Vec::new());
    }
    let mut seen: Vec<String> = vec![current.clone()];
    let mut bottom = branch_pull_request(&current, forge, repo)?;
    let mut chain: Vec<ForgePullRequest> = vec![bottom.clone()];
    while bottom.base != trunk {
        if seen.contains(&bottom.base) {
            return Err(OrchError::User(format!(
                "pull request base chain loops at branch {}",
                bottom.base
            )));
        }
        seen.push(bottom.base.clone());
        bottom = branch_pull_request(&bottom.base, forge, repo)?;
        chain.insert(0, bottom.clone());
    }
    let mut tip = current;
    loop {
        let children = open_children(&tip, forge, repo)?;
        if children.is_empty() {
            break;
        }
        if children.len() > 1 {
            let branches = children
                .iter()
                .map(|row| row.branch.clone())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(OrchError::User(format!(
                "stack is not linear: branches {branches} all target {tip}"
            )));
        }
        if seen.contains(&children[0].branch) {
            return Err(OrchError::User(format!(
                "pull request base chain loops at branch {}",
                children[0].branch
            )));
        }
        seen.push(children[0].branch.clone());
        chain.push(children.into_iter().next().unwrap());
        tip = chain.last().unwrap().branch.clone();
    }
    let mut numbers: Vec<i64> = chain.iter().map(|row| row.pr).collect();
    numbers.sort();
    numbers.dedup();
    if numbers.len() != chain.len() {
        return Err(OrchError::User(
            "pull request base chain contains duplicate pull requests".to_owned(),
        ));
    }
    chain
        .iter()
        .map(|row| {
            Ok(FrontierPr {
                pr: row.pr,
                branches: row.branch.clone(),
                sha: branch_sha(&row.branch, repo)?,
                state: row.state,
            })
        })
        .collect()
}

fn validate_frontier_pin(actual: &[i64], expected: &[i64]) -> StoreResult<()> {
    if actual.len() == expected.len()
        && actual
            .iter()
            .zip(expected.iter())
            .all(|(left, right)| left == right)
    {
        return Ok(());
    }
    let actual_set: HashSet<i64> = actual.iter().copied().collect();
    let expected_set: HashSet<i64> = expected.iter().copied().collect();
    let missing: Vec<String> = expected
        .iter()
        .filter(|pr| !actual_set.contains(pr))
        .map(|pr| pr.to_string())
        .collect();
    let extra: Vec<String> = actual
        .iter()
        .filter(|pr| !expected_set.contains(pr))
        .map(|pr| pr.to_string())
        .collect();
    let mut drift: Vec<String> = Vec::new();
    if !missing.is_empty() {
        drift.push(format!(
            "missing from resolved chain: {}",
            missing.join(",")
        ));
    }
    if !extra.is_empty() {
        drift.push(format!("extra in resolved chain: {}", extra.join(",")));
    }
    if missing.is_empty() && extra.is_empty() {
        drift.push(format!(
            "order differs: expected {}; resolved {}",
            expected
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(","),
            actual
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
    Err(OrchError::User(format!(
        "frontier pin mismatch: {}",
        drift.join("; ")
    )))
}

/// The store surface, one method per store.ts verb.
pub struct Store {
    root: PathBuf,
    lock: Option<LockState>,
    closed: bool,
    force: bool,
    warnings: Vec<String>,
}

impl Store {
    pub fn open(directory: &str, force: bool) -> StoreResult<Store> {
        Ok(Store {
            root: join_resolve(directory),
            lock: None,
            closed: false,
            force,
            warnings: Vec::new(),
        })
    }

    /// The acquireLock diagnostics gather before the operation runs.
    pub fn drain_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    fn ensure_lock(&mut self) -> StoreResult<()> {
        if self.lock.is_none() {
            let mut warnings = std::mem::take(&mut self.warnings);
            let lock = acquire_lock(&self.root, self.force, &mut |line| warnings.push(line))?;
            self.warnings = warnings;
            self.lock = Some(lock);
        }
        Ok(())
    }

    /// beginWrite: every write ensures the store exists, then the lock.
    pub(crate) fn begin_write(&mut self) -> StoreResult<()> {
        if self.closed {
            return Err(OrchError::User("store is closed".to_owned()));
        }
        if !self.root.exists() {
            return Err(OrchError::User(format!(
                "store is not initialized at {}; run orch init",
                self.root.to_string_lossy()
            )));
        }
        self.ensure_lock()
    }

    /// ensureOpen for the read paths.
    fn ensure_open(&self) -> StoreResult<()> {
        if self.closed {
            return Err(OrchError::User("store is closed".to_owned()));
        }
        Ok(())
    }

    pub fn close(&mut self) {
        self.closed = true;
        self.lock = None;
    }

    fn read_gates_here(&self) -> StoreResult<Vec<Gate>> {
        read_gates(&required_file(&self.root.join("gates.md")).map(|raw| raw.replace('\r', ""))?)
    }

    fn read_standing_here(&self) -> StoreResult<Vec<StandingLine>> {
        read_standing(&required_file(&self.root.join("preferences.md"))?)
    }

    pub fn unit_add(&mut self, id: &str, track: &str, brief: Option<&str>) -> StoreResult<Unit> {
        self.begin_write()?;
        let row = Unit {
            id: required_cell(id, "unit id")?,
            track: required_cell(track, "track")?,
            state: "pending".to_owned(),
            branch: String::new(),
            pr: String::new(),
            sha: String::new(),
            brief: match brief {
                Some(value) => required_cell(value, "brief")?,
                None => String::new(),
            },
            note: String::new(),
        };
        if !row.brief.is_empty() {
            let resolved = resolve_brief(&self.root, &row.brief);
            if !resolved.is_file() {
                return Err(OrchError::User(format!(
                    "unit {} refused: no brief file at {}",
                    row.id,
                    resolved.display()
                )));
            }
        }
        let mut rows = read_units(&self.root)?;
        if rows.iter().any(|unit| unit.id == row.id) {
            return Err(OrchError::User(format!("unit {} already exists", row.id)));
        }
        rows.push(row.clone());
        save_units(&self.root, &rows)?;
        append_unit_audit(
            &self.root,
            &[UnitChange {
                id: &row.id,
                from: "",
                to: &row.state,
            }],
        );
        Ok(row)
    }

    pub fn unit_set(
        &mut self,
        id: &str,
        state: &str,
        branch: Option<&str>,
        pr: Option<i64>,
        sha: Option<&str>,
        force: bool,
    ) -> StoreResult<Unit> {
        self.begin_write()?;
        let id = required_cell(id, "unit id")?;
        let state = required_cell(state, "state")?;
        let mut rows = read_units(&self.root)?;
        let index = rows
            .iter()
            .position(|unit| unit.id == id)
            .ok_or_else(|| OrchError::NotFound(format!("unit {id} not found"), None))?;
        let old = rows.get(index).cloned().unwrap();
        if state != old.state
            && !force
            && let Some(owner) = live_unit_owner(&self.root, &old.id)?
        {
            return Err(OrchError::User(format!(
                "unit {} is owned by lane {} (daemon pid {}); a state change from the CLI is refused while the lane runs. --force overrides.",
                old.id, owner.lane, owner.pid
            )));
        }
        let from = old.state.clone();
        let branch = match branch {
            Some(value) => required_cell(value, "branch")?,
            None => old.branch.clone(),
        };
        let pr = match pr {
            Some(value) => positive_integer(value, "PR")?.to_string(),
            None => old.pr.clone(),
        };
        let sha = match sha {
            Some(value) => required_cell(value, "SHA")?,
            None => old.sha.clone(),
        };
        let row = Unit {
            state,
            branch,
            pr,
            sha,
            id: old.id,
            track: old.track,
            brief: old.brief,
            note: old.note,
        };
        if from != row.state && INBOX_STATES.contains(&row.state.as_str()) {
            // Before the save: a failed pointer write leaves the row as it was, so a retry still makes the transition.
            self.write_inbox_pointer("root", &row.id, &row.state, None)?;
        }
        rows[index] = row.clone();
        save_units(&self.root, &rows)?;
        if from != row.state {
            append_unit_audit(
                &self.root,
                &[UnitChange {
                    id: &row.id,
                    from: &from,
                    to: &row.state,
                }],
            );
        }
        Ok(row)
    }

    /// Move a unit from `from` to `to` only while it still holds `from`, under the store lock.
    /// `sha` `Some` sets the sha; the note is always set (empty clears it). The row comes back
    /// when the flip happened; `None` when another writer moved first. Rust-only: CLI stays `unit_set`.
    pub(crate) fn unit_set_state_if(
        &mut self,
        id: &str,
        from: &str,
        to: &str,
        sha: Option<&str>,
        note: &str,
    ) -> StoreResult<Option<Unit>> {
        self.begin_write()?;
        let id = required_cell(id, "unit id")?;
        let from = required_cell(from, "state")?;
        let to = required_cell(to, "state")?;
        let sha = match sha {
            Some(value) => Some(required_cell(value, "SHA")?),
            None => None,
        };
        let mut rows = read_units(&self.root)?;
        let index = rows
            .iter()
            .position(|unit| unit.id == id)
            .ok_or_else(|| OrchError::NotFound(format!("unit {id} not found"), None))?;
        if rows[index].state != from {
            return Ok(None);
        }
        rows[index].state = to.to_owned();
        if let Some(sha) = sha {
            rows[index].sha = sha;
        }
        rows[index].note = note.to_owned();
        let row = rows[index].clone();
        save_units(&self.root, &rows)?;
        append_unit_audit(
            &self.root,
            &[UnitChange {
                id: &row.id,
                from: from.as_str(),
                to: to.as_str(),
            }],
        );
        Ok(Some(row))
    }

    /// Record `lane` and the daemon `pid` that launched it as the owner of the running unit `id`,
    /// replacing any earlier row for it.
    pub(crate) fn unit_owner_set(&mut self, id: &str, lane: &str, pid: u32) -> StoreResult<()> {
        self.begin_write()?;
        let id = required_cell(id, "unit id")?;
        let lane = required_cell(lane, "lane")?;
        if read_units(&self.root)?.iter().all(|unit| unit.id != id) {
            return Err(OrchError::NotFound(format!("unit {id} not found"), None));
        }
        let mut owners = read_unit_owners(&self.root)?;
        owners.retain(|(unit, _)| unit != &id);
        owners.push((id, UnitOwner { lane, pid }));
        save_unit_owners(&self.root, &owners)
    }

    /// The live foreign owner of `id`, read under this session's lock for the same-session transition.
    pub(crate) fn live_foreign_owner(&mut self, id: &str, lane: &str) -> StoreResult<Option<UnitOwner>> {
        self.begin_write()?;
        Ok(live_unit_owner(&self.root, id)?.filter(|owner| !owner.lane.is_empty() && owner.lane != lane))
    }

    /// Rewrite the owner rows to the live lanes: one row per live lane whose label is in `unit_ids`,
    /// held by `pid`. A resumed lane gets its row here, since it never passes launch.
    pub(crate) fn unit_owners_sync(
        &mut self,
        unit_ids: &[&str],
        live: &[(String, String)],
        pid: u32,
    ) -> StoreResult<()> {
        if self.closed {
            return Err(OrchError::User("store is closed".to_owned()));
        }
        if !self.root.exists() {
            return Err(OrchError::User(format!(
                "store is not initialized at {}; run orch init",
                self.root.to_string_lossy()
            )));
        }
        let mut owners: Vec<(String, UnitOwner)> = Vec::new();
        for (lane, unit) in live {
            if unit_ids.contains(&unit.as_str()) {
                owners.retain(|(id, _)| id != unit);
                owners.push((
                    unit.clone(),
                    UnitOwner {
                        lane: lane.clone(),
                        pid,
                    },
                ));
            }
        }
        let text = unit_owners_text(&owners);
        if read_unit_owners_text(&self.root)? == text {
            return Ok(());
        }
        self.begin_write()?;
        if read_unit_owners_text(&self.root)? == text {
            return Ok(());
        }
        save_unit_owners(&self.root, &owners)
    }

    /// Replace the sidecar `file` with `to` only when its text is `from` (an absent file reads as
    /// empty). A compare-and-set under the store lock, like `unit_set_state_if`, so two daemons
    /// racing for an unowned pool cannot both win it. `Ok(false)` when the text is not `from`.
    pub(crate) fn sidecar_set_if(&mut self, file: &str, from: &str, to: &str) -> StoreResult<bool> {
        self.begin_write()?;
        let path = self.root.join(file);
        let current = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(OrchError::User(format!("reading {file}: {error}"))),
        };
        if current != from {
            return Ok(false);
        }
        frank_fs::durable_write::durable_write(&path, to.as_bytes())
            .map_err(|error| OrchError::User(format!("writing {file}: {error:#}")))?;
        Ok(true)
    }

    pub fn unit_get(&self, id: &str) -> StoreResult<Unit> {
        self.ensure_open()?;
        let clean_id = required_cell(id, "unit id")?;
        read_units(&self.root)?
            .into_iter()
            .find(|unit| unit.id == clean_id)
            .ok_or_else(|| OrchError::NotFound(format!("unit {clean_id} not found"), None))
    }

    pub fn unit_list(&self, state: Option<&str>, track: Option<&str>) -> StoreResult<Vec<Unit>> {
        self.ensure_open()?;
        let state = match state {
            Some(value) => Some(required_cell(value, "state")?),
            None => None,
        };
        let track = match track {
            Some(value) => Some(required_cell(value, "track")?),
            None => None,
        };
        Ok(read_units(&self.root)?
            .into_iter()
            .filter(|unit| state.as_ref().is_none_or(|value| unit.state == *value))
            .filter(|unit| track.as_ref().is_none_or(|value| unit.track == *value))
            .collect())
    }

    pub fn unit_counts(&self) -> StoreResult<Counts> {
        self.ensure_open()?;
        Ok(count_values(
            &read_units(&self.root)?
                .iter()
                .map(|unit| unit.state.clone())
                .collect::<Vec<_>>(),
        ))
    }

    pub fn ledger_record(
        &mut self,
        pr: Option<i64>,
        sha: &str,
        verdict: &str,
        evidence: &str,
        verifier: Option<&str>,
    ) -> StoreResult<LedgerEntry> {
        self.begin_write()?;
        let verdict = parse_verdict(verdict)?;
        let row = LedgerEntry {
            pr: ledger_pr_cell(pr)?,
            sha: required_cell(sha, "SHA")?,
            verdict,
            evidence: required_cell(evidence, "evidence")?,
            verifier: match verifier {
                Some(value) => required_cell(value, "verifier")?,
                None => String::new(),
            },
            ts: now_iso(),
        };
        let mut rows = read_ledger(&self.root)?;
        match rows
            .iter()
            .position(|old| old.pr == row.pr && old.sha == row.sha)
        {
            Some(index) => rows[index] = row.clone(),
            None => rows.push(row.clone()),
        }
        save_ledger(&self.root, &rows)?;
        Ok(row)
    }

    pub fn ledger_check(&self, pr: Option<i64>, sha: &str) -> StoreResult<LedgerEntry> {
        self.ensure_open()?;
        let pr = ledger_pr_cell(pr)?;
        let sha = required_cell(sha, "SHA")?;
        read_ledger(&self.root)?
            .into_iter()
            .find(|entry| entry.pr == pr && entry.sha == sha)
            .ok_or_else(|| {
                OrchError::NotFound(
                    "NOT-VERIFIED".to_owned(),
                    Some(Json::Obj(vec![
                        ("pr".into(), Json::Str(pr.clone())),
                        ("sha".into(), Json::Str(sha.clone())),
                        ("verdict".into(), Json::Str("NOT-VERIFIED".into())),
                    ])),
                )
            })
    }

    pub fn ledger_summary(&self) -> StoreResult<Counts> {
        self.ensure_open()?;
        Ok(count_values(
            &read_ledger(&self.root)?
                .iter()
                .map(|row| row.verdict.clone())
                .collect::<Vec<_>>(),
        ))
    }

    pub fn inbox_push(
        &mut self,
        agent: &str,
        unit: &str,
        status: &str,
        report: Option<&str>,
    ) -> StoreResult<InboxPushResult> {
        self.begin_write()?;
        self.write_inbox_pointer(agent, unit, status, report)
    }

    /// Write one pointer file for a unit; the caller holds the store lock.
    fn write_inbox_pointer(
        &self,
        agent: &str,
        unit: &str,
        status: &str,
        report: Option<&str>,
    ) -> StoreResult<InboxPushResult> {
        let pointer = InboxPointer {
            ts: now_iso(),
            agent: required_cell(agent, "agent")?,
            unit: required_cell(unit, "unit")?,
            status: required_cell(status, "status")?,
            report: match report {
                Some(value) => required_cell(value, "report")?,
                None => String::new(),
            },
        };
        let inbox = inbox_dir(&self.root)?;
        let timestamp: String = pointer.ts.replace([':', '.'], "-");
        let filename = format!("{}-{}-{}.tsv", timestamp, pid_next(), uuid_next());
        let contents = format!(
            "{}\n",
            [
                &pointer.ts,
                &pointer.agent,
                &pointer.unit,
                &pointer.status,
                &pointer.report
            ]
            .iter()
            .map(|cell| clean_cell(cell))
            .collect::<Vec<_>>()
            .join("\t"),
        );
        write_durable(&inbox.join(&filename), &contents)?;
        Ok(InboxPushResult { pointer, filename })
    }

    /// Close unit `id` from `running` to `to` and write its completion pointer for `agent` under the lock.
    /// `Ok(None)` when not running, so a racing writer leaves no pointer behind.
    pub fn unit_finish_pointed(
        &mut self,
        id: &str,
        to: &str,
        sha: Option<&str>,
        note: &str,
        agent: &str,
        report: Option<&str>,
    ) -> StoreResult<Option<Unit>> {
        self.begin_write()?;
        if self.unit_get(id)?.state != crate::pool::RUNNING {
            return Ok(None);
        }
        self.write_inbox_pointer(agent, id, to, report)?;
        self.unit_set_state_if(id, crate::pool::RUNNING, to, sha, note)
    }

    pub fn inbox_drain(&mut self) -> StoreResult<Vec<InboxPointer>> {
        self.begin_write()?;
        let inbox = inbox_dir(&self.root)?;
        let rows = read_pointers(&inbox)?;
        let drained = self
            .root
            .join(format!(".inbox-drain-{}-{}", pid_next(), uuid_next()));
        fs::rename(&inbox, &drained).map_err(|error| OrchError::User(error.to_string()))?;
        fs::create_dir(&inbox)
            .map_err(|error| {
                let _ = fs::rename(&drained, &inbox);
                OrchError::User(error.to_string())
            })
            .map(|()| {
                let _ = fs::remove_dir_all(&drained);
                rows
            })
    }

    pub fn inbox_peek(&self) -> StoreResult<Vec<InboxPointer>> {
        self.ensure_open()?;
        read_pointers(&inbox_read_dir(&self.root)?)
    }

    pub fn inbox_count(&self) -> StoreResult<i64> {
        self.ensure_open()?;
        Ok(read_pointers(&inbox_read_dir(&self.root)?)?.len() as i64)
    }

    pub fn gate_park(
        &mut self,
        id: &str,
        question: &str,
        options: &str,
        default_answer: &str,
    ) -> StoreResult<OpenGate> {
        self.begin_write()?;
        let gate = OpenGate {
            id: required_line(id, "gate id")?,
            question: required_line(question, "question")?,
            options: required_line(options, "options")?,
            default_answer: required_line(default_answer, "default")?,
        };
        let mut rows = self.read_gates_here()?;
        match rows.iter().position(|old| old.id() == gate.id) {
            Some(index) => rows[index] = Gate::Open(gate.clone()),
            None => rows.push(Gate::Open(gate.clone())),
        }
        write_durable(&self.root.join("gates.md"), &render_gates(&rows))?;
        Ok(gate)
    }

    pub fn gate_list(&self) -> StoreResult<Vec<OpenGate>> {
        self.ensure_open()?;
        Ok(self
            .read_gates_here()?
            .into_iter()
            .filter_map(|gate| match gate {
                Gate::Open(gate) => Some(gate),
                Gate::Resolved(_) => None,
            })
            .collect())
    }

    pub fn gate_resolve(&mut self, id: &str, answer: &str) -> StoreResult<ResolvedGate> {
        self.begin_write()?;
        let id = required_line(id, "gate id")?;
        let mut rows = self.read_gates_here()?;
        let index = rows
            .iter()
            .position(|gate| gate.id() == id)
            .ok_or_else(|| OrchError::NotFound(format!("gate {id} not found"), None))?;
        let old = rows.get(index).cloned().unwrap();
        let (question, options, default_answer) = match old {
            Gate::Open(gate) => (gate.question, gate.options, gate.default_answer),
            Gate::Resolved(gate) => (gate.question, gate.options, gate.default_answer),
        };
        let gate = ResolvedGate {
            id: id.clone(),
            question,
            options,
            default_answer,
            answer: required_line(answer, "answer")?,
        };
        rows[index] = Gate::Resolved(gate.clone());
        write_durable(&self.root.join("gates.md"), &render_gates(&rows))?;
        Ok(gate)
    }

    pub fn frontier_set(
        &mut self,
        repo: &str,
        forge: Option<&str>,
        prs: Option<Vec<i64>>,
    ) -> StoreResult<Frontier> {
        self.begin_write()?;
        let repo = join_resolve(&required_line(repo, "repo directory")?);
        let parsed_forge = match forge {
            Some(value) => parse_forge_entry(value)?,
            None => Forge::Gh,
        };
        if let Some(prs) = &prs {
            let mut seen = HashSet::new();
            for pr in prs {
                if !seen.insert(*pr) {
                    return Err(OrchError::User(
                        "--prs must not contain duplicates".to_owned(),
                    ));
                }
            }
        }
        let old = read_frontier(&self.root)?;
        // The walk runs gh and git with no timeout, so the store lock is released for it.
        self.lock = None;
        let resolved = resolve_frontier(&repo, parsed_forge)?;
        self.begin_write()?;
        if read_frontier(&self.root)?.generation != old.generation {
            return Err(OrchError::User(
                "frontier changed while it was resolved; run frontier set again".to_owned(),
            ));
        }
        if let Some(pin) = &prs {
            validate_frontier_pin(&resolved.iter().map(|row| row.pr).collect::<Vec<_>>(), pin)?;
        }
        let value = Frontier {
            generation: old.generation + 1,
            lowest_unmerged: resolved
                .iter()
                .find(|row| row.state == FrontierPrState::Open)
                .map(|row| row.pr),
            prs: resolved,
        };
        write_durable(
            &self.root.join("frontier.json"),
            &format!("{}\n", Json::frontier(&value).stringify_indented()),
        )?;
        Ok(value)
    }

    pub fn frontier_show(&self) -> StoreResult<Frontier> {
        self.ensure_open()?;
        read_frontier(&self.root)
    }

    pub fn standing_show(&self) -> StoreResult<Vec<StandingLine>> {
        self.ensure_open()?;
        self.read_standing_here()
    }

    pub fn standing_add(&mut self, line: &str) -> StoreResult<StandingLine> {
        self.begin_write()?;
        let mut rows = self.read_standing_here()?;
        let item = StandingLine {
            number: rows.len() as i64 + 1,
            line: required_line(line, "standing order")?,
        };
        rows.push(item.clone());
        let contents = format!(
            "{}\n",
            rows.iter()
                .map(|row| format!("{}. {}", row.number, row.line))
                .collect::<Vec<_>>()
                .join("\n")
        );
        write_durable(&self.root.join("preferences.md"), &contents)?;
        Ok(item)
    }

    pub fn status_render(&mut self) -> StoreResult<StatusReport> {
        self.begin_write()?;
        let unit_rows = read_units(&self.root)?;
        let ledger_rows = read_ledger(&self.root)?;
        let current_frontier = read_frontier(&self.root)?;
        let gate_rows = self.read_gates_here()?;
        let current_summary = summarize(&unit_rows, &ledger_rows, &current_frontier, &gate_rows);
        let path = self.root.join("status.md");
        let before = if path.exists() {
            previous_summary(
                &fs::read_to_string(&path).map_err(|error| OrchError::User(error.to_string()))?,
            )
        } else {
            None
        };
        let change = changed(before.as_ref(), &current_summary);
        write_durable(
            &path.clone(),
            &status_markdown(
                &unit_rows,
                &ledger_rows,
                &current_frontier,
                &gate_rows,
                &current_summary,
            ),
        )?;
        Ok(StatusReport {
            units: unit_rows,
            ledger: ledger_rows,
            frontier: current_frontier,
            gates: gate_rows,
            summary: current_summary,
            changed: change,
        })
    }

    pub fn init(&mut self) -> StoreResult<PathBuf> {
        self.ensure_open()?;
        fs::create_dir_all(&self.root).map_err(|error| OrchError::User(error.to_string()))?;
        self.ensure_lock()?;

        write_if_missing(&self.root.join("units.tsv"), &format!("{UNIT_HEADER}\n"))?;
        write_if_missing(&self.root.join("ledger.tsv"), &format!("{LEDGER_HEADER}\n"))?;
        // A drain that died mid-rename left its pointers in an orphan; the next write restores
        // `inbox/` from it, so init must not create an empty one beside it.
        if inbox_orphan(&self.root)?.is_none() {
            fs::create_dir_all(self.root.join("inbox"))
                .map_err(|error| OrchError::User(error.to_string()))?;
        }
        write_if_missing(&self.root.join("gates.md"), "")?;
        write_if_missing(&self.root.join("preferences.md"), "")?;
        write_if_missing(&self.root.join("frontier.json"), "{}\n")?;
        Ok(self.root.clone())
    }
}

fn parse_forge_entry(value: &str) -> StoreResult<Forge> {
    match value {
        "gh" => Ok(Forge::Gh),
        "origin" => Ok(Forge::Origin),
        _ => Err(OrchError::User("forge must be gh or origin".to_owned())),
    }
}

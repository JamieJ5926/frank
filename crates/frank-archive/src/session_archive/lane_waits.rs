use super::lane_run::parsed_ms;
use super::tool_rows::calls_by_id;
use super::*;
use frank_tool_api::names::{BASH, JOBS, TASK};
use frank_types::JsonObject;
use regex::Regex;
use std::borrow::Cow;
use std::fs::File;
use std::io::{Read, Seek};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

/// The six wait columns of a lane row, integer seconds. `None` is unknown and is written as NULL.
#[derive(Default)]
pub(super) struct LaneWaits {
    pub(super) child_wait_s: Option<i64>,
    pub(super) slot_wait_s: Option<i64>,
    pub(super) load_wait_s: Option<i64>,
    pub(super) gate_s: Option<i64>,
    pub(super) idle_s: Option<i64>,
    pub(super) job_wait_s: Option<i64>,
}

/// A bash call's span, the build-slot holders its command names, and whether it runs the land gate.
struct BashCall {
    start: f64,
    end: f64,
    gate: bool,
    holders: Vec<String>,
}

/// One timeline span: what it is, and when, in Unix seconds.
struct Span {
    kind: SpanKind,
    start: f64,
    end: f64,
}

/// The kinds of span a lane's wall clock holds. `Bash` and `Tool` are the other tool calls. A `SlotWait` or
/// `LoadWait` is the foreground part of a wait its bash call ended in; the `Background` kinds are a wait no call did.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SpanKind {
    ChildWait,
    JobWait,
    Gate,
    Bash,
    Tool,
    Model,
    SlotWait,
    SlotWaitBackground,
    LoadWait,
    LoadWaitBackground,
}

impl SpanKind {
    /// Lower ranks first in an elementary interval. A job wait ranks with a child wait.
    fn rank(self) -> u8 {
        match self {
            Self::ChildWait | Self::JobWait => 0,
            Self::LoadWait => 1,
            Self::SlotWait => 2,
            Self::Gate => 3,
            Self::Bash | Self::Tool => 4,
            Self::Model => 5,
            Self::LoadWaitBackground => 6,
            Self::SlotWaitBackground => 7,
        }
    }
}

/// One wait.log interval: the holder that waited, and when, in Unix seconds.
#[derive(Clone)]
struct Interval {
    holder: String,
    start: f64,
    end: f64,
}

/// The wait.log intervals the attribution reads: build-slot waits and load waits, and the earliest time a row was
/// accepted at, in Unix seconds.
#[derive(Clone, Default)]
struct WaitLog {
    slots: Vec<Interval>,
    loads: Vec<Interval>,
    first_row: Option<f64>,
}

impl WaitLog {
    /// Records a row the parser accepted at `at`, keeping the earliest.
    fn note_row(&mut self, at: f64) {
        self.first_row = Some(self.first_row.map_or(at, |first| first.min(at)));
    }

    /// Whether the log can describe a lane whose wall window ends at `wall_end`. A log with no accepted row cannot
    /// rule a lane out, so it covers it; a log whose first row comes after the window ends cannot.
    fn covers(&self, wall_end: f64) -> bool {
        self.first_row.is_none_or(|first| wall_end >= first)
    }
}

/// The wait.log row shapes, the bash-call shapes, and the row-key filter that `lane_waits` reads. Each is the
/// lane-retro.py pattern of the same name, except that no matcher here names the `handoff` routing token:
/// `drop_unknown_keys` removes it, so a claim row that carried it has no key between its holder and its wait.
static WAIT_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d) holder=(\S+) (?:priority=\S+ )?wait=(\d+)s")
        .expect("static pattern is valid")
});
static LOAD_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d) holder=(\S+) load=(\S+) max=(\S+)(?: cmd=\S+)?$")
        .expect("static pattern is valid")
});
static GIVE_UP_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d) holder=(\S+) load=\S+ max=\S+ waited=(\d+)s proceeding anyway(?: cmd=\S+)?$",
    )
    .expect("static pattern is valid")
});
static MEMORY_WAIT_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d) holder=(\S+) (?:memory|queue)-wait=(\d+)s(?: machine=\S+)?(?: behind=\S+)?(?: cmd=\S+)?$",
    )
    .expect("static pattern is valid")
});
static FALLBACK_WAIT_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d) holder=(\S+) fallback=wait why=\S+ remote=\S+(?: wait=\d+s)? waited=(\d+)s cmd=.+$",
    )
    .expect("static pattern is valid")
});
static UNKNOWN_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#" ([\w-]+)=("[^"]*"|\S*)"#).expect("static pattern is valid"));
static SLOT_CALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"build-slot\.sh\s+([A-Za-z0-9][\w.-]*)").expect("static pattern is valid")
});
static GATE_CALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[;&|(\n])\s*(?:env\s+(?:-u\s+\S+\s+)*)?(?:\S*/)?land-branch\.sh\s[^;&|()\n]*--gate\b",
    )
    .expect("static pattern is valid")
});

/// Every key a wait.log matcher names, space-separated. A ` key=value` token outside this set is dropped before matching.
const ROW_KEYS: &str = "holder priority wait load max waited fallback why class remote cmd remote-check prune_s remote-prune host freed free floor cores budget copyback bytes secs copyback-queue prio machine placed from to memory-wait queue-wait behind detail skipped after remote-needs-balance metadata pool reason";

/// A wait.log claim or load wait ends within this many seconds of a bash call's end and still counts as that call's.
const SLOT_TOLERANCE: f64 = 5.0;

/// The row with every ` key=value` token whose key no matcher names removed. A quoted value is kept whole.
fn drop_unknown_keys(line: &str) -> Cow<'_, str> {
    UNKNOWN_TOKEN.replace_all(line, |token: &regex::Captures| {
        if ROW_KEYS.split_whitespace().any(|key| key == &token[1]) {
            token[0].to_owned()
        } else {
            String::new()
        }
    })
}

/// A wait.log timestamp read as naive local time, as Unix seconds. `None` when it is not a real local time.
fn local_secs(text: &str) -> Option<f64> {
    let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").ok()?;
    let local = naive.and_local_timezone(chrono::Local).earliest()?;
    Some(local.timestamp() as f64)
}

/// Closes the holder's pending load wait when it opened inside `[lo, end)`. An older start is one a killed waiter
/// left, so it is dropped.
fn end_load_wait(
    pending: &mut HashMap<String, f64>,
    loads: &mut Vec<Interval>,
    holder: &str,
    lo: f64,
    end: f64,
) {
    let Some(start) = pending.remove(holder) else {
        return;
    };
    if start >= lo && end > start {
        loads.push(Interval {
            holder: holder.to_owned(),
            start,
            end,
        });
    }
}

/// Parses the wait.log rows of `text` into `log` and `pending`, which carry on from whatever an earlier call left there.
/// `text` is complete lines, each ending in a newline, and an empty `text` adds nothing. A claim row's wait ends at the
/// claim, and so does a memory-wait or fallback-wait row's. A load row over its max opens a load wait, and a row at or
/// under it closes that wait. A give-up row ends a pending load wait that opened inside its own window. A load wait still
/// open after the last row stays in `pending` and makes no interval. Rows of any other shape are skipped.
fn extend_wait_log(log: &mut WaitLog, pending: &mut HashMap<String, f64>, text: &str) {
    if text.is_empty() {
        return;
    }
    // Rows end at \n only: a \r inside a row's detail is data, not a line end.
    for raw in text.strip_suffix('\n').unwrap_or(text).split('\n') {
        let line = drop_unknown_keys(raw);
        if let Some(m) = WAIT_ROW.captures(&line) {
            let (Some(end), Ok(wait)) = (local_secs(&m[1]), m[3].parse::<f64>()) else {
                continue;
            };
            log.note_row(end);
            end_load_wait(pending, &mut log.loads, &m[2], end - wait, end);
            if wait > 0.0 {
                log.slots.push(Interval {
                    holder: m[2].to_owned(),
                    start: end - wait,
                    end,
                });
            }
        } else if let Some(m) = LOAD_ROW.captures(&line) {
            let (Some(at), Ok(load), Ok(max)) =
                (local_secs(&m[1]), m[3].parse::<f64>(), m[4].parse::<f64>())
            else {
                continue;
            };
            log.note_row(at);
            if load > max {
                pending.insert(m[2].to_owned(), at);
            } else if let Some(start) = pending.remove(&m[2]).filter(|start| *start < at) {
                log.loads.push(Interval {
                    holder: m[2].to_owned(),
                    start,
                    end: at,
                });
            }
        } else if let Some(m) = GIVE_UP_ROW.captures(&line) {
            let (Some(end), Ok(wait)) = (local_secs(&m[1]), m[3].parse::<f64>()) else {
                continue;
            };
            log.note_row(end);
            end_load_wait(pending, &mut log.loads, &m[2], end - wait, end);
        } else if let Some(m) = MEMORY_WAIT_ROW.captures(&line).or_else(|| FALLBACK_WAIT_ROW.captures(&line)) {
            let (Some(end), Ok(wait)) = (local_secs(&m[1]), m[3].parse::<f64>()) else {
                continue;
            };
            log.note_row(end);
            if wait > 0.0 {
                log.slots.push(Interval {
                    holder: m[2].to_owned(),
                    start: end - wait,
                    end,
                });
            }
        }
    }
}

/// The wait.log path tools/build-slot.sh writes: in `$BUILD_SLOT_DIR`, or in the `gate.slotDir` setting when that
/// variable is unset or empty. `None` when the setting starts with `~` and no home directory is known.
pub(super) fn wait_log_path(settings: &frank_settings::Settings, agent_dir: &Path) -> Option<PathBuf> {
    std::env::var_os("BUILD_SLOT_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| frank_settings::gate::slot_dir(settings, agent_dir).ok())
        .map(|dir| dir.join("wait.log"))
}

/// The parsed wait.log at one path, kept between reads. `log` and `pending` cover the complete lines of the first
/// `parsed_upto` bytes. `tail` checksums the bytes just before that, so a later read can tell they are still the file's.
/// `modified` and `len` are the file's metadata at the last read; while both still match, `log` is current. The live file
/// runs to megabytes and an archive pass reads it once per transcript.
struct CachedWaitLog {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
    parsed_upto: u64,
    tail: u64,
    log: Arc<WaitLog>,
    pending: HashMap<String, f64>,
}

/// The parsed wait.log, shared by the lanes of an archive pass. It is parsed once; after that only the bytes appended
/// since the last read are parsed, while the bytes already parsed are unchanged.
static WAIT_LOG_CACHE: Mutex<Option<CachedWaitLog>> = Mutex::new(None);

/// How many bytes before a parsed position its checksum covers, and so how far a prefix check reads back.
const TAIL_BYTES: usize = 4096;

/// FNV-1a, 64-bit: the checksum of the bytes before a parsed position.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The bytes of `path` from offset `from` up to `to`, or up to its end when it is shorter.
fn read_range(path: &Path, from: u64, to: u64) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut bytes = Vec::with_capacity((to - from) as usize);
    file.take(to - from).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// Parses the complete lines of `path` past `state`'s parsed position, up to `len` bytes, into `state`. `None` when the
/// bytes before that position no longer match `state.tail`: the file was rewritten or cut short, and the caller parses it
/// from byte 0. A trailing line without its newline is left for a later read.
fn extend_state(path: &Path, mut state: CachedWaitLog, len: u64) -> Option<CachedWaitLog> {
    let from = state.parsed_upto;
    let window = from.saturating_sub(TAIL_BYTES as u64);
    let bytes = read_range(path, window, len)?;
    // The parsed position is at `split` in `bytes`: the window holds the whole tail, or the whole prefix.
    let split = (from - window) as usize;
    if from != 0 && (bytes.len() < split || fnv1a(&bytes[..split]) != state.tail) {
        return None;
    }
    let complete = bytes[split..]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |at| at + 1);
    let end = split + complete;
    extend_wait_log(
        Arc::make_mut(&mut state.log),
        &mut state.pending,
        &String::from_utf8_lossy(&bytes[split..end]),
    );
    state.parsed_upto = from + complete as u64;
    state.tail = fnv1a(&bytes[end.saturating_sub(TAIL_BYTES)..end]);
    Some(state)
}

/// The parsed wait.log at `path`, or `None` when the file cannot be read. The cached parse is extended by the bytes
/// appended since its last read, when the bytes it already parsed are unchanged; otherwise the file is parsed from byte 0.
fn wait_log(path: &Path) -> Option<Arc<WaitLog>> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let len = meta.len();
    let mut cache = WAIT_LOG_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(hit) = cache
        .as_ref()
        .filter(|hit| hit.path == path && hit.modified == modified && hit.len == len)
    {
        return Some(Arc::clone(&hit.log));
    }
    // The cached parse grows when its prefix still matches the file; otherwise the file is parsed from byte 0.
    let grown = cache
        .take()
        .filter(|hit| hit.path == path && hit.parsed_upto <= len)
        .and_then(|hit| extend_state(path, hit, len));
    let mut state = match grown {
        Some(state) => state,
        None => extend_state(
            path,
            CachedWaitLog {
                path: path.to_path_buf(),
                modified,
                len,
                parsed_upto: 0,
                tail: 0,
                log: Arc::default(),
                pending: HashMap::new(),
            },
            len,
        )?,
    };
    state.modified = modified;
    state.len = len;
    let log = Arc::clone(&state.log);
    *cache = Some(state);
    Some(log)
}

/// The kind of a tool call. A `task` that names `wait`, a `jobs` wait, and a bash call that runs the land gate are
/// their own kinds (tools/lane-retro.py `tool_kind`).
fn wait_kind(name: &str, args: &JsonObject) -> SpanKind {
    match name {
        n if n == TASK.as_str() && args.contains_key("wait") => SpanKind::ChildWait,
        n if n == JOBS.as_str()
            && args.get("action").and_then(serde_json::Value::as_str) == Some("wait") =>
        {
            SpanKind::JobWait
        }
        n if n == BASH.as_str() && GATE_CALL.is_match(command_of(args)) => SpanKind::Gate,
        n if n == BASH.as_str() => SpanKind::Bash,
        _ => SpanKind::Tool,
    }
}

/// The command a bash call ran, or empty.
fn command_of(args: &JsonObject) -> &str {
    args.get("command")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
}

/// The build-slot holders a bash command names.
fn slot_holders(command: &str) -> Vec<String> {
    SLOT_CALL
        .captures_iter(command)
        .map(|found| found[1].to_owned())
        .collect()
}

/// The lane's bash calls indexed for `slot_waits`: the calls that run the land gate, and per build-slot holder name the
/// calls that name it. Each list keeps the lane's call order, so the first call still wins a tie.
#[derive(Default)]
struct SlotIndex<'a> {
    gates: Vec<&'a BashCall>,
    by_holder: HashMap<&'a str, Vec<&'a BashCall>>,
}

impl<'a> SlotIndex<'a> {
    fn new(bash: &'a [BashCall]) -> Self {
        let mut index = Self::default();
        for call in bash {
            if call.gate {
                index.gates.push(call);
            }
            for name in &call.holders {
                index.by_holder.entry(name.as_str()).or_default().push(call);
            }
        }
        index
    }
}

/// Splits the build-slot waits of one kind into the part a bash call of this lane waited in (`foreground`) and the
/// whole wait a background job left (`background`). A wait is for this lane when its holder is one a bash call names,
/// or the `gate-` holder of this lane's own land gate (tools/lane-retro.py `slot_waits`).
fn slot_waits(
    index: &SlotIndex,
    waits: &[Interval],
    wall: (f64, f64),
    own_gate: Option<&str>,
    foreground: SpanKind,
    background: SpanKind,
    spans: &mut Vec<Span>,
) {
    for wait in waits {
        // A wait that ends at or before the lane's window starts, or starts at or after it ends, clips to no time in
        // `attribute`, so it is skipped before any bash call is looked at.
        if wait.end <= wall.0 || wait.start >= wall.1 {
            continue;
        }
        let holder = wait.holder.as_str();
        let candidates = if holder.starts_with("gate-") {
            if own_gate != Some(holder) {
                continue;
            }
            &index.gates
        } else {
            match index.by_holder.get(holder) {
                Some(calls) => calls,
                None => continue,
            }
        };
        // The bash call the wait ends inside, within SLOT_TOLERANCE, that overlaps it most. The first call wins a tie.
        let mut best: Option<(f64, &BashCall)> = None;
        for &call in candidates {
            if !(call.start - SLOT_TOLERANCE < wait.end && wait.end <= call.end + SLOT_TOLERANCE) {
                continue;
            }
            let overlap = wait.end.min(call.end) - wait.start.max(call.start);
            if best.is_none_or(|(kept, _)| overlap > kept) {
                best = Some((overlap, call));
            }
        }
        match best.filter(|(overlap, _)| *overlap > 0.0) {
            Some((_, call)) => spans.push(Span {
                kind: foreground,
                start: wait.start.max(call.start),
                end: wait.end.min(call.end),
            }),
            None => spans.push(Span {
                kind: background,
                start: wait.start,
                end: wait.end,
            }),
        }
    }
}

/// Each elementary interval of the wall window goes to one span: the lowest rank present, then the longest span of
/// that rank, then the earliest. Uncovered time is idle. Returns each span's owned seconds, in `spans` order, and the
/// idle seconds (tools/lane-retro.py `attribute`).
fn attribute(spans: &[Span], wall_start: f64, wall_end: f64) -> (Vec<f64>, f64) {
    let mut live: Vec<(f64, f64, usize)> = spans
        .iter()
        .enumerate()
        .filter_map(|(index, span)| {
            let (a, b) = (span.start.max(wall_start), span.end.min(wall_end));
            (b > a).then_some((a, b, index))
        })
        .collect();
    let mut cuts = vec![wall_start, wall_end];
    cuts.extend(live.iter().flat_map(|&(a, b, _)| [a, b]));
    cuts.sort_by(f64::total_cmp);
    cuts.dedup();
    live.sort_by(|x, y| {
        x.0.total_cmp(&y.0)
            .then(x.1.total_cmp(&y.1))
            .then(x.2.cmp(&y.2))
    });

    let mut owned = vec![0.0; spans.len()];
    let mut idle = 0.0;
    let mut active: Vec<(f64, f64, usize)> = Vec::new();
    let mut next = 0;
    for pair in cuts.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        while next < live.len() && live[next].0 <= a {
            active.push(live[next]);
            next += 1;
        }
        active.retain(|span| span.1 > a);
        let Some(winner) = active.iter().min_by(|x, y| {
            spans[x.2]
                .kind
                .rank()
                .cmp(&spans[y.2].kind.rank())
                .then((y.1 - y.0).total_cmp(&(x.1 - x.0)))
                .then(x.2.cmp(&y.2))
        }) else {
            idle += b - a;
            continue;
        };
        owned[winner.2] += b - a;
    }
    (owned, idle)
}

/// Whole seconds, clamped at zero. tools/lane-retro.py's `cell` prints one decimal place (lane-retro.py:1329-1335);
/// this column's unit is whole integer seconds, so the value is rounded here.
fn whole_secs(secs: f64) -> i64 {
    secs.max(0.0).round() as i64
}

/// The six wait columns of a lane, from its own entries and the wait.log at `log_path` (tools/lane-retro.py
/// `session_lane`, `scan`, `attribute` and the `analyse` sums). The wall window runs from the header to the last entry.
/// A header with no readable timestamp leaves all six unknown. No `log_path`, or a wait.log that cannot be read, leaves
/// the two build-slot waits unknown.
/// A readable wait.log with no row for the lane gives those two a measured zero. A wait.log whose first row comes
/// after the lane's wall window ends cannot describe the lane, so it leaves those two unknown as well.
pub(super) fn lane_waits(
    own: &[&SessionEntry],
    started: &str,
    branch: Option<&str>,
    log_path: Option<&Path>,
) -> LaneWaits {
    let Some(start_ms) = parsed_ms(started) else {
        return LaneWaits::default();
    };
    let mut end_ms = start_ms;
    for entry in own
        .iter()
        .filter(|entry| !matches!(entry, SessionEntry::Call(call) if call.call.lane.is_some()))
    {
        if let Some(ms) = parsed_ms(entry.timestamp()) {
            end_ms = end_ms.max(ms);
        }
    }
    let (wall_start, wall_end) = (start_ms as f64 / 1000.0, end_ms as f64 / 1000.0);

    let calls = calls_by_id(own);
    let no_args = JsonObject::new();
    let mut spans = Vec::new();
    let mut bash = Vec::new();
    for entry in own {
        match entry {
            SessionEntry::Call(call) if call.call.lane.is_none() => {
                let timing = &call.call.timing;
                if let (Some(start), Some(done)) = (timing.request_start_ms, timing.done_ms) {
                    spans.push(Span {
                        kind: SpanKind::Model,
                        start: start as f64 / 1000.0,
                        end: done as f64 / 1000.0,
                    });
                }
            }
            SessionEntry::Message(message) => {
                let Message::ToolResult(result) = &message.message else {
                    continue;
                };
                let (name, args) = match calls.get(result.tool_call_id.as_str()) {
                    Some(call) => (call.name.as_str(), &call.arguments),
                    None => (result.tool_name.as_str(), &no_args),
                };
                let kind = wait_kind(name, args);
                let end = result.timestamp as f64 / 1000.0;
                let start = end - result.duration_ms.unwrap_or(0) as f64 / 1000.0;
                spans.push(Span { kind, start, end });
                if matches!(kind, SpanKind::Gate | SpanKind::Bash) {
                    bash.push(BashCall {
                        start,
                        end,
                        gate: kind == SpanKind::Gate,
                        holders: slot_holders(command_of(args)),
                    });
                }
            }
            _ => {}
        }
    }

    let wait_log = log_path.and_then(wait_log);
    if let Some(log) = &wait_log {
        // The lane's own land gate holds `gate-<branch with / as ->`, which no bash call names.
        let own_gate = branch
            .filter(|branch| !branch.is_empty())
            .map(|branch| format!("gate-{}", branch.replace('/', "-")));
        let index = SlotIndex::new(&bash);
        slot_waits(
            &index,
            &log.slots,
            (wall_start, wall_end),
            own_gate.as_deref(),
            SpanKind::SlotWait,
            SpanKind::SlotWaitBackground,
            &mut spans,
        );
        slot_waits(
            &index,
            &log.loads,
            (wall_start, wall_end),
            own_gate.as_deref(),
            SpanKind::LoadWait,
            SpanKind::LoadWaitBackground,
            &mut spans,
        );
    }

    let (owned, idle) = attribute(&spans, wall_start, wall_end);
    let secs = |kinds: &[SpanKind]| {
        whole_secs(
            spans
                .iter()
                .zip(&owned)
                .filter(|(span, _)| kinds.contains(&span.kind))
                .map(|(_, secs)| secs)
                .sum::<f64>(),
        )
    };
    let covering = wait_log.as_ref().filter(|log| log.covers(wall_end));
    LaneWaits {
        child_wait_s: Some(secs(&[SpanKind::ChildWait])),
        slot_wait_s: covering
            .map(|_| secs(&[SpanKind::SlotWait, SpanKind::SlotWaitBackground])),
        load_wait_s: covering
            .map(|_| secs(&[SpanKind::LoadWait, SpanKind::LoadWaitBackground])),
        gate_s: Some(secs(&[SpanKind::Gate])),
        idle_s: Some(whole_secs(idle)),
        job_wait_s: Some(secs(&[SpanKind::JobWait])),
    }
}

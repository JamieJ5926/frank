//! Per-machine balance state: the pause, the drain, the resource claims, the last load sample and
//! the balancer's hold in `<dir>/<machine>.balance.json`.

use std::fmt::Write as _;
use std::io;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// A machine pause. `until_unix` absent means the pause lasts until `resume`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pause {
    pub until_unix: Option<u64>,
    pub builds: bool,
    pub lanes: bool,
}

/// A machine drain. It holds new builds and lanes until `resume`; running work finishes.
/// `reason` is why the machine is draining.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drain {
    pub reason: Option<String>,
}

/// One share of a machine's resources. Manual claims set none of the optional cap fields and
/// have no expiry, so they never change caps and stay live until released. `is_live` and the
/// effective-cap helpers below ignore a claim once `expires_unix` is reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub holder: String,
    pub cpu: u32,
    pub ram_gb: u32,
    pub gpu: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_slots: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_slots: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_nice: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_unix: Option<u64>,
}

impl Claim {
    /// Whether this claim is still live at `now_unix`; a claim with no expiry never expires.
    pub fn is_live(&self, now_unix: u64) -> bool {
        self.expires_unix.map_or(true, |until| now_unix < until)
    }
}

/// One reading of a machine. A figure that could not be read is `None`, never zero.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Sample {
    pub at_unix: u64,
    pub cpu_percent: Option<f64>,
    /// The one-minute load average over cores.
    pub load_per_core: Option<f64>,
    /// The share of RAM in use, 0 to 1.
    pub mem_used: Option<f64>,
    pub slots_used: Option<u32>,
    pub slots_total: Option<u32>,
    pub queue_depth: Option<u32>,
    pub lanes: Option<u32>,
}

/// The balancer's own hold, apart from the user's `pause`. It ends at `until_unix` unless a later
/// sample renews it, so a stopped daemon never leaves a machine held.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoHold {
    pub since_unix: u64,
    pub until_unix: u64,
    pub load_per_core: f64,
}

/// The load marks, per core, and how long one hold lasts without renewal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Marks {
    pub high: f64,
    pub low: f64,
    pub hold_secs: u64,
}

/// What one recorded sample changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change {
    pub held: bool,
    pub released: bool,
    pub gained_room: bool,
}

/// Everything one machine's balance file holds.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct MachineState {
    pub pause: Option<Pause>,
    pub drain: Option<Drain>,
    pub claims: Vec<Claim>,
    pub sample: Option<Sample>,
    pub hold: Option<AutoHold>,
}

impl MachineState {
    /// The claims that have not expired at `now_unix`.
    pub fn live_claims(&self, now_unix: u64) -> Vec<&Claim> {
        self.claims.iter().filter(|c| c.is_live(now_unix)).collect()
    }
}

/// The lane cap after live claims' `lane_slots` caps: the minimum with `configured`, where
/// `configured` 0 means unlimited. Returns 0 only when unlimited with no active `lane_slots`
/// reservation; an active reservation still reduces an unlimited cap to its `lane_slots`. Manual
/// claims carry no cap fields and no expiry, so they never change caps.
pub fn effective_lane_cap(configured: u32, state: &MachineState, now_unix: u64) -> u32 {
    let mut cap = configured;
    for slots in state
        .live_claims(now_unix)
        .into_iter()
        .filter_map(|claim| claim.lane_slots)
    {
        cap = if cap == 0 { slots } else { cap.min(slots) };
    }
    cap
}

/// The build slot cap after live claims' `build_slots` caps: the minimum with `configured`. Manual
/// claims carry no cap fields and no expiry, so they never change caps.
pub fn effective_build_slots(configured: u32, state: &MachineState, now_unix: u64) -> u32 {
    state
        .live_claims(now_unix)
        .into_iter()
        .filter_map(|claim| claim.build_slots)
        .fold(configured, u32::min)
}

/// The highest `build_nice` among live claims that set one, or `None` when none does. Manual claims
/// carry no cap fields and no expiry, so they never change build nice.
pub fn active_build_nice(state: &MachineState, now_unix: u64) -> Option<u32> {
    state
        .live_claims(now_unix)
        .into_iter()
        .filter_map(|claim| claim.build_nice)
        .max()
}

/// Pauses `machine` in `dir`, keeping its claims. `until_unix` absent means no expiry.
pub fn pause(
    dir: &Path,
    machine: &str,
    builds: bool,
    lanes: bool,
    until_unix: Option<u64>,
) -> io::Result<()> {
    update(dir, machine, |state| {
        state.pause = Some(Pause {
            until_unix,
            builds,
            lanes,
        });
    })
}

/// Marks `machine` as draining in `dir`, keeping its pause and claims. `reason` is optional.
pub fn drain(dir: &Path, machine: &str, reason: Option<&str>) -> io::Result<()> {
    update(dir, machine, |state| {
        state.drain = Some(Drain {
            reason: reason.map(str::to_owned),
        });
    })
}

/// Clears the pause, drain, balancer hold and every claim on `machine`, keeping its last sample.
/// An unparseable file is replaced with an empty state.
pub fn resume(dir: &Path, machine: &str) -> io::Result<()> {
    let load_or_empty = |dir: &Path, machine: &str| match load(dir, machine) {
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(MachineState::default()),
        loaded => loaded,
    };
    update_from(dir, machine, load_or_empty, |state| {
        state.pause = None;
        state.drain = None;
        state.claims.clear();
        state.hold = None;
    })
}

/// Records `claim` on `machine`, replacing the claim with the same holder.
pub fn shrink(dir: &Path, machine: &str, claim: Claim) -> io::Result<()> {
    update(dir, machine, |state| {
        if let Some(existing) = state
            .claims
            .iter_mut()
            .find(|row| row.holder == claim.holder)
        {
            *existing = claim;
        } else {
            state.claims.push(claim);
        }
    })
}

/// Removes every claim `holder` holds on `machine`, keeping the pause.
pub fn release(dir: &Path, machine: &str, holder: &str) -> io::Result<()> {
    update(dir, machine, |state| {
        state.claims.retain(|claim| claim.holder != holder);
    })
}

/// Runs `change` on `machine`'s state under its lock, so a writer in another process cannot
/// save over this change with an older read.
pub fn edit(dir: &Path, machine: &str, change: impl FnOnce(&mut MachineState)) -> io::Result<()> {
    update(dir, machine, change)
}

/// Stores `sample` as `machine`'s latest reading and moves the balancer hold by `marks`, with the
/// sample's time as now. The user's pause, drain and claims are left as they are.
pub fn record_sample(
    dir: &Path,
    machine: &str,
    sample: Sample,
    marks: Marks,
) -> io::Result<Change> {
    update(dir, machine, |state| {
        let now = sample.at_unix;
        let live = state.hold.as_ref().filter(|hold| now < hold.until_unix);
        let hold = next_hold(live, sample.load_per_core, now, marks);
        let held = live.is_none() && hold.is_some();
        let released = state.hold.is_some() && hold.is_none();
        let was_full = state.sample.as_ref().and_then(slots_full) == Some(true);
        let gained_room = released || (was_full && slots_full(&sample) == Some(false));
        state.hold = hold;
        state.sample = Some(sample);
        Change {
            held,
            released,
            gained_room,
        }
    })
}

/// The hold after one reading. Two marks keep a load that hovers around one of them from flapping.
/// An unread load says nothing, so a live hold is neither renewed nor dropped.
fn next_hold(
    live: Option<&AutoHold>,
    load: Option<f64>,
    now: u64,
    marks: Marks,
) -> Option<AutoHold> {
    let Some(load) = load.filter(|load| load.is_finite()) else {
        return live.cloned();
    };
    if load < marks.low || (load < marks.high && live.is_none()) {
        return None;
    }
    Some(AutoHold {
        since_unix: live.map_or(now, |hold| hold.since_unix),
        until_unix: now.saturating_add(marks.hold_secs),
        load_per_core: load,
    })
}

/// Whether every build slot was busy, or `None` when the counts were not read.
fn slots_full(sample: &Sample) -> Option<bool> {
    let (used, total) = (sample.slots_used?, sample.slots_total?);
    Some(total > 0 && used >= total)
}

/// The live balancer hold's reason at `now_unix`, for ranking.
pub fn busy_hold(state: &MachineState, now_unix: u64) -> Option<String> {
    let hold = state
        .hold
        .as_ref()
        .filter(|hold| now_unix < hold.until_unix)?;
    Some(format!(
        "busy: load {:.2} per core, held since {}",
        hold.load_per_core, hold.since_unix
    ))
}

/// Reads `machine`'s state. A missing file is an empty state.
pub fn load(dir: &Path, machine: &str) -> io::Result<MachineState> {
    let path = state_path(dir, machine);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(MachineState::default()),
        Err(error) => return Err(error),
    };
    parse_state(&text).map_err(|message| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {message}", path.display()),
        )
    })
}

/// Whether `state` holds a pause that has not expired at `now_unix`.
pub fn paused_now(state: &MachineState, now_unix: u64) -> bool {
    state.pause.as_ref().is_some_and(|pause| {
        pause
            .until_unix
            .map_or(true, |until_unix| now_unix < until_unix)
    })
}

/// The reason `state` holds new lanes at `now_unix`: `Some(reason)` when `state` is draining,
/// naming the drain reason when one is recorded, or when a pause that has not expired sets
/// `lanes`; else `None`.
pub fn lanes_hold(state: &MachineState, now_unix: u64) -> Option<String> {
    if let Some(drain) = &state.drain {
        return Some(match &drain.reason {
            Some(reason) => format!("draining until resumed: {reason}"),
            None => "draining until resumed".to_owned(),
        });
    }
    if !paused_now(state, now_unix) {
        return None;
    }
    let pause = state.pause.as_ref()?;
    if !pause.lanes {
        return None;
    }
    Some(match pause.until_unix {
        Some(until_unix) => format!("paused for lanes until {until_unix}"),
        None => "paused for lanes until resumed".to_owned(),
    })
}

fn state_path(dir: &Path, machine: &str) -> PathBuf {
    dir.join(format!("{machine}.balance.json"))
}

/// Loads, changes and saves `machine`'s state under its lock, so a writer in another process
/// cannot save over this change with an older read.
fn update<T>(
    dir: &Path,
    machine: &str,
    change: impl FnOnce(&mut MachineState) -> T,
) -> io::Result<T> {
    update_from(dir, machine, load, change)
}

/// `update`, reading the state with `read` once the lock is held.
fn update_from<T>(
    dir: &Path,
    machine: &str,
    read: impl FnOnce(&Path, &str) -> io::Result<MachineState>,
    change: impl FnOnce(&mut MachineState) -> T,
) -> io::Result<T> {
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    // A file of its own: `save` renames over the JSON, which would leave a lock on the old inode.
    let lock = std::fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!("{machine}.balance.lock")))?;
    // SAFETY: the descriptor belongs to `lock`, which stays open across the call.
    while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    let mut state = read(dir, machine)?;
    let out = change(&mut state);
    save(dir, machine, &state)?;
    Ok(out)
}

fn save(dir: &Path, machine: &str, state: &MachineState) -> io::Result<()> {
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let sequence = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = state_path(dir, machine);
    let temp = dir.join(format!(
        ".{machine}.balance.json.{}.{sequence}",
        std::process::id()
    ));
    if let Err(error) =
        std::fs::write(&temp, encode_state(state)).and_then(|()| std::fs::rename(&temp, &path))
    {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

fn encode_state(state: &MachineState) -> String {
    let mut out = String::from("{\"pause\":");
    match &state.pause {
        None => out.push_str("null"),
        Some(pause) => {
            out.push_str("{\"until_unix\":");
            match pause.until_unix {
                Some(until_unix) => {
                    let _ = write!(&mut out, "{until_unix}");
                }
                None => out.push_str("null"),
            }
            let _ = write!(
                &mut out,
                ",\"builds\":{},\"lanes\":{}}}",
                pause.builds, pause.lanes
            );
        }
    }
    out.push_str(",\"drain\":");
    match &state.drain {
        None => out.push_str("null"),
        Some(drain) => {
            out.push_str("{\"reason\":");
            match &drain.reason {
                None => out.push_str("null"),
                Some(reason) => {
                    out.push('"');
                    encode_string(reason, &mut out);
                    out.push('"');
                }
            }
            out.push('}');
        }
    }
    out.push_str(",\"claims\":[");
    for (index, claim) in state.claims.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str("{\"holder\":\"");
        encode_string(&claim.holder, &mut out);
        let _ = write!(
            &mut out,
            "\",\"cpu\":{},\"ram_gb\":{},\"gpu\":\"",
            claim.cpu, claim.ram_gb
        );
        encode_string(&claim.gpu, &mut out);
        out.push('"');
        if let Some(lane_slots) = claim.lane_slots {
            let _ = write!(&mut out, ",\"lane_slots\":{lane_slots}");
        }
        if let Some(build_slots) = claim.build_slots {
            let _ = write!(&mut out, ",\"build_slots\":{build_slots}");
        }
        if let Some(build_nice) = claim.build_nice {
            let _ = write!(&mut out, ",\"build_nice\":{build_nice}");
        }
        if let Some(expires_unix) = claim.expires_unix {
            let _ = write!(&mut out, ",\"expires_unix\":{expires_unix}");
        }
        out.push('}');
    }
    out.push_str("],\"sample\":");
    match &state.sample {
        None => out.push_str("null"),
        Some(sample) => {
            let _ = write!(&mut out, "{{\"at_unix\":{}", sample.at_unix);
            encode_float("cpu_percent", sample.cpu_percent, &mut out);
            encode_float("load_per_core", sample.load_per_core, &mut out);
            encode_float("mem_used", sample.mem_used, &mut out);
            encode_count("slots_used", sample.slots_used, &mut out);
            encode_count("slots_total", sample.slots_total, &mut out);
            encode_count("queue_depth", sample.queue_depth, &mut out);
            encode_count("lanes", sample.lanes, &mut out);
            out.push('}');
        }
    }
    out.push_str(",\"hold\":");
    match &state.hold {
        None => out.push_str("null"),
        Some(hold) => {
            let _ = write!(
                &mut out,
                "{{\"since_unix\":{},\"until_unix\":{}",
                hold.since_unix, hold.until_unix
            );
            encode_float("load_per_core", Some(hold.load_per_core), &mut out);
            out.push('}');
        }
    }
    out.push('}');
    out
}

/// Appends `,"key":value`. JSON has no NaN or infinity, so those are written as null.
fn encode_float(key: &str, value: Option<f64>, out: &mut String) {
    let _ = match value.filter(|value| value.is_finite()) {
        Some(value) => write!(out, ",\"{key}\":{value}"),
        None => write!(out, ",\"{key}\":null"),
    };
}

fn encode_count(key: &str, value: Option<u32>, out: &mut String) {
    let _ = match value {
        Some(value) => write!(out, ",\"{key}\":{value}"),
        None => write!(out, ",\"{key}\":null"),
    };
}

fn encode_string(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            ch if (ch as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
}

struct Json<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> Json<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, pos: 0 }
    }

    fn skip_ws(&mut self) {
        while let Some(byte) = self.text.as_bytes().get(self.pos) {
            if matches!(byte, b' ' | b'\n' | b'\r' | b'\t') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.text.as_bytes().get(self.pos).copied()
    }

    fn take(&mut self, byte: u8) -> Result<(), String> {
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!("expected '{}' at byte {}", byte as char, self.pos))
        }
    }

    fn take_literal(&mut self, literal: &str) -> Result<(), String> {
        self.skip_ws();
        if self.text[self.pos..].starts_with(literal) {
            self.pos += literal.len();
            Ok(())
        } else {
            Err(format!("expected {literal} at byte {}", self.pos))
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.take(b'"')?;
        let mut out = String::new();
        loop {
            let ch = self.text[self.pos..]
                .chars()
                .next()
                .ok_or_else(|| "unterminated string".to_owned())?;
            self.pos += ch.len_utf8();
            match ch {
                '"' => return Ok(out),
                '\\' => {
                    let escape = self.text[self.pos..]
                        .chars()
                        .next()
                        .ok_or_else(|| "unterminated escape".to_owned())?;
                    self.pos += escape.len_utf8();
                    match escape {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\u{0008}'),
                        'f' => out.push('\u{000c}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let first = self.parse_hex4()?;
                            let code = if (0xD800..=0xDBFF).contains(&first) {
                                self.take(b'\\')?;
                                self.take(b'u')?;
                                let second = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&second) {
                                    return Err("invalid low surrogate".to_owned());
                                }
                                0x10000
                                    + ((u32::from(first) - 0xD800) << 10)
                                    + (u32::from(second) - 0xDC00)
                            } else {
                                u32::from(first)
                            };
                            out.push(
                                char::from_u32(code)
                                    .ok_or_else(|| "invalid unicode escape".to_owned())?,
                            );
                        }
                        _ => return Err(format!("invalid escape \\{escape}")),
                    }
                }
                ch => out.push(ch),
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let end = self.pos + 4;
        if end > self.text.len() {
            return Err("short unicode escape".to_owned());
        }
        if !self.text.is_char_boundary(self.pos) || !self.text.is_char_boundary(end) {
            return Err(format!("invalid unicode escape at byte {}", self.pos));
        }
        let digits = &self.text[self.pos..end];
        self.pos = end;
        u16::from_str_radix(digits, 16).map_err(|_| format!("invalid unicode escape {digits}"))
    }

    fn parse_u64(&mut self) -> Result<u64, String> {
        self.skip_ws();
        let start = self.pos;
        while let Some(byte) = self.text.as_bytes().get(self.pos) {
            if byte.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if start == self.pos {
            return Err(format!("expected number at byte {}", self.pos));
        }
        self.text[start..self.pos]
            .parse::<u64>()
            .map_err(|_| format!("invalid number at byte {start}"))
    }

    fn parse_u32(&mut self) -> Result<u32, String> {
        let value = self.parse_u64()?;
        u32::try_from(value).map_err(|_| format!("number {value} out of range"))
    }

    fn parse_bool(&mut self) -> Result<bool, String> {
        match self.peek() {
            Some(b't') => {
                self.take_literal("true")?;
                Ok(true)
            }
            Some(b'f') => {
                self.take_literal("false")?;
                Ok(false)
            }
            _ => Err(format!("expected boolean at byte {}", self.pos)),
        }
    }

    fn take_number(&mut self) -> Result<&'a str, String> {
        self.skip_ws();
        let start = self.pos;
        while let Some(byte) = self.text.as_bytes().get(self.pos) {
            if byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if start == self.pos {
            Err(format!("unexpected byte at {}", self.pos))
        } else {
            Ok(&self.text[start..self.pos])
        }
    }

    fn parse_f64(&mut self) -> Result<f64, String> {
        let digits = self.take_number()?;
        digits
            .parse::<f64>()
            .map_err(|_| format!("invalid number {digits}"))
    }

    /// `null` as `None`, anything else read by `value`.
    fn nullable<T>(
        &mut self,
        value: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<Option<T>, String> {
        if self.peek() == Some(b'n') {
            self.take_literal("null")?;
            return Ok(None);
        }
        value(self).map(Some)
    }

    fn parse_object(
        &mut self,
        mut field: impl FnMut(&mut Self, &str) -> Result<(), String>,
    ) -> Result<(), String> {
        self.take(b'{')?;
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.take(b':')?;
            field(self, &key)?;
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(format!("expected ',' or '}}' at byte {}", self.pos)),
            }
        }
    }

    fn parse_array<T>(
        &mut self,
        mut item: impl FnMut(&mut Self) -> Result<T, String>,
    ) -> Result<Vec<T>, String> {
        self.take(b'[')?;
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(items);
        }
        loop {
            items.push(item(self)?);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(items);
                }
                _ => return Err(format!("expected ',' or ']' at byte {}", self.pos)),
            }
        }
    }

    fn skip_value(&mut self) -> Result<(), String> {
        match self.peek().ok_or_else(|| "unexpected end".to_owned())? {
            b'{' => self.parse_object(|json, _| json.skip_value()),
            b'[' => self.parse_array(|json| json.skip_value()).map(|_| ()),
            b'"' => self.parse_string().map(|_| ()),
            b't' => self.take_literal("true"),
            b'f' => self.take_literal("false"),
            b'n' => self.take_literal("null"),
            _ => self.take_number().map(|_| ()),
        }
    }

    fn parse_pause(&mut self) -> Result<Option<Pause>, String> {
        if self.peek() == Some(b'n') {
            self.take_literal("null")?;
            return Ok(None);
        }
        let mut pause = Pause {
            until_unix: None,
            builds: false,
            lanes: false,
        };
        self.parse_object(|json, key| {
            match key {
                "until_unix" => pause.until_unix = json.nullable(Json::parse_u64)?,
                "builds" => pause.builds = json.parse_bool()?,
                "lanes" => pause.lanes = json.parse_bool()?,
                _ => json.skip_value()?,
            }
            Ok(())
        })?;
        Ok(Some(pause))
    }

    fn parse_drain(&mut self) -> Result<Option<Drain>, String> {
        if self.peek() == Some(b'n') {
            self.take_literal("null")?;
            return Ok(None);
        }
        let mut drain = Drain { reason: None };
        self.parse_object(|json, key| {
            match key {
                "reason" => drain.reason = json.nullable(Json::parse_string)?,
                _ => json.skip_value()?,
            }
            Ok(())
        })?;
        Ok(Some(drain))
    }

    fn parse_claim(&mut self) -> Result<Claim, String> {
        let mut claim = Claim {
            holder: String::new(),
            cpu: 0,
            ram_gb: 0,
            gpu: String::new(),
            lane_slots: None,
            build_slots: None,
            build_nice: None,
            expires_unix: None,
        };
        self.parse_object(|json, key| {
            match key {
                "holder" => claim.holder = json.parse_string()?,
                "cpu" => claim.cpu = json.parse_u32()?,
                "ram_gb" => claim.ram_gb = json.parse_u32()?,
                "gpu" => claim.gpu = json.parse_string()?,
                "lane_slots" => claim.lane_slots = json.nullable(Json::parse_u32)?,
                "build_slots" => claim.build_slots = json.nullable(Json::parse_u32)?,
                "build_nice" => claim.build_nice = json.nullable(Json::parse_u32)?,
                "expires_unix" => claim.expires_unix = json.nullable(Json::parse_u64)?,
                _ => json.skip_value()?,
            }
            Ok(())
        })?;
        Ok(claim)
    }

    fn parse_sample(&mut self) -> Result<Sample, String> {
        let mut sample = Sample::default();
        self.parse_object(|json, key| {
            match key {
                "at_unix" => sample.at_unix = json.parse_u64()?,
                "cpu_percent" => sample.cpu_percent = json.nullable(Json::parse_f64)?,
                "load_per_core" => sample.load_per_core = json.nullable(Json::parse_f64)?,
                "mem_used" => sample.mem_used = json.nullable(Json::parse_f64)?,
                "slots_used" => sample.slots_used = json.nullable(Json::parse_u32)?,
                "slots_total" => sample.slots_total = json.nullable(Json::parse_u32)?,
                "queue_depth" => sample.queue_depth = json.nullable(Json::parse_u32)?,
                "lanes" => sample.lanes = json.nullable(Json::parse_u32)?,
                _ => json.skip_value()?,
            }
            Ok(())
        })?;
        Ok(sample)
    }

    fn parse_hold(&mut self) -> Result<AutoHold, String> {
        let mut hold = AutoHold {
            since_unix: 0,
            until_unix: 0,
            load_per_core: 0.0,
        };
        self.parse_object(|json, key| {
            match key {
                "since_unix" => hold.since_unix = json.parse_u64()?,
                "until_unix" => hold.until_unix = json.parse_u64()?,
                "load_per_core" => hold.load_per_core = json.parse_f64()?,
                _ => json.skip_value()?,
            }
            Ok(())
        })?;
        Ok(hold)
    }
}

fn parse_state(text: &str) -> Result<MachineState, String> {
    let mut json = Json::new(text);
    let mut state = MachineState::default();
    json.parse_object(|json, key| {
        match key {
            "pause" => state.pause = json.parse_pause()?,
            "drain" => state.drain = json.parse_drain()?,
            "claims" => state.claims = json.parse_array(|json| json.parse_claim())?,
            "sample" => state.sample = json.nullable(Json::parse_sample)?,
            "hold" => state.hold = json.nullable(Json::parse_hold)?,
            _ => json.skip_value()?,
        }
        Ok(())
    })?;
    json.skip_ws();
    if json.pos != text.len() {
        return Err(format!("trailing data at byte {}", json.pos));
    }
    Ok(state)
}

//! The panel document's `fleet` section: recent landings and gate step times read from the tail of
//! their files, the lanes' READY heads no landing names, and the daemon's schedules. Nothing here
//! reads the clock, so an unchanged fleet gives an equal section.
//!
//! Source: none (new code).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{Local, NaiveDateTime, Timelike};
use frank_panel_wire::{
    FleetInfo, GateStepTime, Landing, LandingHour, LaneInfo, ReadyHead, ScheduleView,
};
use frank_types::LaneState;

/// The fewest hex digits that name a commit.
const SHA_MIN: usize = 7;
/// A full commit sha.
const SHA_FULL: usize = 40;

/// What the landings ledger's tail holds.
#[derive(Debug, Default)]
pub struct Landings {
    /// Newest first.
    rows: Vec<Landing>,
    /// Oldest first.
    hours: Vec<LandingHour>,
    /// Every commit a row names as landed.
    landed: Vec<String>,
}

/// What the gate step timings' tail holds.
#[derive(Debug, Default)]
pub struct Gates {
    /// Slowest median first.
    steps: Vec<GateStepTime>,
    p50_secs: Option<f32>,
}

/// The two parsed files as one tick takes them, and `panel.fleetRows`.
#[derive(Debug, Default)]
pub struct Files {
    landings: Arc<Landings>,
    gates: Arc<Gates>,
    rows: usize,
}

/// What [`section`] builds the section from.
#[derive(Debug, Default)]
pub struct Inputs {
    pub files: Files,
    pub schedules: Vec<ScheduleView>,
}

/// What a file was when it was last parsed.
#[derive(Debug, PartialEq)]
struct Stamp {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
    tail: u64,
}

#[derive(Debug, Default)]
struct Slot<T> {
    stamp: Option<Stamp>,
    parsed: Arc<T>,
}

impl<T: Default> Slot<T> {
    /// The parse of the last `tail` bytes of `path`, taken again only when the file's modification
    /// time or length moved. A missing or unreadable file parses as empty.
    fn read(&mut self, path: Option<&Path>, tail: u64, parse: fn(&str) -> T) -> Arc<T> {
        let stamp = path.and_then(|path| {
            let meta = std::fs::metadata(path).ok().filter(|meta| meta.is_file())?;
            Some(Stamp {
                path: path.to_owned(),
                modified: meta.modified().ok()?,
                len: meta.len(),
                tail,
            })
        });
        if stamp != self.stamp {
            let text = stamp
                .as_ref()
                .and_then(|stamp| match read_tail(&stamp.path, tail) {
                    Ok(text) => Some(text),
                    Err(error) => {
                        eprintln!("frank-daemon: fleet: {}: {error}", stamp.path.display());
                        None
                    }
                });
            // A failed read keeps no stamp, so the next tick tries again.
            self.stamp = stamp.filter(|_| text.is_some());
            self.parsed = Arc::new(text.map(|text| parse(&text)).unwrap_or_default());
        }
        Arc::clone(&self.parsed)
    }
}

/// The parsed files, kept between ticks.
#[derive(Debug, Default)]
pub struct Cache {
    landings: Slot<Landings>,
    gates: Slot<Gates>,
}

impl Cache {
    /// Reads what changed. It reads disk, so it runs on a blocking thread.
    pub(crate) fn read(
        &mut self,
        landings: Option<&Path>,
        gate_steps: &Path,
        tail: u64,
        rows: usize,
    ) -> Files {
        Files {
            landings: self.landings.read(landings, tail, parse_landings),
            gates: self.gates.read(Some(gate_steps), tail, parse_gates),
            rows,
        }
    }
}

/// The whole lines in the last `tail` bytes of `path`.
fn read_tail(path: &Path, tail: u64) -> io::Result<String> {
    if tail == 0 {
        return Ok(String::new());
    }
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    // One byte before the tail tells whether the tail starts on a line.
    let start = len.saturating_sub(tail).saturating_sub(1);
    let cut = len > tail;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(len - start).read_to_end(&mut bytes)?;
    let from = if cut {
        bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |at| at + 1)
    } else {
        0
    };
    Ok(String::from_utf8_lossy(&bytes[from..]).into_owned())
}

fn is_sha(word: &str) -> bool {
    (SHA_MIN..=SHA_FULL).contains(&word.len()) && word.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The full commit shas `text` names, in order. A batch's review cell names its merged heads this way.
fn full_shas(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| word.len() == SHA_FULL && is_sha(word))
        .map(str::to_owned)
        .collect()
}

/// The lane ids a landing's lane cell names, comma-joined for a batch; `-` names none.
fn lane_ids(cell: &str) -> Vec<String> {
    cell.split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty() && *id != "-")
        .map(str::to_owned)
        .collect()
}

/// The ledger's local `YYYY-MM-DDTHH:MM:SS` as epoch milliseconds, and the start of its hour.
fn local_times(text: &str) -> Option<(u64, u64)> {
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").ok()?;
    let at = naive.and_local_timezone(Local).earliest()?;
    let at_ms = u64::try_from(at.timestamp_millis()).ok()?;
    let into_hour = u64::from(naive.minute() * 60 + naive.second()) * 1000;
    Some((at_ms, at_ms.saturating_sub(into_hour)))
}

/// Rows of `gate.landingsFile`: time, unit, short sha, `<n>s`, kind, then the note and its columns.
fn parse_landings(text: &str) -> Landings {
    let mut parsed = Landings::default();
    let mut hours: BTreeMap<u64, u32> = BTreeMap::new();
    for line in text.lines() {
        let cells: Vec<&str> = line.split('\t').collect();
        let [time, unit, head, secs, kind, ..] = cells[..] else {
            continue;
        };
        let Some((at_ms, hour_ms)) = local_times(time) else {
            continue;
        };
        if !is_sha(head) {
            continue;
        }
        parsed.landed.push(head.to_owned());
        if let Some(gated) = cells.get(10).filter(|cell| is_sha(cell)) {
            parsed.landed.push((*gated).to_owned());
        }
        let heads = cells.get(6).map_or_else(Vec::new, |note| full_shas(note));
        parsed.landed.extend_from_slice(&heads);
        // A revert is listed but is not a landing of work.
        if kind != "revert" {
            *hours.entry(hour_ms).or_default() += 1;
        }
        parsed.rows.push(Landing {
            at_ms,
            unit: unit.to_owned(),
            head: head.to_owned(),
            secs: secs.strip_suffix('s').and_then(|secs| secs.parse().ok()),
            heads,
            lanes: cells.get(17).map_or_else(Vec::new, |cell| lane_ids(cell)),
        });
    }
    parsed.rows.reverse();
    parsed.rows.sort_by_key(|row| std::cmp::Reverse(row.at_ms));
    parsed.hours = hours
        .into_iter()
        .map(|(hour_ms, count)| LandingHour { hour_ms, count })
        .collect();
    parsed
}

/// The nearest-rank `percent` percentile of `sorted`, which is ascending and not empty.
fn percentile(sorted: &[f32], percent: usize) -> f32 {
    sorted[(sorted.len() * percent).div_ceil(100).saturating_sub(1)]
}

/// Rows of the gate step timings: run id, branch, sha, step, seconds, `PASS|FAIL|INFO`, local time.
fn parse_gates(text: &str) -> Gates {
    let mut steps: BTreeMap<&str, Vec<f32>> = BTreeMap::new();
    let mut runs: BTreeMap<&str, f32> = BTreeMap::new();
    for line in text.lines() {
        let cells: Vec<&str> = line.split('\t').collect();
        let [run, _, _, step, secs, status, _, ..] = cells[..] else {
            continue;
        };
        if !matches!(status, "PASS" | "FAIL" | "INFO") {
            continue;
        }
        let Some(secs) = secs
            .parse::<f32>()
            .ok()
            .filter(|secs| secs.is_finite() && *secs >= 0.0)
        else {
            continue;
        };
        steps.entry(step).or_default().push(secs);
        *runs.entry(run).or_default() += secs;
    }
    let mut steps: Vec<GateStepTime> = steps
        .into_iter()
        .filter_map(|(step, mut secs)| {
            secs.sort_by(f32::total_cmp);
            let p90_secs = percentile(&secs, 90);
            (p90_secs > 0.0).then(|| GateStepTime {
                step: step.to_owned(),
                runs: u32::try_from(secs.len()).unwrap_or(u32::MAX),
                p50_secs: percentile(&secs, 50),
                p90_secs,
            })
        })
        .collect();
    steps.sort_by(|a, b| b.p50_secs.total_cmp(&a.p50_secs));
    let mut totals: Vec<f32> = runs.into_values().collect();
    totals.sort_by(f32::total_cmp);
    Gates {
        steps,
        p50_secs: (!totals.is_empty()).then(|| percentile(&totals, 50)),
    }
}

/// The head a top-level completed lane reported `READY` that no landing names.
fn ready_head(lane: &LaneInfo, landed: &[String]) -> Option<ReadyHead> {
    if lane.state != LaneState::Completed {
        return None;
    }
    let rest = lane.report.as_deref()?.strip_prefix("READY ")?;
    let sha = rest
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .filter(|sha| is_sha(sha))?;
    let head = lane
        .head
        .as_deref()
        .filter(|head| head.starts_with(sha))
        .unwrap_or(sha);
    if landed
        .iter()
        .any(|done| done.starts_with(head) || head.starts_with(done.as_str()))
    {
        return None;
    }
    Some(ReadyHead {
        lane: lane.id.clone(),
        label: lane.label.clone(),
        branch: lane.branch.clone(),
        head: head.to_owned(),
        ready_ms: lane.settled_ms,
    })
}

/// The document's `fleet` section for `lanes`; `None` when everything in it is empty.
pub(super) fn section(inputs: Inputs, lanes: &[LaneInfo]) -> Option<FleetInfo> {
    let Inputs {
        files: Files {
            landings,
            gates,
            rows,
        },
        mut schedules,
    } = inputs;
    let ids: std::collections::HashSet<&str> = lanes.iter().map(|lane| lane.id.as_str()).collect();
    let mut ready_heads: Vec<ReadyHead> = lanes
        .iter()
        .filter(|lane| {
            lane.parent
                .as_deref()
                .is_none_or(|parent| !ids.contains(parent))
        })
        .filter_map(|lane| ready_head(lane, &landings.landed))
        .collect();
    ready_heads.sort_by_key(|head| std::cmp::Reverse(head.ready_ms));
    ready_heads.truncate(rows);
    schedules.truncate(rows);
    let newest_hours = landings.hours.len().saturating_sub(rows);
    let fleet = FleetInfo {
        landings: landings.rows.iter().take(rows).cloned().collect(),
        landings_per_hour: landings.hours[newest_hours..].to_vec(),
        gate_steps: gates.steps.iter().take(rows).cloned().collect(),
        gate_p50_secs: gates.p50_secs,
        ready_heads,
        schedules,
    };
    let empty = fleet.landings.is_empty()
        && fleet.landings_per_hour.is_empty()
        && fleet.gate_steps.is_empty()
        && fleet.gate_p50_secs.is_none()
        && fleet.ready_heads.is_empty()
        && fleet.schedules.is_empty();
    (!empty).then_some(fleet)
}

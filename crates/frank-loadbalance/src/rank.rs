//! Lane placement ranking: this machine and the peer machines, best first, with the reason each
//! ranks where it does. Moved from `frank-rpc`'s `PeerLoad` ranking and `auto_place`'s ordering.

use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// One machine considered for a lane.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneCandidate {
    pub machine: String,
    /// The machine's `[machines.<name>]` row priority, lower chosen first.
    pub priority: u32,
    /// Whether this is this daemon's own machine.
    pub local: bool,
    /// Why this machine cannot take a lane now, or `None` when it has room.
    pub hold: Option<String>,
    /// The balancer's hold reason while the machine is busy. It puts the machine behind the open
    /// ones and never refuses it.
    pub busy: Option<String>,
    /// Whether the machine answered its last load poll.
    pub answered: bool,
    pub lanes: Option<u32>,
    pub build_slots: Option<u32>,
    pub mem: Option<f64>,
    pub cpu: Option<f64>,
    /// The refusal reason while cooling down, or `None` when not draining.
    pub draining: Option<String>,
}

/// One ranked machine, why it ranks there, and whether placement tries it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Ranked {
    pub machine: String,
    pub why: String,
    #[serde(skip)]
    pub tried: bool,
}

/// Ranks this machine and the peers best first. Open peers (not draining, held or busy) come
/// answered first, by priority, then capacity (unknown last), then cpu, ties keeping input order,
/// then unanswered in input order; busy peers follow in the same order among themselves; draining
/// and held peers come together after them with `tried=false`. This machine goes first when it has
/// no hold, is not busy and its priority is at or below the first open peer's. Otherwise an open
/// one goes ahead of any busy peer, and else last. Busy only reorders: refusing every busy peer
/// would pile all lanes on this machine, the last one left to try.
pub fn rank_lanes(local: Option<LaneCandidate>, peers: Vec<LaneCandidate>) -> Vec<Ranked> {
    let peer_count = peers.len();
    let (active, draining): (Vec<_>, Vec<_>) = peers
        .into_iter()
        .partition(|peer| peer.draining.is_none() && peer.hold.is_none());
    let (busy, open): (Vec<_>, Vec<_>) = active.into_iter().partition(|peer| peer.busy.is_some());
    let open_count = open.len();
    let has_busy = !busy.is_empty();
    let mut ordered: Vec<(LaneCandidate, bool)> =
        Vec::with_capacity(peer_count + usize::from(local.is_some()));
    ordered.extend(by_load(open).map(|peer| (peer, true)));
    let first_peer_priority = ordered.first().map(|(peer, _)| peer.priority);
    ordered.extend(by_load(busy).map(|peer| (peer, true)));
    ordered.extend(draining.into_iter().map(|peer| (peer, false)));

    let local_open = local
        .as_ref()
        .is_some_and(|candidate| candidate.hold.is_none() && candidate.busy.is_none());
    let local_first = local_open
        && local.as_ref().is_some_and(|candidate| {
            first_peer_priority.is_none_or(|priority| candidate.priority <= priority)
        });
    let local_at = if local_first {
        0
    } else if local_open && has_busy {
        open_count
    } else {
        ordered.len()
    };
    if let Some(candidate) = local {
        let tried = candidate.draining.is_none();
        ordered.insert(local_at, (candidate, tried));
    }
    ordered
        .into_iter()
        .map(|(candidate, tried)| into_ranked(candidate, tried))
        .collect()
}

/// Answered peers by priority, then capacity, then cpu; then the unanswered ones.
fn by_load(peers: Vec<LaneCandidate>) -> impl Iterator<Item = LaneCandidate> {
    let (mut answered, unanswered): (Vec<_>, Vec<_>) =
        peers.into_iter().partition(|peer| peer.answered);
    answered.sort_by(|a, b| {
        let (capacity_a, cpu_a) = rank_key(a);
        let (capacity_b, cpu_b) = rank_key(b);
        a.priority
            .cmp(&b.priority)
            .then(capacity_a.total_cmp(&capacity_b))
            .then(cpu_a.total_cmp(&cpu_b))
    });
    answered.into_iter().chain(unanswered)
}

fn into_ranked(candidate: LaneCandidate, tried: bool) -> Ranked {
    let why = why(&candidate);
    Ranked {
        machine: candidate.machine,
        why,
        tried,
    }
}

/// The ranking key's two numeric fields, unknown values after every known one.
fn rank_key(candidate: &LaneCandidate) -> (f64, f64) {
    (
        capacity(candidate).unwrap_or(f64::INFINITY),
        candidate.cpu.unwrap_or(f64::INFINITY),
    )
}

/// The machine's capacity: running lanes, plus busy build slots, plus the share of RAM in use.
/// An absent lane or slot count adds nothing; `None` when the RAM share is unknown.
fn capacity(candidate: &LaneCandidate) -> Option<f64> {
    let mem = candidate.mem?;
    Some(
        f64::from(candidate.lanes.unwrap_or(0))
            + f64::from(candidate.build_slots.unwrap_or(0))
            + mem,
    )
}

/// The candidate's reason, keeping the placement reason's `capacity N.NN` or `capacity unknown`
/// wording, with any draining or hold reason and then any busy reason after it.
fn why(candidate: &LaneCandidate) -> String {
    let capacity = capacity(candidate).map_or_else(
        || "capacity unknown".to_owned(),
        |capacity| format!("capacity {capacity:.2}"),
    );
    let refusal = candidate.draining.as_deref().or(candidate.hold.as_deref());
    refusal
        .into_iter()
        .chain(candidate.busy.as_deref())
        .fold(capacity, |why, note| format!("{why}; {note}"))
}

/// Commands whose recorded durations are comparable for build pool placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildKind {
    Dist,
    CheckFull,
    CheckPart,
    Build,
}

pub fn build_kind(cmd_line: &str) -> Option<BuildKind> {
    let mut words = cmd_line.split_whitespace();
    words.find(|word| word.rsplit('/').next() == Some("cargo"))?;
    let command = words.next()?;
    let mut package = false;
    let mut workspace = false;
    let mut profile = false;
    for arg in words {
        if command == "build" && (arg == "--profile=dist" || (profile && arg == "dist")) {
            return Some(BuildKind::Dist);
        }
        profile = arg == "--profile";
        workspace |= arg == "--workspace";
        package |= arg.starts_with("-p") || arg == "--package" || arg.starts_with("--package=");
    }
    match command {
        "build" => Some(BuildKind::Build),
        "check" if package && !workspace => Some(BuildKind::CheckPart),
        "check" => Some(BuildKind::CheckFull),
        _ => None,
    }
}

/// Median seconds held and waiting by machine and rounded concurrency.
pub struct BuildHistory {
    buckets: BTreeMap<String, BTreeMap<u32, (f64, f64)>>,
}

struct BuildRow<'a> {
    holder: &'a str,
    tree: &'a str,
    cmd: &'a str,
    end: f64,
    held: f64,
    wait: f64,
}

impl BuildRow<'_> {
    fn start(&self) -> f64 {
        self.end - self.held
    }
}

impl BuildHistory {
    pub fn load(path: &Path, machines: &[&str], kind: BuildKind) -> Option<Self> {
        let bytes = std::fs::read(path).ok()?;
        let text = String::from_utf8_lossy(&bytes);
        let mut rows: BTreeMap<&str, Vec<BuildRow<'_>>> = BTreeMap::new();
        for line in text.lines() {
            if let Some((machine, row)) = build_row(line, machines) {
                rows.entry(machine).or_default().push(row);
            }
        }
        let mut buckets = BTreeMap::new();
        for (machine, mut rows) in rows {
            // Keep the first build on a holder's target, not warm repeats. Ties keep file order.
            rows.sort_by(|a, b| a.end.total_cmp(&b.end));
            let mut seen = BTreeSet::new();
            rows.retain(|row| row.tree == "-" || seen.insert((row.holder, row.tree, row.cmd)));
            let samples = concurrency_samples(&rows, kind);
            if !samples.is_empty() {
                let medians = samples
                    .into_iter()
                    .map(|(c, (held, wait))| (c, (median(held), median(wait))))
                    .collect();
                buckets.insert(machine.to_owned(), medians);
            }
        }
        (!buckets.is_empty()).then_some(Self { buckets })
    }

    /// BTreeMap iteration breaks equal distances in favor of lower concurrency.
    pub fn expected_finish(&self, machine: &str, busy: u32, slots: u32) -> Option<f64> {
        let target = busy.saturating_add(1).min(slots.max(1)).max(1);
        let (_, (held, wait)) = self
            .buckets
            .get(machine)?
            .iter()
            .min_by_key(|(c, _)| c.abs_diff(target))?;
        Some(held + wait)
    }
}

fn build_row<'a>(line: &'a str, machines: &[&str]) -> Option<(&'a str, BuildRow<'a>)> {
    let mut fields = line.splitn(14, '\t');
    let ts = fields.next()?;
    let holder = fields.next()?;
    if fields.nth(1)? != "0" {
        return None;
    }
    let held: f64 = fields.next()?.parse().ok()?;
    let wait: f64 = fields.next()?.parse().ok()?;
    let machine = fields.nth(2)?;
    if !machines.contains(&machine)
        || !held.is_finite()
        || held <= 0.0
        || !wait.is_finite()
        || wait < 0.0
    {
        return None;
    }
    let end = ts.parse::<f64>().ok().or_else(|| local_seconds(ts).map(|s| s as f64))?;
    if !end.is_finite() {
        return None;
    }
    let cmd = fields.nth(3)?;
    let tree = fields.next()?;
    Some((
        machine,
        BuildRow {
            holder,
            tree,
            cmd,
            end,
            held,
            wait,
        },
    ))
}

/// Naive local time: only differences between timestamps matter for overlap.
fn local_seconds(ts: &str) -> Option<i64> {
    let (date, time) = ts.split_once('T')?;
    let mut date = date.split('-');
    let mut time = time.split(':');
    let number = |s: &str, width: usize| {
        (s.len() == width && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<i64>().ok())?
    };
    let year = number(date.next()?, 4)?;
    let month = number(date.next()?, 2)?;
    let day = number(date.next()?, 2)?;
    let hour = number(time.next()?, 2)?;
    let minute = number(time.next()?, 2)?;
    let second = number(time.next()?, 2)?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let feb = 28 + i64::from(leap);
    let months = [31, feb, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let month = usize::try_from(month - 1).ok()?;
    if date.next().is_some()
        || time.next().is_some()
        || day == 0
        || day > *months.get(month)?
        || hour >= 24
        || minute >= 60
        || second >= 60
    {
        return None;
    }
    let before_year = |y: i64| {
        let y = y - 1;
        365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400)
    };
    let days = before_year(year) - before_year(1970) + months[..month].iter().sum::<i64>() + day - 1;
    Some(((days * 24 + hour) * 60 + minute) * 60 + second)
}

fn concurrency_samples(rows: &[BuildRow<'_>], kind: BuildKind) -> BTreeMap<u32, (Vec<f64>, Vec<f64>)> {
    // Every successful command counts as load, even when its duration isn't comparable.
    let mut events: Vec<_> = rows
        .iter()
        .flat_map(|row| [(row.start(), 1.0), (row.end, -1.0)])
        .collect();
    events.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    // Replace each delta with cumulative busy seconds. Coincident events share a prefix.
    let Some(&(mut previous, _)) = events.first() else {
        return BTreeMap::new();
    };
    let mut active = 0.0;
    let mut integral = 0.0;
    for (time, delta) in &mut events {
        integral += active * (*time - previous);
        active += *delta;
        previous = *time;
        *delta = integral;
    }
    let prefix = |time| {
        events
            .binary_search_by(|event| event.0.total_cmp(&time))
            .ok()
            .map(|index| events[index].1)
    };
    let mut samples: BTreeMap<u32, (Vec<f64>, Vec<f64>)> = BTreeMap::new();
    for row in rows.iter().filter(|row| build_kind(row.cmd) == Some(kind)) {
        let (Some(end), Some(start)) = (prefix(row.end), prefix(row.start())) else {
            continue;
        };
        let average = (end - start) / row.held;
        let (held, wait) = samples.entry((average.round() as u32).max(1)).or_default();
        held.push(row.held);
        wait.push(row.wait);
    }
    samples
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_unstable_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[middle - 1] + values[middle]) / 2.0
    } else {
        values[middle]
    }
}

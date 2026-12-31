//! Stage model for the Units board. Pure: no IO. `derive` gives each unit one Stage by the
//! first matching rule below. Renderers call `Stage::kind`, `Stage::detail` and `info` only.

use std::time::SystemTime;

use chrono::{DateTime, Local, NaiveDate};

use super::units_source::{GateReceipt, SlotWait, StageInputs, UnitRow, bare_id};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stage {
    Queued,
    Running,
    Waiting { what: String, secs: u64 },
    /// A board task still pending, with no claimant: it waits on a claim.
    Unclaimed,
    Gating { host: String, secs: u64 },
    Framing,
    Reviewing,
    Ready,
    Landing { batch: String },
    Landed { sha: String },
    Blocked { reason: String },
    Dropped,
}

/// One kind per Stage variant, without payload. Discriminants index `STAGE_TABLE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageKind {
    Queued,
    Running,
    Waiting,
    Unclaimed,
    Gating,
    Framing,
    Reviewing,
    Ready,
    Landing,
    Landed,
    Blocked,
    Dropped,
}

impl Stage {
    pub fn kind(&self) -> StageKind {
        match self {
            Stage::Queued => StageKind::Queued,
            Stage::Running => StageKind::Running,
            Stage::Waiting { .. } => StageKind::Waiting,
            Stage::Unclaimed => StageKind::Unclaimed,
            Stage::Gating { .. } => StageKind::Gating,
            Stage::Framing => StageKind::Framing,
            Stage::Reviewing => StageKind::Reviewing,
            Stage::Ready => StageKind::Ready,
            Stage::Landing { .. } => StageKind::Landing,
            Stage::Landed { .. } => StageKind::Landed,
            Stage::Blocked { .. } => StageKind::Blocked,
            Stage::Dropped => StageKind::Dropped,
        }
    }

    /// The payload shown after the label: the wait's kind and length, the gate host and its run length,
    /// batch, landed sha or blocked reason.
    pub fn detail(&self) -> Option<String> {
        match self {
            Stage::Waiting { what, secs } => Some(format!("{what} {}", wait_text(*secs))),
            Stage::Gating { host, secs } => Some(format!("{host} {}", wait_text(*secs))),
            Stage::Landing { batch } => Some(batch.clone()),
            Stage::Landed { sha } => Some(sha.clone()),
            Stage::Blocked { reason } => Some(reason.clone()),
            Stage::Queued
            | Stage::Running
            | Stage::Framing
            | Stage::Reviewing
            | Stage::Ready
            | Stage::Unclaimed
            | Stage::Dropped => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Landing,
    ReadyToBatch,
    InProgress,
    Waiting,
    Blocked,
    LandedToday,
}

pub struct StageInfo {
    pub label: &'static str,
    pub section: Section,
}

/// The only place stage labels and colours live. Indexed by `StageKind` discriminant.
/// `Dropped` is never rendered (derive omits it); its row exists to keep the table total.
pub const STAGE_TABLE: [StageInfo; 12] = [
    StageInfo { label: "queued", section: Section::InProgress },
    StageInfo { label: "running", section: Section::InProgress },
    StageInfo { label: "waiting", section: Section::Waiting },
    StageInfo { label: "unclaimed", section: Section::Waiting },
    StageInfo { label: "gating", section: Section::InProgress },
    StageInfo { label: "framing", section: Section::InProgress },
    StageInfo { label: "reviewing", section: Section::InProgress },
    StageInfo { label: "ready", section: Section::ReadyToBatch },
    StageInfo { label: "landing", section: Section::Landing },
    StageInfo { label: "landed", section: Section::LandedToday },
    StageInfo { label: "blocked", section: Section::Blocked },
    StageInfo { label: "dropped", section: Section::Blocked },
];

pub fn info(kind: StageKind) -> &'static StageInfo {
    &STAGE_TABLE[kind as usize]
}

/// Pipeline order of the Units tab sections.
pub const SECTIONS: &[(Section, &str)] = &[
    (Section::ReadyToBatch, "Ready to batch"),
    (Section::InProgress, "In progress"),
    (Section::Waiting, "Waiting"),
    (Section::Blocked, "Blocked"),
    (Section::LandedToday, "Landed today"),
    (Section::Landing, "Landing now"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitStatus {
    pub unit: String,
    pub stage: Stage,
    pub head: Option<String>,
    /// Display text for the latest gate receipt of the head, built here.
    pub gate: Option<String>,
    /// Start of the stage, where the store records one.
    pub since: Option<SystemTime>,
    /// The lane that claimed the unit, where the feed names one.
    pub lane: Option<String>,
}

/// A wait's length as the daemon's Queue tab writes it (frank-daemon `feed.rs`): `41s`, `2m10s`, `1h05m`.
fn wait_text(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// One `UnitStatus` per unit that is not omitted. Pure: all facts come from `inputs`.
pub fn derive(inputs: &StageInputs, now: SystemTime) -> Vec<UnitStatus> {
    let today = local_day(now);
    inputs
        .units
        .iter()
        .filter_map(|u| derive_one(u, inputs, today))
        .filter(|s| s.stage.kind() != StageKind::Dropped)
        .collect()
}

fn local_day(t: SystemTime) -> NaiveDate {
    DateTime::<Local>::from(t).date_naive()
}

fn derive_one(u: &UnitRow, inp: &StageInputs, today: NaiveDate) -> Option<UnitStatus> {
    let head = u.head.as_deref();
    let receipts: Vec<&GateReceipt> = inp
        .gate_receipts
        .iter()
        .filter(|r| Some(r.sha.as_str()) == head)
        .collect();
    let gate = gate_text(&receipts);
    let status = |stage: Stage, since: Option<SystemTime>| {
        Some(UnitStatus {
            unit: u.unit.clone(),
            stage,
            head: u.head.clone(),
            gate: gate.clone(),
            since,
            lane: u.lane.clone(),
        })
    };

    if let Some(h) = head {
        // a. Landing: a landing attempt for this head, started today, with no land_end.
        if let Some(a) = inp.land_attempts.iter().find(|a| {
            a.sha == h && a.ended.is_none() && a.started.is_some_and(|s| local_day(s) == today)
        }) {
            return status(Stage::Landing { batch: a.batch.clone() }, a.started);
        }
        // b. Landed: a successful land_end for this head on the local day of `now`.
        if let Some(a) = inp.land_attempts.iter().find(|a| {
            a.sha == h && a.exit == Some(0) && a.ended.is_some_and(|e| local_day(e) == today)
        }) {
            return status(Stage::Landed { sha: h.to_owned() }, a.ended);
        }
    }
    // Landed units: the land tag `land/<unit>` says when the auto-lander landed the unit. No tag
    // today, no row: units.tsv records no landing day.
    if u.status == "landed" {
        return inp
            .landed_tags
            .get(bare_id(&u.unit))
            .or_else(|| u.unit.split(' ').nth(1).and_then(|title_id| inp.landed_tags.get(title_id)))
            .filter(|(_, at)| local_day(*at) == today)
            .and_then(|(sha, at)| status(Stage::Landed { sha: sha.clone() }, Some(*at)));
    }
    // c. Dropped (omitted by `derive`). `absorbed` is folded into another unit; nearest stage.
    if u.status == "dropped" || u.status == "absorbed" {
        return status(Stage::Dropped, None);
    }
    // d. Blocked: the latest inbox row for the unit says blocked, else units.tsv says failed.
    if let Some(reason) = inp.blocked.get(&u.unit) {
        return status(Stage::Blocked { reason: reason.clone() }, None);
    }
    if u.status == "failed" {
        return status(Stage::Blocked { reason: "units.tsv state failed".to_owned() }, None);
    }
    // i. Waiting: a live build-slot or gate wait for this unit. Before Gating, so never In progress.
    // It runs before the head-less return: a queued or running board row has no head to wait on.
    if let Some(w) = inp.live_waits.iter().find(|w| waits_on_unit(w, &u.unit)) {
        let what = if w.gate { "gate" } else { "slot" };
        return status(Stage::Waiting { what: what.to_owned(), secs: w.secs }, None);
    }
    // i2. Gating: a gate run holds a build slot for this unit (live_gate_runs). Only a live hold gates;
    // a receipt with no exit line never does.
    if let Some(w) = inp.live_gates.iter().find(|w| waits_on_unit(w, &u.unit)) {
        return status(Stage::Gating { host: "local".to_owned(), secs: w.secs }, None);
    }
    let Some(h) = head else {
        let stage = match u.status.as_str() {
            "running" => Stage::Running,
            "pending" => Stage::Unclaimed,
            _ => Stage::Queued,
        };
        return status(stage, None);
    };
    let gate_passed = receipts.iter().any(|r| r.exit == Some(0));
    // A frame record is required only for a UI head (frank-land.sh live_frame_check).
    let frame_ok = !inp.ui_heads.contains(h) || inp.frame_heads.contains(&(u.unit.clone(), h.to_owned()));
    // f. Ready: CLEAN review on this head, gate 0 on this head, frame when UI, clean tree.
    if inp.clean_review.contains(h) && gate_passed && frame_ok && inp.clean_trees.contains(&u.unit) {
        return status(Stage::Ready, None);
    }
    // h. Framing: gate 0 on this head, frame record missing.
    if gate_passed && !frame_ok {
        return status(Stage::Framing, None);
    }
    // k. Running: units.tsv state running. The remaining states follow the store's state.
    match u.status.as_str() {
        "running" => status(Stage::Running, None),
        "needs-verify" => status(Stage::Reviewing, None),
        _ => status(Stage::Queued, None),
    }
}

/// A wait holds for `unit` when its holder is the unit, or the gate of it (`gate-<unit>`, or a
/// gate-run name `gate-<unit>-...`, or a Frank unit's `gate-fix-<unit>...`), or a holder `<unit>-...`.
/// A board row is `<task id> <title>`, and a Frank unit's build-slot holder carries the unit id its title starts
/// with, so the wait matches the task id or the title's first word.
fn waits_on_unit(w: &SlotWait, unit: &str) -> bool {
    unit.split(' ').filter(|name| !name.is_empty()).take(2).any(|name| waits_on(w, name))
}

fn waits_on(w: &SlotWait, unit: &str) -> bool {
    if w.holder == unit {
        return true;
    }
    // tools/land-branch.sh names its holder `gate-<branch>`, and a Frank unit's branch is `fix/<unit>`, so a
    // Frank unit's gate is `gate-fix-<unit>...`.
    let (branch, gate_rest) = match w.holder.strip_prefix("gate-") {
        Some(rest) => (rest.strip_prefix("fix-").unwrap_or(rest), Some(rest)),
        None => (w.holder.as_str(), None),
    };
    if gate_rest == Some(unit) || (gate_rest.is_some() && branch == unit) {
        return true;
    }
    // The prefix form needs a digit in the unit id (`i804`, `hv2-i749`), so a title word such as `fix`
    // cannot match a holder that merely begins `fix-`.
    unit.bytes().any(|b| b.is_ascii_digit()) && branch.starts_with(&format!("{unit}-"))
}

fn gate_text(receipts: &[&GateReceipt]) -> Option<String> {
    let latest = receipts.iter().max_by_key(|r| r.started)?;
    Some(match (latest.exit, latest.queue_secs) {
        (Some(code), _) => format!("{} exit {}", latest.host, code),
        (None, Some(q)) => format!("{} running, queued {}s", latest.host, q),
        (None, None) => format!("{} running", latest.host),
    })
}


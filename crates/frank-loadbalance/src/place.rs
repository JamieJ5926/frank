//! The placement decision: the route machine of a routable command, or with one set of figures
//! the pure port of `tools/build-slot.sh`'s placement and `placement_line`.
//!
//! Port note: the bash free-slot branch says a free slot on the darwin second machine
//! `takes the claim outright`, and its guard defaults with `${alt_slots:-0}`. This module makes
//! the decision only: no ssh, no probe, and no drain state.

use crate::rank::BuildHistory;
use std::cmp::Ordering;

/// The darwin second machine `routeDarwin` offers (`alt_host`, `ab`, `alt_slots`, `alt_load` and
/// `alt_avail_kb` in `build-slot.sh`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AltCandidate {
    /// The alt machine's host name; `alt_host`.
    pub host: String,
    /// Live claims on the alt machine; `ab`.
    pub busy: u64,
    /// The alt machine's job slots; `alt_slots`.
    pub slots: u64,
    /// The alt machine's load per core; `alt_load`.
    pub load: String,
    /// The alt machine's free memory in kB; `alt_avail_kb`.
    pub avail_kb: u64,
}

/// Every figure the figures placement and `placement_line` read, typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceInput {
    /// The holder name; `holder`.
    pub holder: String,
    /// The route machine's host name; `route_host`.
    pub route_host: String,
    /// Live claims on the route machine; `rb`.
    pub route_busy: u64,
    /// Job slots on the route machine; `route_slots`.
    pub route_slots: u64,
    /// Route load per core; `route_load`.
    pub route_load: String,
    /// Route free memory in kB; `route_avail_kb`.
    pub route_avail_kb: u64,
    /// The route load bash puts in the alt skip's `route=`; `cur_l` there, which is `route_load`
    /// because the skip is only built while the route stands.
    pub route_cur_load: String,
    /// The darwin second machine, when `alt_host` is set.
    pub alt: Option<AltCandidate>,
    /// Whether this Mac is a placement candidate; `mac_ok = 1`.
    pub mac_ok: bool,
    /// Live local claims on this Mac; `mb`.
    pub mac_busy: u64,
    /// Job slots on this Mac; `slots`.
    pub mac_slots: u64,
    /// This Mac's load per core; `mac_load`.
    pub mac_load: String,
    /// This Mac's free memory in kB; `mac_avail_kb`.
    pub mac_avail_kb: u64,
    /// The Mac gate's skip text carried in by the figure caller; empty means the gate passed,
    /// non-empty stops the Mac step and is reported as `mac_skip`.
    pub mac_gate_skip: String,
    /// `BUILD_REMOTE_OVERFLOW_LOAD_PER_CORE`; empty reads as `0`.
    pub overflow_load_per_core: String,
}

/// The placement decision and its message, one field per printed `key=value` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceOutput {
    /// The winning host name, or `this-mac`.
    pub placed: String,
    /// Whether the darwin free-slot branch took the claim; `alt_free_win`.
    pub alt_free_win: bool,
    /// The alt skip reason, empty when unset; `alt_skip`.
    pub alt_skip: String,
    /// The Mac gate's skip text when the gate stopped the Mac step, else empty; `mac_skip`.
    pub mac_skip: String,
    /// `placement_line`'s rendered comparison; `place_line`.
    pub place_line: String,
}

/// The route machine `build.remote` resolves to for the job's target, and whether the setting
/// turns remote builds on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteFacts {
    /// The route machine's name: `build.remote.route(target)` picks it.
    pub machine: String,
    /// Its ssh destination; absent when no `[machines.<name>]` row answers the name.
    pub host: Option<String>,
    /// The route's platform: `darwin` or `linux`.
    pub platform: String,
    /// The `build.remote.enabled` setting; off wins over any machine row.
    pub enabled: bool,
}

/// One placement question: the routing fields every mode reads, the `route` facts the CLI
/// loaded from settings, and the figures when the caller asked for figures mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceRequest {
    /// The job's command key, as build-slot.sh sets it (`cargo_build`, `cargo_run`, ...).
    pub cmd: String,
    /// The full cargo command line passed to `--cmd`; empty or a bare command key gives no build kind.
    pub cmd_line: String,
    /// The cargo target triple from `--target`, when the job names one.
    pub target: Option<String>,
    /// The holder name from `--holder`, absent when not given; figures mode's [`PlaceInput`]
    /// carries its own copy.
    pub holder: Option<String>,
    /// The `BUILD_REMOTE` environment value: `Some(false)` keeps one command on this Mac.
    pub build_remote: Option<bool>,
    /// The route machine `build.remote` resolves to for `target`.
    pub route: RouteFacts,
    /// The figures to place with; `None` is route mode.
    pub figures: Option<PlaceInput>,
}

/// The machine that takes the job, why it takes it, and the figures report in figures mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// The winning machine: the route machine, an alt host, or `this-mac`.
    pub machine: String,
    /// Why that machine takes the job: `route`, `class-not-routable`, `env-BUILD-REMOTE-0`,
    /// `remote-off-in-settings`, `no-build-remote-machine`, `least-loaded` or `darwin-free-slot`.
    pub why: String,
    /// The figures report (`placed`, `alt_free_win`, `alt_skip`, `mac_skip`, `place_line`), present
    /// only in figures mode.
    pub row: Option<PlaceOutput>,
}

/// What one ssh probe of a build pool machine answered.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PoolProbe {
    /// No answer.
    Unreachable,
    /// The machine holds a live pause that stops builds.
    Paused,
    /// The machine answered; a figure its answer did not carry is `None`.
    Answered {
        load_per_core: Option<f64>,
        avail_kb: Option<u64>,
    },
}

/// One build pool machine to rank; the order of the pool is list order.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolMachine {
    pub name: String,
    /// Live claims on it.
    pub busy: u32,
    /// Its build slots, when known.
    pub slots: Option<u32>,
    pub probe: PoolProbe,
    /// The `why` memory admission would refuse this command with there; `None` if it would
    /// admit or has no figures.
    pub refused: Option<&'static str>,
}

/// The machine [`rank_pool`] picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolPick {
    /// Its position in the ranked slice.
    pub index: usize,
    /// It has a free slot and is not over the load limit.
    pub room: bool,
    /// `route:` and every machine's figures in list order, with no spaces.
    pub why: String,
}

/// Picks the build pool machine expected to finish first; `None` for an empty pool. `max_load`
/// is the load per core above which a machine has no room (`None` or 0: no limit).
///
/// Every answering machine memory admission refuses ranks after every answering machine it does
/// not, and before the paused and unreachable ones. Compare finish times only if every admitted
/// machine has history. Otherwise and on ties, best tier first: free slots with every figure
/// known; free slots with a figure unknown; full,
/// over the limit or slot count unknown; paused; unreachable. With room: most free slots, then
/// lowest load, then most memory. Without: lowest load, then most memory. Ties take list order.
/// The caller supplies loaded build `history`.
pub fn rank_pool(
    machines: &[PoolMachine],
    max_load: Option<f64>,
    history: Option<&BuildHistory>,
) -> Option<PoolPick> {
    let max_load = max_load.filter(|limit| *limit > 0.0);
    let mut keys: Vec<_> = machines
        .iter()
        .map(|machine| pool_key(machine, max_load))
        .collect();
    let mut use_est = false;
    if let Some(hist) = history {
        let admitted: Vec<_> = keys
            .iter()
            .enumerate()
            .filter_map(|(i, key)| (key.class == 0).then_some(i))
            .collect();
        if admitted.len() >= 2 {
            use_est = true;
            for i in admitted {
                let machine = &machines[i];
                keys[i].finish = hist.expected_finish(
                    &machine.name,
                    machine.busy,
                    machine.slots.unwrap_or(0),
                );
                use_est &= keys[i].finish.is_some();
            }
        }
    }
    let (index, best) = keys.iter().enumerate().min_by(|(_, a), (_, b)| {
        a.class
            .cmp(&b.class)
            .then((b.tier <= 1).cmp(&(a.tier <= 1)))
            .then_with(|| match (use_est, a.finish, b.finish) {
                (true, Some(a), Some(b)) => a.total_cmp(&b),
                _ => Ordering::Equal,
            })
            .then(a.tier.cmp(&b.tier))
            .then(b.free.cmp(&a.free))
            .then(a.load.total_cmp(&b.load))
            .then(b.avail_kb.cmp(&a.avail_kb))
    })?;
    let rows: Vec<String> = machines.iter().map(pool_row).collect();
    Some(PoolPick {
        index,
        room: best.tier <= 1,
        why: format!("route:{}", rows.join(";")),
    })
}

/// What one pool machine is ordered by; a figure its tier ignores holds the same value for every
/// machine in that tier.
struct PoolKey {
    /// 0 answered and admitted, 1 answered and refused, 2 paused or unreachable.
    class: u8,
    /// Estimated seconds to finish, populated only for admitted machines.
    finish: Option<f64>,
    tier: u8,
    free: u32,
    /// Unknown is infinite, so it sorts last.
    load: f64,
    /// Unknown is `None`, so it sorts last.
    avail_kb: Option<u64>,
}

fn pool_key(machine: &PoolMachine, max_load: Option<f64>) -> PoolKey {
    let without_figures = |tier| PoolKey {
        class: 2,
        finish: None,
        tier,
        free: 0,
        load: f64::INFINITY,
        avail_kb: None,
    };
    match machine.probe {
        PoolProbe::Unreachable => without_figures(4),
        PoolProbe::Paused => without_figures(3),
        PoolProbe::Answered {
            load_per_core,
            avail_kb,
        } => {
            let free = machine.slots.map(|slots| slots.saturating_sub(machine.busy));
            let over = matches!((load_per_core, max_load), (Some(load), Some(max)) if load > max);
            let (tier, free) = match free {
                Some(free) if free > 0 && !over => {
                    let known = load_per_core.is_some() && avail_kb.is_some();
                    (u8::from(!known), free)
                }
                _ => (2, 0),
            };
            PoolKey {
                class: u8::from(machine.refused.is_some()),
                finish: None,
                tier,
                free,
                load: load_per_core.unwrap_or(f64::INFINITY),
                avail_kb,
            }
        }
    }
}

/// One machine's part of [`PoolPick::why`].
fn pool_row(machine: &PoolMachine) -> String {
    let name = &machine.name;
    match machine.probe {
        PoolProbe::Unreachable => format!("{name}[unreachable]"),
        PoolProbe::Paused => format!("{name}[paused]"),
        PoolProbe::Answered {
            load_per_core,
            avail_kb,
        } => {
            let unknown = || "?".to_owned();
            let free = machine
                .slots
                .map_or_else(unknown, |slots| slots.saturating_sub(machine.busy).to_string());
            let slots = machine.slots.map_or_else(unknown, |slots| slots.to_string());
            let load = load_per_core.map_or_else(unknown, |load| format!("{load:.2}"));
            let mem = avail_kb.map_or_else(unknown, |kb| format!("{}G", kb / 1_048_576));
            let refused = machine
                .refused
                .map_or_else(String::new, |why| format!(",refused={why}"));
            format!("{name}[free={free}/{slots},load={load},mem={mem}{refused}]")
        }
    }
}

/// The commands build-slot.sh routes to the remote machine; every other command stays here.
const ROUTABLE_CMDS: &[&str] = &[
    "cargo_build",
    "cargo_check",
    "cargo_clippy",
    "cargo_test",
    "cargo_nextest",
    "cargo_run",
    "cargo_metadata",
];

/// Places one job: with figures, the figures decision; without, the route of `build.remote` for
/// the request's target. Pure; the CLI reads the settings and probes nothing.
pub fn place(request: &PlaceRequest) -> Placement {
    if let Some(figures) = &request.figures {
        return place_figures(figures);
    }
    let local = |why: &str| Placement {
        machine: "this-mac".to_owned(),
        why: why.to_owned(),
        row: None,
    };
    if !ROUTABLE_CMDS.contains(&request.cmd.as_str()) {
        return local("class-not-routable");
    }
    if request.build_remote == Some(false) {
        return local("env-BUILD-REMOTE-0");
    }
    if !request.route.enabled {
        return local("remote-off-in-settings");
    }
    if request.route.host.is_none() || request.route.machine.is_empty() {
        return local("no-build-remote-machine");
    }
    Placement {
        machine: request.route.machine.clone(),
        why: "route".to_owned(),
        row: None,
    }
}

/// Places a job from its figures and names the reason: the route host keeps it, a free slot on the
/// darwin second machine takes it outright, else the least loaded candidate won it.
fn place_figures(figures: &PlaceInput) -> Placement {
    let out = pick(figures);
    let why = if out.alt_free_win {
        "darwin-free-slot"
    } else if out.placed == figures.route_host {
        "route"
    } else {
        "least-loaded"
    };
    Placement {
        machine: out.placed.clone(),
        why: why.to_owned(),
        row: Some(out),
    }
}

/// Picks the placement for one set of figures and renders its `placement_line` comparison.
fn pick(input: &PlaceInput) -> PlaceOutput {
    let alt = alt_candidate(input);
    let mut out = PlaceOutput {
        placed: input.route_host.clone(),
        alt_free_win: false,
        alt_skip: String::new(),
        mac_skip: String::new(),
        place_line: placement_line(input, alt),
    };
    // The route keeps the claim while it has a free slot, whatever any load per core reads.
    if input.route_busy < input.route_slots {
        return out;
    }
    // A free slot on the darwin second machine takes the claim outright, before anything else is weighed.
    if let Some(candidate) = alt.filter(|candidate| alt_free_slot_wins(input, candidate)) {
        out.placed = candidate.host.clone();
        out.alt_free_win = true;
        return out;
    }
    let mut cur_load = input.route_load.as_str();
    let mut cur_avail = input.route_avail_kb;
    let mut on_route = true;
    if let Some(candidate) = alt
        && headroom_better(&candidate.load, candidate.avail_kb, cur_load, cur_avail)
    {
        out.placed = candidate.host.clone();
        cur_load = &candidate.load;
        cur_avail = candidate.avail_kb;
        on_route = false;
    }
    if on_route
        && let Some(candidate) = alt
        && overflow_high(&input.route_load, &input.overflow_load_per_core)
    {
        out.alt_skip = alt_skip_text(candidate, &input.route_cur_load);
    }
    // #509: a land-* holder never books a local compile on this Mac.
    if input.holder.starts_with("land-") {
        return out;
    }
    if input.mac_ok && headroom_better(&input.mac_load, input.mac_avail_kb, cur_load, cur_avail) {
        if input.mac_gate_skip.is_empty() {
            out.placed = "this-mac".to_owned();
        } else {
            out.mac_skip = input.mac_gate_skip.clone();
        }
    }
    out
}

/// The alt candidate, when its host name is set; bash treats an empty `alt_host` as absent.
fn alt_candidate(input: &PlaceInput) -> Option<&AltCandidate> {
    input
        .alt
        .as_ref()
        .filter(|candidate| !candidate.host.is_empty())
}

/// Bash's free-slot guard: only when this Mac is a candidate, and the alt has more slots than
/// live claims.
fn alt_free_slot_wins(input: &PlaceInput, alt: &AltCandidate) -> bool {
    input.mac_ok && alt.slots > 0 && alt.busy < alt.slots
}

/// Ports bash `headroom_better`: candidate A (load `a_load`, free `a_avail_kb`) beats candidate B
/// (load `b_load`, free `b_avail_kb`) when both loads are non-empty and A compares lower, or
/// equal load and more free memory. Loads compare as awk does: numerically when both look
/// numeric, bytewise otherwise, so `unknown` sorts above every numeric load.
fn headroom_better(a_load: &str, a_avail_kb: u64, b_load: &str, b_avail_kb: u64) -> bool {
    if a_load.is_empty() || b_load.is_empty() {
        return false;
    }
    match compare_values(a_load, b_load) {
        Some(Ordering::Less) => true,
        Some(Ordering::Equal) => a_avail_kb > b_avail_kb,
        _ => false,
    }
}

/// One awk comparison: numeric when both strings look numeric, bytewise otherwise; `None` for
/// an unordered NaN comparison.
fn compare_values(a: &str, b: &str) -> Option<Ordering> {
    match (numeric(a), numeric(b)) {
        (Some(x), Some(y)) => x.partial_cmp(&y),
        _ => Some(a.cmp(b)),
    }
}

/// A value awk treats as a numeric string, or `None` when awk would compare it as a string.
fn numeric(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok()
}

/// Ports the bash overflow awk test `m > 0 && l > m`, with empty values read as `0`.
fn overflow_high(route_load: &str, overflow_load_per_core: &str) -> bool {
    let limit = if overflow_load_per_core.is_empty() {
        "0"
    } else {
        overflow_load_per_core
    };
    let load = if route_load.is_empty() { "0" } else { route_load };
    compare_values(limit, "0") == Some(Ordering::Greater)
        && compare_values(load, limit) == Some(Ordering::Greater)
}

/// The skip reason bash writes into `alt_skip` when the route stays and its load is over the
/// overflow limit.
fn alt_skip_text(alt: &AltCandidate, route_cur_load: &str) -> String {
    if alt.busy >= alt.slots {
        format!("busy-slots={}/{}", alt.busy, alt.slots)
    } else {
        format!(
            "load={}/route={}",
            or_unknown(&alt.load),
            or_unknown(route_cur_load)
        )
    }
}

/// Bash's `${value:-unknown}`: empty prints `unknown`.
fn or_unknown(value: &str) -> &str {
    if value.is_empty() { "unknown" } else { value }
}

/// Ports bash `placement_line`: each candidate compared with load per core and free GiB, GiB
/// computed as kB / 1048576 integer division.
fn placement_line(input: &PlaceInput, alt: Option<&AltCandidate>) -> String {
    let mut line = format!(
        "{} busy {} of {} slots, load {}/core, {} GiB free",
        input.route_host,
        input.route_busy,
        input.route_slots,
        or_unknown(&input.route_load),
        input.route_avail_kb / 1_048_576
    );
    if let Some(candidate) = alt {
        line.push_str(&format!(
            "; {} busy {} of {} slots, load {}/core, {} GiB free",
            candidate.host,
            candidate.busy,
            candidate.slots,
            or_unknown(&candidate.load),
            candidate.avail_kb / 1_048_576
        ));
    }
    if input.mac_ok {
        line.push_str(&format!(
            "; this Mac busy {} of {} slots, load {}/core, {} GiB free",
            input.mac_busy,
            input.mac_slots,
            or_unknown(&input.mac_load),
            input.mac_avail_kb / 1_048_576
        ));
    }
    line
}

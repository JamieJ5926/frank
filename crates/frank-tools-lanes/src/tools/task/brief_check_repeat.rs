//! The task repeat check: does a writer launch rebuild a running, READY or landed lane?

use std::collections::BTreeSet;
use std::path::Path;

use super::brief_check::{FENCE_MARK, SKIP_ID, SKIP_WORD, hot_target, lane_number, sections};
use super::lane_ancestors::ancestor_ids;

/// The days a lane is recent enough to refuse a repeat of: a launch that repeats a lane of this
/// window, in the same repository, is refused while that lane is running, READY or landed.
pub(super) const REPEAT_WINDOW_DAYS: i64 = 14;
/// The Jaccard overlap of two target-path sets, in percent, at or above which the launch repeats
/// the lane. 75 percent was chosen by a replay of the rule over 14 days (15113 writer launches, 1583
/// landed): at 50 it refused 1444 launches and lost 140 landings, at 75 it refused 852 and lost 54.
const REPEAT_OVERLAP_PERCENT: u32 = 75;
/// The characters of a normalised goal a fingerprint keeps: enough to tell two units apart, short
/// enough that a rewritten sentence keeps its head.
const FINGERPRINT_CHARS: usize = 80;

/// What a lane of the window is, in the words the refusal prints: still running, gated and waiting
/// to land, or landed on `main`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneAim {
    Running,
    Ready,
    Landed,
}

impl LaneAim {
    fn as_str(self) -> &'static str {
        match self {
            LaneAim::Running => "running",
            LaneAim::Ready => "READY",
            LaneAim::Landed => "landed",
        }
    }
}

/// One lane a writer launch is weighed against: the row the daemon keeps for every lane, plus the
/// goal and `# Target` paths read from its brief. `started_ms` is the lane transcript's last write,
/// which is the start for a lane that never wrote again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownLane {
    pub id: String,
    pub parent: Option<String>,
    pub seat: Option<String>,
    pub state: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub aim: LaneAim,
    pub goal: String,
    pub targets: BTreeSet<String>,
    pub started_ms: i64,
}

/// One launch the repeat rule weighs: the item's goal text, the whole item text the `supersedes`
/// line is read from, and its `# Target` paths.
pub struct Launch<'a> {
    pub goal: &'a str,
    pub text: &'a str,
    pub targets: &'a BTreeSet<String>,
    pub owner: Option<&'a str>,
    /// Whether the caller is a unit seat (`spawner_seat != "root"`). A unit caller's repeat refusal
    /// points concretely at `supersedes lane-N`; root's text is unchanged.
    pub unit_caller: bool,
    /// The `gate.cargoRunner` of the repository; the script it names is a hot path (`hot_target`).
    pub cargo_runner: &'a str,
}

/// The normalised goal a fingerprint compares: each whitespace word keeps its ASCII letters and
/// digits, lower-cased; bare numbers are kept, so goals differing only by an issue number differ,
/// while a word with no letter and no digit (pure punctuation) is dropped. An identifier such as
/// `lane-example` keeps its digits, so two goals that name different lanes differ. Cut to
/// `FINGERPRINT_CHARS` characters.
pub fn fingerprint(goal: &str) -> String {
    let mut out = String::with_capacity(FINGERPRINT_CHARS);
    for word in goal.split_whitespace() {
        let kept: String = word
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if kept.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&kept);
        if out.len() >= FINGERPRINT_CHARS {
            break;
        }
    }
    out.truncate(FINGERPRINT_CHARS);
    out.trim_end().to_owned()
}

/// The item's goal text: the first body line of its `# Goal` section, or empty when the brief has none.
/// There is no fallback to other text: a brief with no goal line (its first line is a `playbook:`
/// label, say) would fingerprint the same as every other such brief and refuse unrelated launches.
pub fn goal_of(brief: &str) -> String {
    sections(brief)
        .iter()
        .find(|section| section.name == "Goal")
        .and_then(|section| {
            section
                .body
                .iter()
                .map(|body| body.text)
                .find(|text| *text != FENCE_MARK)
        })
        .unwrap_or_default()
        .to_owned()
}

/// The Jaccard overlap of two target-path sets in percent: the paths both name over the paths either
/// names. 0 when either set is empty.
pub fn overlap_percent(a: &BTreeSet<String>, b: &BTreeSet<String>) -> u32 {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    let shared = a.intersection(b).count();
    let either = a.union(b).count();
    u32::try_from(shared * 100 / either).unwrap_or(100)
}

/// The lane ids an item's text skips the repeat check for: the ids after each `touches-again` or
/// `supersedes` keyword (`lane-N` or `N`, several comma- or whitespace-separated on one line); the
/// run ends at the first token that is not an id. One line buys a deliberate rebuild.
pub fn supersedes(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let (Some(word), Some(id)) = (&*SKIP_WORD, &*SKIP_ID) else {
        return out;
    };
    for word in word.find_iter(text) {
        let line = &text[word.end()..];
        let mut rest = &line[..line.find('\n').unwrap_or(line.len())];
        while let Some(found) = id.captures(rest) {
            let Some(whole) = found.get(0) else { break };
            out.insert(found[1].to_owned());
            rest = &rest[whole.end()..];
        }
    }
    out
}

/// The issue numbers a goal names: every digit run after a `#`.
fn issues_in(goal: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (at, _) in goal.match_indices('#') {
        let digits: String = goal[at + 1..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if !digits.is_empty() {
            out.insert(digits);
        }
    }
    out
}

/// The lanes a launch repeats, as the refusal text, or `None`. Repeated (same repository, window) when goal fingerprints are equal, or non-hot `# Target` paths overlap by `REPEAT_OVERLAP_PERCENT` and goals do not both present and differ. Goals naming different issue numbers (`#NNN`) do not count as equal, and a launch that names a goal is never a repeat of a lane whose brief names no goal. Goal-less pairs use overlap alone (both empty: any count; one empty: >2 targets; one empty with <=2 targets skips via `small_target`). A `touches-again`- or `supersedes`-named lane is skipped; the caller's own lane, its children and its ancestors are exempt; read-only items are never weighed. Every repeated lane is named, because naming only the first cost a model call per duplicate (2026-12-09).
pub fn repeat_refusal(launch: &Launch<'_>, lanes: &[KnownLane]) -> Option<String> {
    let own = fingerprint(launch.goal);
    let own_issues = issues_in(launch.goal);
    let skipped = supersedes(launch.text);
    let ancestors = launch.owner.map_or_else(BTreeSet::new, |owner| ancestor_ids(owner, lanes));
    let mut refusals: Vec<String> = Vec::new();
    for lane in lanes {
        if skipped.contains(&lane_number(&lane.id)) {
            continue;
        }
        // The caller is never a repeat of itself, its children or its ancestors. Its own branch is
        // its own lane record, so the id match covers it and no branch comparison is needed.
        if let Some(owner) = launch.owner {
            if lane.id == owner || lane.parent.as_deref() == Some(owner) || ancestors.contains(&lane.id) {
                continue;
            }
        }
        let lane_goal = fingerprint(&lane.goal);
        let lane_issues = issues_in(&lane.goal);
        let issues_differ = !own_issues.is_empty() && !lane_issues.is_empty() && own_issues.is_disjoint(&lane_issues);
        let same_goal = !own.is_empty() && lane_goal == own && !issues_differ;
        let goals_differ = issues_differ || (!own.is_empty() && lane_goal != own);
        // The append-merge cache path (`brief_check_cache.rs`) still builds lane targets with `target_paths`, so filter here too.
        let lane_targets: BTreeSet<String> = lane.targets.iter().filter(|p| !hot_target(p.as_str(), launch.cargo_runner)).cloned().collect();
        let shared = overlap_percent(launch.targets, &lane_targets);
        // Differing goals, both present: never a repeat on overlap alone, any size.
        // Goal-less: both empty -> overlap any count; one empty + >2 -> overlap; one empty + <=2 -> `small_target` skips.
        let small_target = launch.targets.len() <= 2;
        if !same_goal && (goals_differ || (small_target && lane_goal != own) || shared < REPEAT_OVERLAP_PERCENT) {
            continue;
        }
        let why = if same_goal {
            "its brief's goal is this item's goal".to_owned()
        } else {
            format!("its brief names {shared} percent of the same `# Target` paths")
        };
        let branch = lane
            .branch
            .as_deref()
            .map_or_else(|| "no branch".to_owned(), |branch| format!("branch `{branch}`"));
        let sha = match (lane.aim, lane.head.as_deref()) {
            (LaneAim::Running, _) | (_, None) => String::new(),
            (_, Some(head)) => format!(" at `{head}`"),
        };
        let tail = if launch.unit_caller { " and call `task` again instead of stopping" } else { "" };
        let redo = format!("To build the job again deliberately, put `touches-again {lane_id}` (or `supersedes {lane_id}`) in this item's goal{tail}; several ids may share one line, comma-separated.", lane_id = lane.id);
        refusals.push(format!(
            "repeats {id}: a {aim} lane of the last {days} days in this repository, {branch}{sha}, and {why}. Do not build it again: revive that lane (`frank lane revive {id} \"...\"`), amend a running lane's brief with the `task` `amend` key, or rebase its branch and gate it. {redo}",
            id = lane.id,
            aim = lane.aim.as_str(),
            days = REPEAT_WINDOW_DAYS,
        ));
    }
    (!refusals.is_empty()).then(|| refusals.join("\n"))
}

/// The repeat refusal for a wire spawn (`frank lane spawn`) in `repo`: the same rule the task
/// tool applies, weighed against every lane `known_lanes` reports for `repo`. A launch of role
/// the configured `lanes.reviewSeat` or `lanes.verifierSeat`, with `task.repeatCheck` off (unset follows `task.briefCheck`), or with `write` false is never weighed;
/// a read-only item is never weighed, matching the task tool's `Scope::Writer` filter. `goal` is
/// the request's rendered goal, if any; the item's own `# Goal` line of `text` wins when present.
/// `cargo_runner` is `repo`'s own `gate.cargoRunner`, which `settings` (the daemon's) does not hold.
pub fn wire_repeat_refusal(
    agent_dir: &Path,
    settings: &frank_settings::Settings,
    repo: &Path,
    role: &str,
    write: bool,
    text: &str,
    goal: Option<&str>,
    owner: Option<&str>,
    now_ms: i64,
    cargo_runner: &str,
) -> std::io::Result<Option<String>> {
    if !write
        || !settings.get::<frank_settings::task::TaskSettings>().repeat_check()
        || role == settings.get::<frank_settings::lanes::LanesSettings>().review_seat
        || role == settings.get::<frank_settings::lanes::LanesSettings>().verifier_seat
    {
        return Ok(None);
    }
    let from_text = goal_of(text);
    let item_goal = if from_text.is_empty() {
        goal.unwrap_or(text).to_owned()
    } else {
        from_text
    };
    let targets = super::brief_check::repeat_targets(text, cargo_runner);
    let launch = Launch {
        goal: &item_goal,
        text,
        targets: &targets,
        owner,
        unit_caller: false,
        cargo_runner,
    };
    let lanes = super::brief_check::known_lanes(agent_dir, settings, repo, now_ms)?;
    Ok(repeat_refusal(&launch, &lanes))
}

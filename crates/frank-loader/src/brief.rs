//! The launch template one role's children receive, and the playbook skeleton a brief is built from.
//! A role folder's `brief.md` holds the standing text with three named slots, and the parent fills
//! `goal`, `orders` and `delegable` per launch, so no hand-written brief repeats the standing orders.
//! A brief that names a playbook fills `briefs/<playbook>.md` from the seed instead of writing its own
//! standing text, so the parent writes only the goal, the change and the done-when. Lifted from old
//! Frank `frank_playbook/src/brief.rs` (`child_brief` at earlier Frank b134a9536); the skeletons
//! follow the shape of the shipped playbooks (`~/.frank/agent/skills/<skill>/playbooks/`).
//! The fill also writes one `width:` line under `delegable`, from the item's delegation width. The
//! line names only the seats the child's own `spawns` list permits, and a seat the fill marks as unable
//! to spawn (`may_spawn` false) gets the no-workers sentence in its `delegable:` line. It is rendered from the fill, not from a template
//! slot, so the template still has three slots and a role folder written before the width existed
//! needs no edit. Both kinds of template render through
//! `crate::template`, so a brief may also name `{{user}}` and use `{{#if delegation}}`.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::playbook::PlaybookFile;
use crate::profile::{BASE_DIR, PROFILES_DIR, SKILLS_DIR};
use crate::seed::{INIT_HINT, TEXTS_DIR};
use crate::template::{self, Globals, TemplateError};

/// The three slot names a role template fills. Every role template carries all three.
pub const SLOTS: [&str; 3] = ["goal", "orders", "delegable"];

/// The slots a skeleton must carry: a brief that cannot hold the item's goal or its done-when is
/// not a brief, and one that names no playbook leaves `frank lane check` nothing to check.
const SKELETON_REQUIRED: [&str; 3] = ["playbook", "goal", "acceptance"];

/// The template file in a role folder.
pub const BRIEF: &str = "brief.md";

/// The seat a playbook's header gate names `reviewer`, and the one `Required seats for this playbook:` line drops.
const REVIEWER_GATE_SEAT: &str = "reviewer";

/// The prefix of the `Required seats for this playbook:` line; written by `required_seats_line` and read by
/// `drop_required_reviewer`, so the two cannot drift.
const REQUIRED_SEATS_PREFIX: &str = "Required seats for this playbook: ";

/// The order-file directory in a role folder.
pub const ORDERS: &str = "orders";

/// The directory of playbook skeletons, in the agent directory and in the seed.
pub const BRIEFS: &str = "briefs";

/// The directory of seat folders, in the agent directory and in the seed.
pub const ROLES: &str = "roles";

/// The seat whose `brief.md` a seat with none of its own launches with.
const TASK_ROLE: &str = "task";

/// The skeleton a playbook with no skeleton of its own is filled from.
const TASK_SKELETON: &str = "task.md";

/// One numbered order file a role stands under. `label` is the stem as written, so `0002.md`
/// renders as `0002`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Order {
    pub number: u32,
    pub label: String,
    pub path: PathBuf,
}

/// A delegation width a `task` item asks for: how many workers a child fans out to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Width {
    Small,
    #[default]
    Med,
    Max,
}

impl Width {
    /// The names `width` takes, in the order of the variants.
    pub const NAMES: [&'static str; 3] = ["small", "med", "max"];

    pub fn name(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Med => "med",
            Self::Max => "max",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        [Self::Small, Self::Med, Self::Max]
            .into_iter()
            .find(|width| width.name() == text.trim())
    }
}

/// The worker count behind each width name, from the `[task.width]` settings table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WidthCounts {
    pub small: usize,
    pub med: usize,
    pub max: usize,
}

impl WidthCounts {
    pub fn of(self, width: Width) -> usize {
        match width {
            Width::Small => self.small,
            Width::Med => self.med,
            Width::Max => self.max,
        }
    }
}

/// The width line one launch renders, or None for a seat that cannot spawn and gets no line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WidthLaunch {
    pub width: Width,
    pub counts: WidthCounts,
    /// The seats the child may hand work to, from its own `spawns` list in the order the list names
    /// them; None when the list permits any seat.
    pub seats: Option<Vec<String>>,
}

/// What a parent supplies for one launch. The order files come from the role folder.
#[derive(Clone, Copy, Debug)]
pub struct BriefFill<'a> {
    pub goal: &'a str,
    /// The scope the delegable slot names. None renders `delegable: none`, except for a seat that
    /// may spawn with a width line, whose width line names the hand-off, so it gets no delegable line.
    pub delegable: Option<&'a str>,
    /// Whether the seat can spawn workers at all. False renders the no-workers sentence on the delegable line; it is decided from the seat, not from whether a width line exists.
    pub may_spawn: bool,
    /// The width line `width_line` renders. None renders no width line, which is what a seat whose tools grant no `task` gets.
    pub width: Option<&'a str>,
    /// The lines `reviewers_line` renders, one per seat whose panel `task.panels.<seat>` applies, joined with newlines. None renders no panel line, which is what an empty panel and a seat with no `task` tool get.
    pub reviewers: Option<&'a str>,
}

/// Where a template's body came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplateSource {
    /// `roles/<role>/brief.md` on disk.
    Folder(PathBuf),
    /// A `brief.md` or skeleton under the seed directory, or the agent directory's copy of one.
    Seed(PathBuf),
}

/// One role's template body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template {
    body: String,
    source: TemplateSource,
}

#[derive(Debug)]
pub enum BriefError {
    /// No `brief.md` or skeleton for the launch exists in its folder or in the seed.
    SeedMissing { what: String, seed: PathBuf },
    /// The template has no slot of this name.
    SlotMissing { slot: &'static str },
    /// A role's `brief.md` exists but could not be read.
    TemplateUnreadable {
        path: PathBuf,
        source: std::io::Error,
    },
    /// `orders/<label>.md` is missing from a run of numbered order files.
    OrderMissing { path: PathBuf },
    /// The playbook a brief names is not in the playbook directories.
    PlaybookUnknown { named: String, known: String },
    /// The playbook a brief names exists but its text could not be read.
    PlaybookUnreadable {
        path: PathBuf,
        source: std::io::Error,
    },
    /// The playbook a brief names could not be parsed as markdown with frontmatter.
    PlaybookInvalid { path: PathBuf, message: String },
    /// An order file exists but could not be read.
    OrderUnreadable {
        path: PathBuf,
        source: std::io::Error,
    },
    /// `orders/` exists but could not be listed.
    OrdersUnreadable {
        path: PathBuf,
        source: std::io::Error,
    },
    /// Two order files carry the same number.
    OrderDuplicate { path: PathBuf },
    /// The template names a variable or flag nothing fills, or leaves a block open.
    Render {
        source: TemplateSource,
        error: TemplateError,
    },
}

impl fmt::Display for BriefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SeedMissing { what, seed } => write!(
                f,
                "no {what} in its folder or in {}; {INIT_HINT}",
                seed.display()
            ),
            Self::SlotMissing { slot } => {
                write!(f, "brief template has no {{{{{slot}}}}} slot")
            }
            Self::TemplateUnreadable { path, source } => {
                write!(f, "reading brief template {}: {source}", path.display())
            }
            Self::OrderMissing { path } => write!(f, "order file is missing: {}", path.display()),
            Self::PlaybookUnknown { named, known } => {
                write!(f, "unknown playbook \"{named}\"; known playbooks: {known}")
            }
            Self::PlaybookUnreadable { path, source } => {
                write!(f, "reading playbook {}: {source}", path.display())
            }
            Self::PlaybookInvalid { path, message } => {
                write!(f, "reading playbook {}: {message}", path.display())
            }
            Self::OrderUnreadable { path, source } => {
                write!(f, "reading order file {}: {source}", path.display())
            }
            Self::OrdersUnreadable { path, source } => {
                write!(f, "listing order files {}: {source}", path.display())
            }
            Self::OrderDuplicate { path } => {
                write!(f, "order file repeats a number: {}", path.display())
            }
            Self::Render { source, error } => match source {
                TemplateSource::Folder(path) => write!(f, "rendering {}: {error}", path.display()),
                TemplateSource::Seed(path) => write!(f, "rendering {}: {error}", path.display()),
            },
        }
    }
}

impl std::error::Error for BriefError {}

impl Template {
    fn parse_required(
        body: String,
        source: TemplateSource,
        required: &[&'static str],
    ) -> Result<Self, BriefError> {
        for slot in required {
            if !body.contains(&format!("{{{{{slot}}}}}")) {
                return Err(BriefError::SlotMissing { slot });
            }
        }
        Ok(Self { body, source })
    }

    /// The body rendered with this launch's slots and the globals every template gets.
    fn fill(&self, slots: &[(&str, &str)], globals: &Globals<'_>) -> Result<String, BriefError> {
        let mut values = slots.to_vec();
        values.extend(globals.values());
        template::render(&self.body, &values, &globals.flags()).map_err(|error| {
            BriefError::Render {
                source: self.source.clone(),
                error,
            }
        })
    }

    /// The template `role` launches with: its folder's `brief.md`, else the agent directory's
    /// `<rolesDir>/task/brief.md`, else `<seed>/roles/<role>/brief.md`, else `<seed>/roles/task/brief.md`.
    /// `roles_dir` is the `rolesDir` setting, the agent directory's seat folder name. `folder` is the
    /// seat's own folder as `Seats` found it, the directory `role` loaded from, and None for a flat
    /// `agents/<name>.md` import.
    pub fn resolve(
        folder: Option<&Path>,
        role: &str,
        agent_dir: &Path,
        roles_dir: &str,
        seed: &Path,
    ) -> Result<Self, BriefError> {
        let folder = folder.filter(|dir| dir.is_dir());
        if let Some(dir) = folder {
            let path = dir.join(BRIEF);
            if path.is_file() {
                return Self::read(path, TemplateSource::Folder, &SLOTS);
            }
        }
        let agent_task = agent_dir.join(roles_dir).join(TASK_ROLE).join(BRIEF);
        if agent_task.is_file() {
            return Self::read(agent_task, TemplateSource::Seed, &SLOTS);
        }
        let own = seed.join(ROLES).join(role).join(BRIEF);
        if own.is_file() {
            return Self::read(own, TemplateSource::Seed, &SLOTS);
        }
        let task = seed.join(ROLES).join(TASK_ROLE).join(BRIEF);
        if task.is_file() {
            return Self::read(task, TemplateSource::Seed, &SLOTS);
        }
        Err(BriefError::SeedMissing {
            what: format!("brief.md for seat `{role}`"),
            seed: seed.to_owned(),
        })
    }

    /// The skeleton `playbook` names: `<folder>/<playbook>.md` when that folder has one, else
    /// `<folder>/task.md`, the agent directory's own task skeleton, else `<seed>/briefs/<playbook>.md`,
    /// else `<seed>/briefs/task.md`, which stands for every playbook that has no skeleton of its own.
    /// `folder` is the agent directory's `briefs/`.
    pub fn resolve_skeleton(
        folder: Option<&Path>,
        playbook: &str,
        seed: &Path,
    ) -> Result<Self, BriefError> {
        let wanted = format!("{}.md", playbook_stem(playbook));
        if let Some(dir) = folder.filter(|dir| dir.is_dir()) {
            let path = dir.join(&wanted);
            if path.is_file() {
                return Self::read(path, TemplateSource::Folder, &SKELETON_REQUIRED);
            }
            let task = dir.join(TASK_SKELETON);
            if task.is_file() {
                return Self::read(task, TemplateSource::Folder, &SKELETON_REQUIRED);
            }
        }
        let own = seed.join(BRIEFS).join(&wanted);
        if own.is_file() {
            return Self::read(own, TemplateSource::Seed, &SKELETON_REQUIRED);
        }
        let task = seed.join(BRIEFS).join(TASK_SKELETON);
        if task.is_file() {
            return Self::read(task, TemplateSource::Seed, &SKELETON_REQUIRED);
        }
        Err(BriefError::SeedMissing {
            what: format!("skeleton for playbook `{playbook}`"),
            seed: seed.to_owned(),
        })
    }

    /// Reads one template file and parses it with `required` slots, recording it as `source`.
    fn read(
        path: PathBuf,
        source: fn(PathBuf) -> TemplateSource,
        required: &[&'static str],
    ) -> Result<Self, BriefError> {
        let body = fs::read_to_string(&path).map_err(|error| BriefError::TemplateUnreadable {
            path: path.clone(),
            source: error,
        })?;
        Self::parse_required(body, source(path), required)
    }

    /// The order files `role` stands under, from its folder's `orders/` directory.
    pub fn role_orders(folder: Option<&Path>) -> Result<Vec<Order>, BriefError> {
        match folder.filter(|dir| dir.is_dir()) {
            Some(dir) => orders(&dir.join(ORDERS)),
            None => Ok(Vec::new()),
        }
    }
}

/// The brief a lane starts with: the seat's launch template filled with the goal, the role folder's
/// orders, the delegable scope and the width line. The daemon renders it once, when it admits a lane
/// that starts a new session.
pub fn lane_brief(
    folder: Option<&Path>,
    seat: &str,
    agent_dir: &Path,
    roles_dir: &str,
    seed: &Path,
    fill: &BriefFill<'_>,
    globals: &Globals<'_>,
) -> Result<String, BriefError> {
    let globals = &globals.for_brief(fill.goal);
    let template = Template::resolve(folder, seat, agent_dir, roles_dir, seed)?;
    let orders = Template::role_orders(folder)?;
    let shared = shared_slots(&template.body, seat, agent_dir, seed, globals)?;
    let rendered = render(&template, fill, &orders, globals, &shared)?;
    Ok(format!("{}\n\n{rendered}", worker_rules(agent_dir, seed, globals.factory)?))
}

/// A verbatim task is a brief already, so it is not rendered, but a new lane still needs the worker
/// rules: they are appended unless the task carries them, as a brief rendered earlier does (a move or a
/// queued revive). The opening line tells, since the rest of the file may have changed since.
pub fn with_worker_rules(
    task: String,
    agent_dir: &Path,
    seed: &Path,
    factory: bool,
) -> Result<String, BriefError> {
    let rules = worker_rules(agent_dir, seed, factory)?;
    let opening = rules.lines().next().unwrap_or_default();
    if task.lines().any(|line| line == opening) {
        return Ok(task);
    }
    Ok(format!("{task}\n\n{rules}"))
}

/// The worker rules every lane's brief carries, `skills/playbooks/worker.md`: the agent directory's
/// `base/` copy when it has one, else the seed's `profiles/base/` copy, rendered for a run with the
/// factory on or off. The lane gets them in its prompt, so its first turn spends no read on text that
/// never changes.
pub fn worker_rules(agent_dir: &Path, seed: &Path, factory: bool) -> Result<String, BriefError> {
    let rel = Path::new(SKILLS_DIR).join("playbooks").join("worker.md");
    let agent_path = agent_dir.join(BASE_DIR).join(&rel);
    let path = if agent_path.is_file() {
        agent_path
    } else {
        let seed_path = seed.join(PROFILES_DIR).join(BASE_DIR).join(&rel);
        if !seed_path.is_file() {
            return Err(BriefError::SeedMissing {
                what: "worker rules `skills/playbooks/worker.md`".to_owned(),
                seed: seed.to_owned(),
            });
        }
        seed_path
    };
    let text = fs::read_to_string(&path).map_err(|source| BriefError::TemplateUnreadable {
        path,
        source,
    })?;
    Ok(template::render_factory(&text, factory)
        .trim_end_matches('\n')
        .to_owned())
}

/// The text a shipped prompt is read from: `<agent_dir>/texts/<name>` when the agent directory has
/// it, else `<seed>/texts/<name>`.
pub fn shipped_text(agent_dir: &Path, seed: &Path, name: &str) -> Result<String, BriefError> {
    let path = shipped_path(agent_dir, seed, name)?;
    fs::read_to_string(&path).map_err(|source| BriefError::TemplateUnreadable { path, source })
}

/// `shipped_text`, rendered for a run with the factory on or off.
pub fn shipped_text_rendered(
    agent_dir: &Path,
    seed: &Path,
    name: &str,
    factory: bool,
) -> Result<String, BriefError> {
    let path = shipped_path(agent_dir, seed, name)?;
    let text = fs::read_to_string(&path).map_err(|source| BriefError::TemplateUnreadable {
        path,
        source,
    })?;
    Ok(template::render_factory(&text, factory))
}

/// The file `shipped_text` reads for `name`: the agent directory's copy, else the seed's.
fn shipped_path(agent_dir: &Path, seed: &Path, name: &str) -> Result<PathBuf, BriefError> {
    let agent_path = agent_dir.join(TEXTS_DIR).join(name);
    if agent_path.is_file() {
        return Ok(agent_path);
    }
    let seed_path = seed.join(TEXTS_DIR).join(name);
    if !seed_path.is_file() {
        return Err(BriefError::SeedMissing {
            what: format!("text `{name}`"),
            seed: seed.to_owned(),
        });
    }
    crate::seed_stale::warn_if_seed_stale(seed, name, &seed_path);
    Ok(seed_path)
}

fn tags(mut body: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        let (_, suffix) = body.split_once("{{")?;
        let (tag, rest) = suffix.split_once("}}")?;
        body = rest;
        Some(tag.trim())
    })
}

/// Resolve optional `{{text:name}}` slots without interpreting launch values as templates.
fn shared_slots<'a>(
    body: &'a str,
    seat: &str,
    agent_dir: &Path,
    seed: &Path,
    globals: &Globals<'_>,
) -> Result<Vec<(&'a str, String)>, BriefError> {
    let mut slots = Vec::new();
    for key in tags(body) {
        let Some(name) = key.strip_prefix("text:") else {
            continue;
        };
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || slots.iter().any(|(existing, _)| *existing == key)
        {
            continue;
        }
        let path = shipped_path(agent_dir, seed, &format!("{name}.md"))?;
        let text = fs::read_to_string(&path).map_err(|source| BriefError::TemplateUnreadable {
            path: path.clone(),
            source,
        })?;
        let mut values = globals.values().to_vec();
        values.push(("seat", seat));
        let mut flags: Vec<(&str, bool)> = globals.flags().to_vec();
        flags.extend(tags(&text).filter_map(|tag| {
            let flag = tag.strip_prefix("#if ")?.trim();
            Some((flag, flag.strip_prefix("seat:")? == seat))
        }));
        let rendered = template::render(&text, &values, &flags).map_err(|error| {
            BriefError::Render {
                source: TemplateSource::Folder(path),
                error,
            }
        })?;
        slots.push((key, rendered.trim_end_matches('\n').to_owned()));
    }
    Ok(slots)
}

/// Fill `template` for one launch. An empty slot leaves no line behind, so a role with no orders
/// and no delegable scope fills an empty orders slot; a seat with no scope renders
/// `delegable: none` unless it may spawn with a width line, then it gets no delegable line. The goal is trimmed
/// at its end, because a playbook skeleton arrives with the newline its file ends in, and that would
/// show as a blank line before the orders.
fn render(
    template: &Template,
    fill: &BriefFill<'_>,
    orders: &[Order],
    globals: &Globals<'_>,
    shared: &[(&str, String)],
) -> Result<String, BriefError> {
    let lines: Vec<String> = [
        delegable_text(fill.delegable, fill.may_spawn, fill.width),
        fill.width.map(str::to_owned),
        fill.reviewers.map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    .collect();
    let delegable = lines.join("\n");
    let orders = orders_text(orders);
    let goal = fill.goal.trim_end();
    let goal = if goal.is_empty() {
        String::new()
    } else {
        format!("# Assignment\n{goal}")
    };
    let mut slots = vec![
        ("goal", goal.as_str()),
        ("orders", orders.as_str()),
        ("delegable", delegable.as_str()),
    ];
    slots.extend(shared.iter().map(|(key, value)| (*key, value.as_str())));
    template.fill(&slots, globals)
}

/// The sections a brief writes for itself, beside the playbook it names.
#[derive(Clone, Copy, Debug)]
pub struct BriefParts<'a> {
    pub name: &'a str,
    pub goal: &'a str,
    pub target: &'a str,
    pub change: &'a str,
    pub acceptance: &'a str,
}

/// The per-launch values for a playbook skeleton: the playbook it names and the playbook's own text,
/// which a skeleton without a step list of its own carries under `{{steps}}`.
#[derive(Clone, Copy, Debug)]
pub struct SkeletonFill<'a> {
    pub playbook: &'a str,
    pub steps: &'a str,
    pub parts: BriefParts<'a>,
}

/// Fill a playbook skeleton for one launch.
pub fn render_skeleton(
    template: &Template,
    fill: &SkeletonFill<'_>,
    globals: &Globals<'_>,
) -> Result<String, BriefError> {
    let playbook = format!("{}.md", playbook_stem(fill.playbook));
    template.fill(
        &[
            ("playbook", &playbook),
            ("name", fill.parts.name),
            ("goal", fill.parts.goal),
            ("target", fill.parts.target),
            ("change", fill.parts.change),
            ("acceptance", fill.parts.acceptance),
            ("steps", fill.steps),
        ],
        globals,
    )
}

/// How a top-level worktree lane's brief says its commit is checked before it reports READY.
#[derive(Debug, Clone, Copy)]
pub enum LaneGate<'a> {
    /// `task.gateCommand`: the lane pushes through this command, which gates its head. A blank command names no gate: the lane reports READY once its commit is made.
    Command(&'a str),
    /// The project's check command, then one reviewer agent on the exact commit. Frank lands the reviewed commit.
    Review { check: &'a str, reviewer: &'a str },
}

/// The `# Lane` section the daemon appends to a freshly rendered lane brief once it has allocated the
/// lane's tree. `Some(branch)` names the lane's own worktree branch, `None` the parent's checkout. A
/// worktree lane gates its branch only when it is top-level (depth 0); a nested one reports its commit.
/// `gate` says how a top-level worktree lane's commit is checked (`LaneGate`); a blank
/// `LaneGate::Command` says nothing about a gate. `lane` is the lane's id, which `gate_for_lane` puts in
/// place of `{lane}` in a `LaneGate::Command`. A caller passes a blank `LaneGate::Command` for a `task.carGated`
/// lane, since it skips its own gate. `placed` says another machine placed the lane here: that machine
/// pushes its head, so a top-level worktree lane is told not to.
pub fn lane_tree(
    branch: Option<&str>,
    top_level: bool,
    lane: &str,
    gate: LaneGate<'_>,
    placed: bool,
    agent_dir: &Path,
    seed: &Path,
) -> Result<String, BriefError> {
    let text = match (branch, top_level) {
        (Some(branch), true) => {
            let (clause, ready) = match gate {
                LaneGate::Command(command) if !command.is_empty() => {
                    let gate = gate_for_lane(command, lane);
                    (
                        format!(
                            " Push only through `{gate}`, which gates your branch head, publishes it and prints READY or GREEN with a sha."
                        ),
                        "once the gate prints READY or GREEN",
                    )
                }
                LaneGate::Review { check, reviewer } => (
                    format!(
                        " When your work is committed, run `{check}` and fix what your change broke. If it cannot run here, for example because it needs the network, say so in your report and go on: Frank runs it again on the merged result before anything lands. {REVIEWER_OPEN}{reviewer}{REVIEWER_CLOSE}, name the full commit sha in its brief, and wait for its verdict. A commit made after the review needs a new review. Do not merge, push or land the branch yourself: Frank lands the reviewed commit."
                    ),
                    "once the reviewer returned VERDICT: PASS on that exact commit",
                ),
                LaneGate::Command(_) => (String::new(), "once your commit is made"),
            };
            let placed = if placed {
                " This machine has no GitHub login: do not push. Commit, then name the full commit sha in your report; the machine that placed you pushes it."
            } else {
                ""
            };
            shipped_text(agent_dir, seed, "lane_tree_worktree.md")?
                .replace("{branch}", branch)
                .replace("{gate}", &clause)
                .replace("{placed}", placed)
                .replace("{ready}", ready)
        }
        (Some(branch), false) => {
            shipped_text(agent_dir, seed, "lane_tree_worker.md")?.replace("{branch}", branch)
        }
        (None, _) => shipped_text(agent_dir, seed, "lane_tree_checkout.md")?,
    };
    Ok(text.trim_end_matches('\n').to_owned())
}

/// The words before and after the review seat in a `LaneGate::Review` clause: `lane_tree` writes them and
/// `gate_reviewer` reads the seat between them.
const REVIEWER_OPEN: &str = "Then start one `";
const REVIEWER_CLOSE: &str = "` agent with the task tool";

/// The seat the `LaneGate::Review` clause of `brief` tells the lane to have its commit reviewed by. `None`
/// when the brief has no such clause.
pub fn gate_reviewer(brief: &str) -> Option<&str> {
    let (_, after) = brief.rsplit_once(REVIEWER_OPEN)?;
    after.split_once(REVIEWER_CLOSE).map(|(seat, _)| seat)
}

/// The gate command one lane's brief names. `{lane}` in the setting is the lane's id, so each lane's
/// gate runs under its own build-slot holder: `tools/build-slot.sh` keeps one worktree per holder. A
/// value without the placeholder is returned unchanged.
pub fn gate_for_lane(gate: &str, lane: &str) -> String {
    gate.replace("{lane}", lane)
}

/// The brief a named playbook produces: its skeleton, filled with the parts the item writes and the
/// playbook's own text. `folder` is the directory skeletons are read from first, then `seed`'s
/// `briefs/`. The seed's skeletons carry the steps of the playbooks beside them, so a brief still
/// renders with no playbook directories configured; the named playbook's own text goes under
/// `{{steps}}` for every other playbook. The research flag follows the whole brief, including the
/// appended task text `free`.
pub fn named(
    folder: Option<&Path>,
    seed: &Path,
    playbooks: &[PlaybookFile],
    playbook: &str,
    parts: &BriefParts<'_>,
    free: Option<&str>,
    globals: &Globals<'_>,
) -> Result<String, BriefError> {
    let seats = required_seats_line(playbooks, playbook)?;
    let skeleton = Template::resolve_skeleton(folder, playbook, seed)?;
    let probe = render_skeleton(
        &skeleton,
        &SkeletonFill {
            playbook,
            steps: "",
            parts: *parts,
        },
        globals,
    )?;
    let globals = &globals.for_brief(&probe).for_brief(free.unwrap_or_default());
    let steps = playbook_steps(playbooks, playbook, globals)?;
    let rendered = render_skeleton(
        &skeleton,
        &SkeletonFill {
            playbook,
            steps: &steps,
            parts: *parts,
        },
        globals,
    )?;
    Ok(format!("{seats}{rendered}"))
}

/// The named playbook's own text, rendered for this launch. With no playbook directories configured
/// there is nothing to read, so a brief renders from its seed skeleton alone; a name the configured
/// directories do not hold is refused, because no child lane could then be checked against it.
fn playbook_steps(
    playbooks: &[PlaybookFile],
    named: &str,
    globals: &Globals<'_>,
) -> Result<String, BriefError> {
    if playbooks.is_empty() {
        return Ok(String::new());
    }
    playbook_body(playbook_named(playbooks, named)?, globals)
}

/// The `Required seats for this playbook:` line for the named playbook, read from its header. Empty
/// when no playbook directories are configured or the playbook names no required seat. It is written
/// ahead of the skeleton, so it shows whether or not the skeleton carries a `{{steps}}` slot.
fn required_seats_line(playbooks: &[PlaybookFile], named: &str) -> Result<String, BriefError> {
    if playbooks.is_empty() {
        return Ok(String::new());
    }
    let seats = required_seats(playbook_named(playbooks, named)?)?;
    if seats.is_empty() {
        return Ok(String::new());
    }
    Ok(format!("{REQUIRED_SEATS_PREFIX}{}.\n\n", seats.join(", ")))
}

/// The seats whose header gate reads `required`, in the order planner, reviewer, verifier.
fn required_seats(file: &PlaybookFile) -> Result<Vec<&'static str>, BriefError> {
    let path = file.path().to_path_buf();
    let text = fs::read_to_string(&path).map_err(|source| BriefError::PlaybookUnreadable {
        path: path.clone(),
        source,
    })?;
    let header = crate::playbook_header::Playbook::parse(file.name(), &path, &text)
        .map_err(|message| BriefError::PlaybookInvalid {
            path: path.clone(),
            message,
        })?;
    let required = crate::playbook_header::Gate::Required;
    Ok([
        ("planner", header.gates.planner),
        (REVIEWER_GATE_SEAT, header.gates.reviewer),
        ("verifier", header.gates.verifier),
    ]
    .into_iter()
    .filter(|(_, gate)| *gate == required)
    .map(|(seat, _)| seat)
    .collect())
}

/// The brief with `template` set under its `# Report` section, after the section's own text. A brief
/// with no `# Report` line gets a `# Report` section with the template at its end. More than one
/// `# Report` section is an error, as `replace_section` reports it.
pub fn with_report_template(brief: &str, template: &str) -> Result<String, String> {
    const REPORT: &str = "# Report";
    let template = template.trim();
    if !brief.lines().any(|line| line.trim() == REPORT) {
        return Ok(format!("{}\n\n{REPORT}\n{template}\n", brief.trim_end()));
    }
    let (old, _) = replace_section(brief, REPORT, "")?;
    let body = old.split_once('\n').map_or("", |(_, rest)| rest).trim();
    let text = if body.is_empty() {
        template.to_owned()
    } else {
        format!("{body}\n\n{template}")
    };
    replace_section(brief, REPORT, &text).map(|(_, new_brief)| new_brief)
}

/// The `##` headings of `template` that `report` has no heading for, in the template's order. The
/// heading's level is ignored, and the text must match exactly.
pub fn missing_headings(template: &str, report: &str) -> Vec<String> {
    fn heading_text(line: &str) -> Option<&str> {
        let trimmed = line.trim();
        trimmed.starts_with('#').then(|| trimmed.trim_start_matches('#').trim())
    }
    let have: Vec<&str> = report.lines().filter_map(heading_text).collect();
    template
        .lines()
        .filter(|line| line.trim().starts_with("##"))
        .filter_map(heading_text)
        .filter(|heading| !have.contains(heading))
        .map(str::to_owned)
        .collect()
}

/// Replaces the section under `heading` (the full heading line, e.g. `# Target`) with `text`. A
/// section runs from its heading to the line before the next `# ` heading outside a code fence, or to
/// the end. Returns the section's old bytes, heading included, and the brief with the section
/// replaced by the heading, a newline, `text` trimmed and a newline. A heading absent or present
/// more than once is an error.
pub fn replace_section(brief: &str, heading: &str, text: &str) -> Result<(String, String), String> {
    let lines: Vec<&str> = brief.split_inclusive('\n').collect();
    // Whether each line is outside a code fence; a fence line itself is never a heading.
    let mut fenced = false;
    let outside: Vec<bool> = lines
        .iter()
        .map(|line| {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
                false
            } else {
                !fenced
            }
        })
        .collect();
    let found: Vec<usize> = (0..lines.len())
        .filter(|&i| outside[i] && lines[i].trim() == heading)
        .collect();
    let start = match found.as_slice() {
        [] => return Err(format!("the brief has no `{heading}` section")),
        [only] => *only,
        [_, _, ..] => {
            return Err(format!(
                "the brief has {} `{heading}` sections, expected one",
                found.len()
            ));
        }
    };
    let end = (start + 1..lines.len())
        .find(|&i| outside[i] && lines[i].starts_with("# "))
        .unwrap_or(lines.len());
    let old: String = lines[start..end].concat();
    let new_brief = format!(
        "{}{heading}\n{}\n{}",
        lines[..start].concat(),
        text.trim(),
        lines[end..].concat()
    );
    Ok((old, new_brief))
}

/// The playbook a brief names, without its `.md` suffix.
pub fn playbook_stem(named: &str) -> &str {
    named.strip_suffix(".md").unwrap_or(named)
}

/// The playbook `named` refers to among `playbooks`, matched on its name without `.md`. The error
/// names every playbook the directories hold, so a misspelt name is one call, not a hunt.
pub fn playbook_named<'a>(
    playbooks: &'a [PlaybookFile],
    named: &str,
) -> Result<&'a PlaybookFile, BriefError> {
    let stem = playbook_stem(named);
    playbooks
        .iter()
        .find(|playbook| playbook.name() == stem)
        .ok_or_else(|| BriefError::PlaybookUnknown {
            named: named.to_owned(),
            known: if playbooks.is_empty() {
                "none".to_owned()
            } else {
                playbooks
                    .iter()
                    .map(PlaybookFile::name)
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        })
}

/// The playbook's own text as its file holds it, without its frontmatter and before any template
/// block is rendered.
pub fn playbook_source(playbook: &PlaybookFile) -> Result<String, BriefError> {
    let path = playbook.path().to_path_buf();
    let text = fs::read_to_string(&path).map_err(|source| BriefError::PlaybookUnreadable {
        path: path.clone(),
        source,
    })?;
    crate::frontmatter::parse(&text)
        .map(|parsed| parsed.body)
        .map_err(|error| BriefError::PlaybookInvalid {
            path,
            message: format!("{error:#}"),
        })
}

/// The playbook's own text, which a brief carries under `{{steps}}`: `playbook_source` rendered with
/// the launch's globals, so its `{{#if factory}}`, `{{#if plain}}` and `{{#if researchOnline}}` blocks
/// keep one branch. The skeleton inserts this value as it is, so it must be rendered here, before the
/// skeleton is.
pub fn playbook_body(playbook: &PlaybookFile, globals: &Globals<'_>) -> Result<String, BriefError> {
    let source = playbook_source(playbook)?;
    Ok(template::render_playbook(
        &source,
        globals.factory,
        globals.research_online,
    ))
}

/// The order files under `orders_dir`, in number order. A gap in the run is an error naming the
/// missing file, and a file that cannot be read is an error naming it.
pub fn orders(orders_dir: &Path) -> Result<Vec<Order>, BriefError> {
    let entries = match fs::read_dir(orders_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(BriefError::OrdersUnreadable {
                path: orders_dir.to_path_buf(),
                source,
            });
        }
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let Some(label) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Ok(number) = label.parse::<u32>() else {
            continue;
        };
        if number == 0 {
            continue;
        }
        found.push(Order {
            number,
            label: label.to_owned(),
            path,
        });
    }
    found.sort_by_key(|order| order.number);
    for pair in found.windows(2) {
        if pair[0].number == pair[1].number {
            return Err(BriefError::OrderDuplicate {
                path: pair[1].path.clone(),
            });
        }
    }
    for (at, order) in found.iter().enumerate() {
        let wanted = at as u32 + 1;
        if order.number != wanted {
            let missing = missing_path(orders_dir, &found, wanted);
            return Err(BriefError::OrderMissing { path: missing });
        }
    }
    for order in &found {
        if let Err(source) = fs::read_to_string(&order.path) {
            return Err(BriefError::OrderUnreadable {
                path: order.path.clone(),
                source,
            });
        }
    }
    Ok(found)
}

/// The path the run's next number would use, keeping the width its neighbours use.
fn missing_path(orders_dir: &Path, found: &[Order], number: u32) -> PathBuf {
    let width = found
        .first()
        .map(|order| order.label.len())
        .unwrap_or(4)
        .max(number.to_string().len());
    orders_dir.join(format!("{number:0width$}.md"))
}

/// The orders' own text, in number order under one heading, so a lane reads its standing orders in
/// the brief instead of spending a read on each file. `Template::role_orders` has already read every
/// file, so a file that cannot be read here is skipped rather than failing the brief.
fn orders_text(orders: &[Order]) -> String {
    let texts: Vec<String> = orders
        .iter()
        .filter_map(|order| fs::read_to_string(&order.path).ok())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .collect();
    if texts.is_empty() {
        return String::new();
    }
    format!("# Orders\n\n{}", texts.join("\n\n"))
}

fn delegable_text(delegable: Option<&str>, may_spawn: bool, width: Option<&str>) -> Option<String> {
    if delegable.is_none() && may_spawn && width.is_some() {
        // The width line names the hand-off, so a `delegable: none` above it would contradict it.
        return None;
    }
    let scope = delegable.unwrap_or("none");
    if may_spawn {
        Some(format!("delegable: {scope}"))
    } else {
        Some(format!(
            "delegable: {scope}. This seat spawns no workers. A named solo control must be named in the brief to omit children."
        ))
    }
}

/// The line a brief carries when its setup runs no review: the one line Frank writes for it, and the
/// only line `says_no_review` reads as no review.
pub const NO_REVIEW_LINE: &str = "reviewers: none. This setup runs no review: start no reviewer, and finish without one.";

/// Whether a trimmed line of `brief` outside a fenced block equals `NO_REVIEW_LINE` exactly.
pub fn says_no_review(brief: &str) -> bool {
    let mut fenced = false;
    brief.lines().any(|line| {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            return false;
        }
        !fenced && trimmed == NO_REVIEW_LINE
    })
}

/// `brief` with the reviewer taken out of its `Required seats for this playbook:` line, for a playbook
/// whose review is `none`. The line goes when no seat is left on it.
pub fn drop_required_reviewer(brief: &str) -> String {
    brief
        .split_inclusive('\n')
        .filter_map(|line| {
            let Some(seats) = line.strip_prefix(REQUIRED_SEATS_PREFIX) else {
                return Some(line.to_owned());
            };
            let kept: Vec<&str> = seats
                .trim_end()
                .trim_end_matches('.')
                .split(", ")
                .filter(|name| *name != REVIEWER_GATE_SEAT)
                .collect();
            (!kept.is_empty()).then(|| format!("{REQUIRED_SEATS_PREFIX}{}.\n", kept.join(", ")))
        })
        .collect()
}

/// The line a child's brief carries for the panel `task.panels.<seat>` names. `review` is set for the
/// review seat, whose line runs one reviewer per model on the frozen head. Any other seat's line runs
/// one task per model and has the parent compare the candidates and pick one, as the arena skill does.
pub fn reviewers_line(seat: &str, models: &[String], review: bool) -> String {
    // `@level` presence only (mirroring `split_reviewer`): validity is settings' job.
    let any_level = models.iter().any(|e| matches!(e.rsplit_once('@'), Some((id, l)) if !id.is_empty() && !l.is_empty()));
    let ids = models.join(", ");
    if !review {
        const CANDIDATE_TAIL: &str = "; the parent compares the candidates and picks one as the base, grafting the best parts of the others into it, as the arena skill does.";
        let head = if any_level {
            format!("Spawn one {seat} task per listed entry in one batch on the same goal, each item with its model set to the bare id before any `@` and, where the entry carries `@level`, its effort set to that level")
        } else {
            format!("Spawn one {seat} task per listed model in one batch on the same goal, each item with its model set to that id")
        };
        return format!("panel for {seat}: {ids}. {head}{CANDIDATE_TAIL}");
    }
    const TAIL: &str = "; a FAIL settles the round, so stop waiting and fix what it names; with no FAIL, wait for the PASSes; and a READY claim is refused by `review_hold` until a reviewer passes the head, so an unarrived verdict cannot land.";
    let head = if any_level {
        "Spawn one reviewer task per listed entry in one batch on the frozen head, each item with its model set to the bare id before any `@` and, where the entry carries `@level`, its effort set to that level"
    } else {
        "Spawn one reviewer task per listed model in one batch on the frozen head, each item with its model set to that id"
    };
    format!("reviewers: {ids}. {head}{TAIL}")
}

/// The width: line a child's brief carries for one launch.
pub fn width_line(launch: &WidthLaunch) -> String {
    let n = launch.counts.of(launch.width);
    let workers = if n == 1 { "worker" } else { "workers" };
    let scale = match launch.width {
        Width::Small => format!("at most {n} {workers} at once"),
        Width::Med | Width::Max => format!("up to {n} {workers} at once"),
    };
    let hand = match &launch.seats {
        None => "handing reading to explorer children and commands or edits to implementer or mechanical children".to_owned(),
        Some(seats) => format!("handing work only to {} children", seats.join(", ")),
    };
    format!(
        "width: {}, {scale}, {hand}, all in one `task` call.",
        launch.width.name()
    )
}


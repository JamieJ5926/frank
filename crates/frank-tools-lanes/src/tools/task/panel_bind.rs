//! Spawn-time panel binding: the head verdicts a reviewer brief is refused for repeating
//! (`brief_check::head_problems` applies its cheap filter to `head_verdicts`), the panel
//! models those verdicts used, and the binding of a blank-model reviewer item to the next
//! unused relayed panel member.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use frank_archive::session_archive::{head_sha_of, reported_head};
use frank_lanes::children::{ChildId, ChildResult, ChildRow, ChildStatus};
use frank_loader::brief::BRIEFS;
use frank_loader::playbook::PlaybookFile;
use frank_session::session::lane_report::{
    transcript_verdict_sha, transcript_verdict_word, verifier_verdict_word,
};
use frank_settings::{Settings, lanes::LanesSettings, task::TaskSettings};

use crate::spawn_host::{ProjectLookup, SpawnHost};

use super::Subagents;
use super::brief_check::{CommitCache, effective_brief, models_match, verifier_claim_head};
use super::params::{TaskItem, agent_of, next_panel_member, non_empty, relayed_ids, relayed_level};
use super::spawn::{default_playbook, head_dir};
use super::spawn_text::brief_text;

/// The sentence that ends a panel line `start_child` wrote from `task.panels`, so the lane that reads
/// it follows the panel as it is now. A line without it names a list somebody chose.
pub(super) const DEFAULT_PANEL_MARKER: &str =
    "(task.panels default: leave model and effort blank; Frank binds the current panel.)";

/// One panel line of a brief: its ids, and whether it ends with `DEFAULT_PANEL_MARKER`.
pub(super) struct PanelLine {
    pub(super) ids: Vec<String>,
    pub(super) default: bool,
}

/// A lane's panel lines outside a fence. The ids run from after the colon to the first `. `, and the
/// id `none` is no model, so a `reviewers: none` line has no ids; `brief.rs#reviewers_line` writes the
/// lines. With `all_seats` false only the review seat's `reviewers:` line counts, so another seat's
/// `panel for <seat>:` line never binds a reviewer item.
pub(super) fn panel_lines(text: &str, all_seats: bool) -> Vec<PanelLine> {
    let mut lines = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let rest = trimmed.strip_prefix("reviewers:").or_else(|| {
            if !all_seats {
                return None;
            }
            trimmed.strip_prefix("panel for ")?.split_once(": ").map(|(_, ids)| ids)
        });
        let Some(rest) = rest else { continue };
        let ids = rest.split_once(". ").map_or(rest.trim_end_matches('.'), |(ids, _)| ids);
        lines.push(PanelLine {
            ids: ids.split(',').map(str::trim).filter(|id| !id.is_empty() && *id != "none").map(str::to_owned).collect(),
            default: trimmed.ends_with(DEFAULT_PANEL_MARKER),
        });
    }
    lines
}

/// The review panel a caller's own `task` items run on.
pub(super) struct CallerPanel {
    /// The chosen list; else, under a default line, the current panel; empty with no brief or no line.
    pub(super) models: Vec<String>,
    /// Whether the brief has a `reviewers:` line without the default marker.
    pub(super) chosen: bool,
    /// The ids of the default lines, as they were when the brief was written; empty when `chosen`.
    stale: Vec<String>,
}

/// The effective panel of the caller whose brief is `brief` (None for the root): a chosen list
/// wins; a brief with only default lines follows `current`, `task.panels.<review seat>` now.
pub(super) fn caller_panel(brief: Option<&str>, current: &[String]) -> CallerPanel {
    let (default, chosen): (Vec<PanelLine>, Vec<PanelLine>) =
        brief.map(|text| panel_lines(text, false)).unwrap_or_default().into_iter().partition(|line| line.default);
    let ids = |lines: Vec<PanelLine>| lines.into_iter().flat_map(|line| line.ids).collect::<Vec<_>>();
    let chosen = ids(chosen);
    if !chosen.is_empty() {
        return CallerPanel { models: chosen, chosen: true, stale: Vec::new() };
    }
    let stale = ids(default);
    let models = if stale.is_empty() { Vec::new() } else { current.to_vec() };
    CallerPanel { models, chosen: false, stale }
}

impl CallerPanel {
    /// Clears what `item` copied from a default line that the current panel no longer holds, or
    /// whose member `down` reports (`member_down`), so it is bound to the current panel. An id on
    /// neither list stays and is refused, and so does a model under a chosen list.
    pub(super) fn drop_stale(&self, item: &mut TaskItem, down: impl Fn(&str) -> bool) {
        if let Some(model) = non_empty(item.model.as_deref()) {
            let listed = |entries: &[String]| relayed_ids(entries).iter().any(|id| id == model);
            let gone = !listed(&self.models) && listed(&self.stale);
            // `stale` is empty unless the caller's lines are all default ones: only then is it a copy.
            let unusable = !self.stale.is_empty() && (listed(&self.models) || listed(&self.stale)) && down(model);
            let effort = non_empty(item.effort.as_deref());
            let copied = |entries: &[String]| effort.is_some() && relayed_level(entries, model).as_deref() == effort;
            let stale_effort = (copied(&self.stale) && (unusable || !copied(&self.models)))
                || (unusable && copied(&self.models));
            if stale_effort {
                item.effort = None;
            }
            if gone || unusable {
                item.model = None;
            }
        }
        if let Some(ids) = &item.reviewers
            && ids.iter().any(|id| !self.models.contains(id) && self.stale.contains(id))
            && ids.iter().all(|id| self.models.contains(id) || self.stale.contains(id))
        {
            item.reviewers = None;
        }
    }
}

/// The models the panel already used on the head `brief` names: `row.model` of every child of
/// `seat` under `owner` in `rows` that gave a verdict on that head, its `@level` stripped. A
/// brief naming no head used none. Cheap verdicts count here: a used panel member stays used.
pub(super) fn panel_models_used(
    seat: &str,
    brief: &str,
    owner: Option<&ChildId>,
    rows: &[ChildRow],
    dir: &Path,
) -> Vec<String> {
    let Some(head) = head_sha_of(brief).ok().flatten() else {
        return Vec::new();
    };
    let mut commits = CommitCache::new(dir);
    head_verdicts(seat, &head, false, owner, rows, &mut commits)
        .into_iter()
        .map(|(row, _)| {
            frank_settings::task_reviewers::split_reviewer(&row.model)
                .0
                .to_owned()
        })
        .collect()
}

/// Every verdict `owner`'s children of `seat` in `rows` gave on `head`: the scan `head_problems`
/// applies its cheap filter to, without that filter. A child whose status is not `Completed`
/// gave no verdict; its head is the one its report names, else the head of the brief it ran with.
pub(super) fn head_verdicts<'a>(
    seat: &str,
    head: &str,
    verifier: bool,
    owner: Option<&ChildId>,
    rows: &'a [ChildRow],
    commits: &mut CommitCache<'_>,
) -> Vec<(&'a ChildRow, String)> {
    let rows = rows
        .iter()
        .filter(|row| row.parent.as_ref() == owner && row.seat == seat);
    verdicts_on(head, verifier, rows, commits)
}

/// The settled PASS or FAIL of `seat` on `head` from a child of any launcher whose model `models_match`es
/// `model`. Only this pair crosses owners: `head_verdicts` stays owner-scoped, and FINDINGS and BLOCKED are
/// never returned here.
pub(super) fn any_owner_pass_fail<'a>(
    seat: &str,
    head: &str,
    verifier: bool,
    model: Option<&str>,
    rows: &'a [ChildRow],
    commits: &mut CommitCache<'_>,
) -> Vec<(&'a ChildRow, String)> {
    let rows = rows
        .iter()
        .filter(|row| row.seat == seat && models_match(model, &row.model));
    let mut found = verdicts_on(head, verifier, rows, commits);
    found.retain(|(_, word)| matches!(word.as_str(), "PASS" | "FAIL"));
    found
}

/// The verdict word of each completed child in `rows` that settled on `head`. The head is matched first:
/// a verdict is read from a whole transcript, so only a child on `head` has its transcript parsed.
fn verdicts_on<'a>(
    head: &str,
    verifier: bool,
    rows: impl Iterator<Item = &'a ChildRow>,
    commits: &mut CommitCache<'_>,
) -> Vec<(&'a ChildRow, String)> {
    let candidates: Vec<(&'a ChildRow, &'a ChildResult, String)> = rows
        .filter_map(|row| {
            // a budget, failed or cancelled child can quote a verdict in its last text; only a run that
            // ended properly gave one.
            let result = row.phase.result().filter(|result| result.status == ChildStatus::Completed)?;
            Some((row, result, settled_head(row, result, verifier)?))
        })
        .collect();
    commits.prefetch(std::iter::once(head).chain(candidates.iter().map(|(_, _, reported)| reported.as_str())));
    candidates
        .into_iter()
        .filter_map(|(row, result, reported)| {
            if !commits.same_commit(&reported, head) {
                return None;
            }
            let transcript = result.transcript.as_deref()?;
            let word = if verifier {
                verifier_verdict_word(transcript)
            } else {
                transcript_verdict_word(transcript)
            }
            .filter(|word| matches!(word.as_str(), "PASS" | "FAIL" | "FINDINGS" | "BLOCKED"))?;
            // A verdict naming another head is no verdict on this one.
            if !verifier
                && let Some(named) = transcript_verdict_sha(transcript)
            {
                commits.prefetch([named.as_str()]);
                if !commits.same_commit(&named, head) {
                    return None;
                }
            }
            Some((row, word))
        })
        .collect()
}

/// The head a settled child's verdict is on: the one its report names, else the head the row records,
/// else the one its brief names.
fn settled_head(row: &ChildRow, result: &ChildResult, verifier: bool) -> Option<String> {
    let own_report = if verifier {
        verifier_claim_head(&result.output)
    } else {
        reported_head(&result.output)
    };
    // An imported row records the head its report names (`review_head`), so that head is matched before the brief's.
    own_report
        .or_else(|| (!row.head.is_empty()).then(|| row.head.clone()))
        .or_else(|| {
            effective_brief(result.transcript.as_deref(), result.brief.as_deref())
                .and_then(|text| head_sha_of(&text).ok().flatten())
        })
}

/// Whether panel member `id` can take no lane now: the provider of its model row is down or
/// switched off. An id with no row answers false; `model_of` refuses it by name.
pub(super) fn member_down(subagents: &Subagents) -> impl Fn(&str) -> bool {
    let host = subagents.source.current();
    let lanes = subagents.lane_spawner();
    move |id| {
        host.find_model(id).is_ok_and(|row| {
            let provider = &row.model.provider;
            host.settings().disabled_providers.contains(provider)
                || lanes.as_ref().is_some_and(|lanes| lanes.provider_down(provider))
        })
    }
}

/// The models the reviewer items of one `task` call name: each is taken before a blank item binds.
pub(super) fn named_reviewer_models(review_seat: &str, call: &[TaskItem]) -> Vec<String> {
    call.iter()
        .filter(|item| agent_of(item) == review_seat)
        .filter_map(|item| non_empty(item.model.as_deref()).map(str::to_owned))
        .collect()
}

/// The playbook inputs of one item's child host, owned so they cross to the blocking pool: the playbooks
/// its brief renders with, and the project lookup its `cwd` and `repo` are read through.
pub(super) struct ItemPlaybooks {
    pub(super) playbooks: Vec<PlaybookFile>,
    pub(super) project: ProjectLookup,
}

impl ItemPlaybooks {
    pub(super) fn of(caller: &dyn SpawnHost, child: &dyn SpawnHost, item: &TaskItem) -> Self {
        Self { playbooks: sender_playbooks(caller, child, item).to_vec(), project: child.project_lookup() }
    }
}

/// The sender list `run_playbooks` searches for an item's brief: the caller's playbooks, unless the item
/// names a `profile`, then its child host's. An item with no profile runs on the caller's setup.
pub(super) fn sender_playbooks<'a>(caller: &'a dyn SpawnHost, child: &'a dyn SpawnHost, item: &TaskItem) -> &'a [PlaybookFile] {
    if non_empty(item.profile.as_deref()).is_some() { child.playbooks() } else { caller.playbooks() }
}

/// The run setup a brief check reads, copied so the check runs on the blocking pool: `SpawnHost` is not `Send`.
pub(super) struct HostCopy {
    pub(super) settings: Settings,
    /// The caller's working directory: a relative item `cwd` resolves against it.
    pub(super) cwd: PathBuf,
    pub(super) agent_dir: PathBuf,
    pub(super) seed: PathBuf,
}

impl HostCopy {
    pub(super) fn of(host: &dyn SpawnHost) -> Self {
        Self {
            settings: host.settings().clone(),
            cwd: host.cwd().to_path_buf(),
            agent_dir: host.agent_dir().to_path_buf(),
            seed: host.seed().to_path_buf(),
        }
    }
}

/// What a panel binding reads besides the run setup. Owned, because binding parses settled lanes'
/// transcripts and so runs on the blocking pool.
pub(super) struct PanelBinding {
    relayed: Vec<String>,
    owner: Option<ChildId>,
    task: TaskSettings,
    rows: Vec<ChildRow>,
    /// The relayed members `member_down` reports: their provider is down or switched off.
    down: HashSet<String>,
}

impl PanelBinding {
    /// `None` when no item can be bound: no relayed panel, or model overrides are off.
    pub(super) fn of(
        subagents: &Subagents,
        relayed: &[String],
        owner: Option<&ChildId>,
        task: &TaskSettings,
    ) -> Option<Self> {
        if relayed.is_empty() || !task.allow_model_override {
            return None;
        }
        let down_member = member_down(subagents);
        let down = relayed_ids(relayed).into_iter().filter(|id| down_member(id)).collect();
        Some(Self {
            relayed: relayed.to_vec(),
            owner: owner.cloned(),
            task: task.clone(),
            rows: subagents.children.snapshot(),
            down,
        })
    }

    /// A blank-model reviewer item on a relayed panel takes the next panel member not yet used
    /// on its head nor in `named` (`named_reviewer_models`), so a unit's two reviewers run on two
    /// different models. A member `down` reports (`member_down`) is passed over; when every relayed
    /// member is used or down the item keeps no model and its seat's rows decide (`next_panel_member`).
    /// `playbooks` holds each item's own child host's playbooks and project lookup, parallel to `tasks`, so a brief
    /// renders with the playbooks of the setup its child runs on.
    pub(super) fn bind(&self, host: &HostCopy, tasks: &mut [TaskItem], dirs: &[PathBuf], named: &[String], playbooks: &[&ItemPlaybooks]) {
        let globals = host.settings.template_globals();
        let briefs_dir = host.agent_dir.join(BRIEFS);
        let review_seat = &host.settings.get::<LanesSettings>().review_seat;
        let down = |id: &str| self.down.contains(id);
        let mut taken_now: Vec<String> = named.to_vec();
        for ((item, dir), child) in tasks.iter_mut().zip(dirs).zip(playbooks) {
            let agent = agent_of(item);
            if agent != *review_seat {
                continue;
            }
            if let Some(model) = non_empty(item.model.as_deref()) {
                taken_now.push(model.to_owned());
                continue;
            }
            let Ok(brief) = brief_text(
                item,
                &child.playbooks,
                child.project,
                &host.cwd,
                Some(&briefs_dir),
                &host.seed,
                &globals,
                default_playbook(&agent, &self.task),
            ) else {
                continue;
            };
            let mut taken =
                panel_models_used(&agent, &brief.own, self.owner.as_ref(), &self.rows, head_dir(item, dir));
            taken.extend(taken_now.iter().cloned());
            if let Some(model) = next_panel_member(&self.relayed, &taken, &down) {
                item.effort = relayed_level(&self.relayed, &model);
                item.model = Some(model.clone());
                item.panel_bound = true;
                taken_now.push(model);
            }
        }
    }
}

//! The agents tab: which agents work on what, one agent's steps and helpers, and how to tell or stop it.
//!
//! The list comes from the daemon's live document. An agent's job, steps, last words and result come from
//! its own session file, because the live document carries no reports and no history.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use frank_rpc::commands::entries::Op;
use frank_rpc::commands::{lane_cancel::LaneCancel, lane_send::LaneSend, lanes::Lanes};
use frank_rpc::panel::wire::{LaneActivity, LaneInfo, PanelState, attempts};
use frank_rpc::protocol::ServerMsg;
use serde::Serialize;
use serde_json::{Value, json};

use super::shape::{self, Agent, Project};
use super::{Ask, Hit, Portal, Refusal, Reply, Say, Tab, chat};

pub const TAB: Tab = Tab {
    name: "agents",
    read: Some(read),
    acts: &[("tell", tell), ("stop", stop)],
    rows: Some(rows),
    line: Some(line),
    find: Some(find),
    start: None,
};

// ---------- the list ----------

/// `all` and `by_id` include earlier tries; `lanes` holds only the newest lane of each revive chain.
struct Roster<'a> {
    all: Vec<&'a LaneInfo>,
    attempts: attempts::Attempts,
    lanes: Vec<&'a LaneInfo>,
    by_id: HashMap<&'a str, &'a LaneInfo>,
    replaced_by: HashMap<&'a str, &'a str>,
    transcripts: HashMap<&'a str, &'a Path>,
    helpers: HashMap<&'a str, usize>,
    scheduled: BTreeSet<String>,
}

impl<'a> Roster<'a> {
    fn new(state: &'a PanelState) -> Self {
        let all = state.lanes.as_deref().unwrap_or_default();
        let replaced_by: HashMap<&str, &str> = all
            .iter()
            .filter_map(|lane| Some((lane.revived_from.as_deref()?, lane.id.as_str())))
            .collect();
        let lanes: Vec<&LaneInfo> = all
            .iter()
            .filter(|lane| !replaced_by.contains_key(lane.id.as_str()))
            .collect();
        let transcripts = state
            .agents
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter_map(|agent| Some((agent.lane.as_deref()?, agent.transcript.as_deref()?)))
            .collect();
        let mut roster = Self {
            by_id: all.iter().map(|lane| (lane.id.as_str(), lane)).collect(),
            all: all.iter().collect(),
            attempts: attempts::Attempts::new(all),
            lanes,
            replaced_by,
            transcripts,
            helpers: HashMap::new(),
            scheduled: super::posts::scheduled(state),
        };
        let mut helpers = HashMap::new();
        for &lane in &roster.lanes {
            if let Some(parent) = roster.parent(lane) {
                *helpers.entry(parent).or_default() += 1;
            }
        }
        roster.helpers = helpers;
        roster
    }

    /// The lane that holds this id now: itself, or the newest lane of its revive chain.
    fn current(&self, id: &'a str) -> &'a str {
        let mut id = id;
        for _ in 0..self.replaced_by.len() {
            match self.replaced_by.get(id) {
                Some(next) => id = *next,
                None => break,
            }
        }
        id
    }

    fn parent(&self, lane: &'a LaneInfo) -> Option<&'a str> {
        lane.parent.as_deref().map(|parent| self.current(parent))
    }

    fn under_running(&self, lane: &'a LaneInfo) -> bool {
        let mut at = lane;
        for _ in 0..self.lanes.len() {
            let Some(&parent) = self.parent(at).and_then(|id| self.by_id.get(id)) else {
                break;
            };
            if !parent.state.is_settled() {
                return true;
            }
            at = parent;
        }
        false
    }

    /// Keep finished helpers under running jobs, and finished jobs for `SETTLED_LIST_MS`.
    fn listed(&self, lane: &'a LaneInfo, now: u64) -> bool {
        if !lane.state.is_settled() {
            return true;
        }
        let is_helper = self
            .parent(lane)
            .is_some_and(|parent| self.by_id.contains_key(parent));
        if is_helper {
            return self.under_running(lane);
        }
        lane.listed_at(now)
    }

    /// The nearest lane above this one that the list shows, so a helper of an ended helper is not lost.
    fn listed_parent(&self, lane: &'a LaneInfo, now: u64) -> Option<&'a str> {
        let mut above = self.parent(lane);
        for _ in 0..self.lanes.len() {
            let parent = self.by_id.get(above?).copied()?;
            if self.listed(parent, now) {
                return Some(parent.id.as_str());
            }
            above = self.parent(parent);
        }
        None
    }

    fn agent(&self, lane: &'a LaneInfo, parent: Option<&str>, projects: &[Project]) -> Agent {
        let job = super::words::summary(
            &self
                .transcripts
                .get(lane.id.as_str())
                .and_then(|path| goal(&lane.id, path))
                .unwrap_or_else(|| work(&lane.seat, name(lane))),
            super::words::TITLE,
        );
        Agent {
            id: lane.id.clone(),
            name: name(lane).to_owned(),
            project: project_key(lane, projects),
            title: super::words::summary(&job, super::words::ROW),
            job,
            state: shown_state(lane),
            doing: super::words::summary(&doing(lane), super::words::TITLE),
            since: if lane.state.is_settled() {
                lane.settled_ms
            } else {
                lane.started_ms
            }
            .unwrap_or_default(),
            started: lane.started_ms.unwrap_or_default(),
            model: lane.model.as_deref().map(model_name).unwrap_or_default(),
            exact: lane.model.clone().unwrap_or_default(),
            tokens: shown_tokens(lane.tokens.unwrap_or_default()),
            parent: parent.map(str::to_owned),
            helpers: self.helpers.get(lane.id.as_str()).copied().unwrap_or(0),
            successor: self.attempts.latest(&lane.id).map(str::to_owned),
            scheduled: lane
                .label
                .as_ref()
                .is_some_and(|name| self.scheduled.contains(name)),
            details: Some(lane.id.clone()),
        }
    }

    /// Charge each lane, even a settled helper, to the job that folds it. Round only the total.
    fn job_tokens(&self, agents: &mut [Agent]) {
        let mut totals = HashMap::new();
        for agent in agents.iter_mut().filter(|agent| agent.parent.is_none()) {
            agent.tokens = 0;
            totals.insert(agent.id.as_str(), &mut agent.tokens);
        }
        for &lane in &self.all {
            let mut at = lane;
            for _ in 0..self.all.len() {
                if let Some(total) = totals.get_mut(at.id.as_str()) {
                    **total = total.saturating_add(lane.tokens.unwrap_or_default());
                    break;
                }
                let Some(&parent) = self.parent(at).and_then(|id| self.by_id.get(id)) else {
                    break;
                };
                at = parent;
            }
        }
        for total in totals.into_values() {
            *total = shown_tokens(*total);
        }
    }

    /// Listed lanes in daemon order, followed by failed tries replaced by revives.
    fn agents(&self, projects: &[Project]) -> Vec<Agent> {
        let now = now_ms();
        let mut agents: Vec<Agent> = self
            .lanes
            .iter()
            .copied()
            .filter(|&lane| self.listed(lane, now))
            .map(|lane| self.agent(lane, self.listed_parent(lane, now), projects))
            .collect();
        for &lane in &self.all {
            if shown_state(lane) != "failed" || !self.replaced_by.contains_key(lane.id.as_str()) {
                continue;
            }
            let current = self.current(&lane.id);
            if agents.iter().any(|agent| agent.id == current) {
                agents.push(self.agent(lane, self.listed_parent(lane, now), projects));
            }
        }
        self.job_tokens(&mut agents);
        agents
    }

    /// The lanes under `id` that still run.
    fn running_under(&self, id: &str) -> usize {
        self.lanes
            .iter()
            .copied()
            .filter(|lane| !lane.state.is_settled())
            .filter(|&lane| {
                let mut above = self.parent(lane);
                for _ in 0..self.lanes.len() {
                    match above {
                        Some(parent) if parent == id => return true,
                        Some(parent) => {
                            above = self.by_id.get(parent).and_then(|&lane| self.parent(lane));
                        }
                        None => return false,
                    }
                }
                false
            })
            .count()
    }
}

fn live(portal: &Portal) -> Result<std::sync::Arc<PanelState>, Refusal> {
    portal
        .feed
        .now()
        .ok_or_else(|| Refusal::Down("Frank is not running.".to_owned()))
}

fn rows(portal: &Portal, state: &PanelState) -> Vec<(String, Value)> {
    Roster::new(state)
        .agents(&shape::projects(portal))
        .into_iter()
        .map(|agent| (agent.id.clone(), json!(agent)))
        .collect()
}

fn read(portal: &Portal, ask: &Ask) -> Result<Reply, Refusal> {
    let state = live(portal)?;
    let projects = shape::projects(portal);
    let roster = Roster::new(&state);
    if let Some(id) = ask.id {
        return one(&roster, portal, &state, id, &projects);
    }
    let mut agents = roster.agents(&projects);
    if let Some(key) = ask.project {
        agents.retain(|agent| agent.project == key);
    }
    Ok(Reply::Json(
        json!({ "agents": agents, "projects": projects }),
    ))
}

fn line(portal: &Portal, project: &Project) -> String {
    let Some(state) = portal.feed.now() else {
        return String::new();
    };
    let here = |lane: &&LaneInfo| {
        !lane.state.is_settled() && project_key(lane, std::slice::from_ref(project)) == project.key
    };
    let lanes = state.lanes.as_deref().unwrap_or_default();
    let (stuck, working): (Vec<&LaneInfo>, Vec<&LaneInfo>) = lanes
        .iter()
        .filter(here)
        .partition(|lane| shown_state(lane) == "stuck");
    match (working.len(), stuck.len()) {
        (0, 0) => String::new(),
        (working, 0) => format!("{working} working"),
        (working, stuck) => format!("{working} working, {stuck} stuck"),
    }
}

fn find(portal: &Portal, query: &str) -> Vec<Hit> {
    let Some(state) = portal.feed.now() else {
        return Vec::new();
    };
    let query = query.to_lowercase();
    Roster::new(&state)
        .agents(&shape::projects(portal))
        .into_iter()
        .filter(|agent| {
            agent.name.to_lowercase().contains(&query) || agent.job.to_lowercase().contains(&query)
        })
        .map(|agent| Hit {
            kind: "agent",
            title: agent.job,
            sub: format!("{}: {}", agent.name, agent.doing),
            link: format!("#agents/{}", agent.id),
        })
        .collect()
}

// ---------- one agent ----------

/// What an agent's session file says about its work. It is read on from `offset`, so an open drawer reads
/// only what was written since the last look.
#[derive(Default, Clone)]
struct Story {
    offset: u64,
    /// The agent's own checklist, as it last stood.
    list: Vec<Step>,
    /// What each tool call was for, oldest first.
    calls: Vec<String>,
    said: String,
    report: String,
}

#[derive(Clone, Serialize)]
struct Step {
    text: String,
    state: &'static str,
}

fn one(
    roster: &Roster,
    portal: &Portal,
    state: &PanelState,
    id: &str,
    projects: &[Project],
) -> Result<Reply, Refusal> {
    let lane =
        roster.by_id.get(id).copied().ok_or_else(|| {
            Refusal::Missing("That agent is not in the list any more.".to_owned())
        })?;
    let ended = lane.state.is_settled();
    let (story, problem) = if roster.replaced_by.contains_key(id) {
        // The retry continues the same transcript.
        (Story::default(), None)
    } else {
        match roster.transcripts.get(id) {
            Some(path) => match story(path) {
                Ok(story) => (story, None),
                Err(error) if error.kind() == io::ErrorKind::NotFound => archived(portal, path, ended),
                Err(error) => (
                    Story::default(),
                    Some(format!("Its steps could not be read: {}.", error.kind())),
                ),
            },
            None => (Story::default(), None),
        }
    };
    let mut steps = if story.list.is_empty() {
        let last = story.calls.len().saturating_sub(1);
        story
            .calls
            .into_iter()
            .enumerate()
            .map(|(at, text)| Step {
                text,
                state: if at == last && !ended { "now" } else { "done" },
            })
            .collect()
    } else {
        story.list
    };
    for step in &mut steps {
        step.text = super::words::summary(&without_addresses(&step.text), super::words::TITLE);
    }
    let mut helpers: Vec<&LaneInfo> = roster
        .lanes
        .iter()
        .copied()
        .filter(|&helper| roster.parent(helper) == Some(id))
        .collect();
    helpers.sort_by_key(|helper| helper.state.is_settled());
    let helpers: Vec<Agent> = helpers
        .into_iter()
        .map(|helper| roster.agent(helper, Some(id), projects))
        .collect();
    let result = if !ended {
        String::new()
    } else if story.report.is_empty() {
        lane.report.clone().unwrap_or_default()
    } else {
        story.report
    };
    let agent = roster.agent(lane, None, projects);
    let latest = roster.attempts.latest(id);
    let attempt_state = if latest.is_some() {
        "started"
    } else if roster.attempts.unclear(id) {
        "unclear"
    } else {
        "never"
    };
    let attempts: Vec<Agent> = roster
        .attempts
        .chain(id)
        .iter()
        .filter_map(|id| roster.by_id.get(id.as_str()).copied())
        .map(|lane| roster.agent(lane, None, projects))
        .collect();
    Ok(Reply::Json(json!({
        "agent": agent,
        "attempts": { "state": attempt_state, "latest": latest, "lanes": attempts },
        "request": {
            "text": agent.job,
            "link": chat::link_for_session(portal, state, lane.session.as_deref()),
        },
        "steps": steps,
        "problem": problem,
        "helpers": helpers,
        "said": without_addresses(&story.said),
        "result": without_addresses(&result),
        "details": {
            "id": lane.id,
            "role": lane.seat,
            "runbook": lane.playbook,
            "model": lane.model,
            "thinking": lane.thinking,
            "tokens": lane.tokens,
            "costMicros": lane.cost_micros,
            "machine": lane.host,
            "started": lane.started_ms,
            "ended": lane.settled_ms,
            "branch": lane.branch,
            "commit": lane.head,
        },
    })))
}

static STORIES: Mutex<BTreeMap<PathBuf, Story>> = Mutex::new(BTreeMap::new());

fn locked<T>(cell: &Mutex<T>) -> MutexGuard<'_, T> {
    cell.lock().unwrap_or_else(PoisonError::into_inner)
}

fn story(path: &Path) -> io::Result<Story> {
    let mut stories = locked(&STORIES);
    let story = stories.entry(path.to_owned()).or_default();
    let mut file = File::open(path)?;
    if file.metadata()?.len() < story.offset {
        *story = Story::default();
    }
    file.seek(SeekFrom::Start(story.offset))?;
    let mut new = Vec::new();
    file.read_to_end(&mut new)?;
    // A line still being written is left for the next read.
    let whole = new
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    for line in new[..whole].split(|byte| *byte == b'\n') {
        if let Some(message) = message(line) {
            story.take(&message);
        }
    }
    story.offset += whole as u64;
    Ok(story.clone())
}

/// The steps of a transcript file that is gone, from the messages the archive holds for it. Read-only.
fn archived(portal: &Portal, path: &Path, ended: bool) -> (Story, Option<String>) {
    match frank_panel_tabs::portal::posts::archived_rows(&portal.agent_dir, &path.to_string_lossy()) {
        Ok(rows) if rows.is_empty() => {
            let problem = ended.then(|| "No steps are stored for this agent.".to_owned());
            (Story::default(), problem)
        }
        Ok(rows) => {
            let mut story = Story::default();
            for row in rows {
                match row.role.as_str() {
                    "user" => {}
                    "assistant" => {
                        let text = row.text.trim();
                        if !text.is_empty() {
                            text.clone_into(&mut story.said);
                        }
                    }
                    // A tool row's text is its output: the step is the command it ran.
                    _ => {
                        if let Some(command) = row.command.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
                            story.calls.push(command.to_owned());
                        }
                    }
                }
            }
            (story, None)
        }
        Err(_) if !ended => (Story::default(), None),
        Err(error) => (
            Story::default(),
            Some(format!("Its stored steps could not be read: {error:#}.")),
        ),
    }
}

/// The message a session line holds, `None` for any other kind of line.
fn message(line: &[u8]) -> Option<Value> {
    if !line.starts_with(br#"{"type":"message""#) {
        return None;
    }
    let mut entry: Value = serde_json::from_slice(line).ok()?;
    Some(entry.get_mut("message")?.take())
}

impl Story {
    fn take(&mut self, message: &Value) {
        match message["role"].as_str() {
            Some("toolResult") if message["toolName"] == "todo" => {
                if let Some(phases) = message["details"]["phases"].as_array() {
                    self.list = phases
                        .iter()
                        .filter_map(|phase| phase["tasks"].as_array())
                        .flatten()
                        .filter_map(checklist_step)
                        .collect();
                }
            }
            Some("assistant") => {
                for block in message["content"].as_array().into_iter().flatten() {
                    self.take_block(block);
                }
            }
            _ => {}
        }
    }

    fn take_block(&mut self, block: &Value) {
        match block["type"].as_str() {
            Some("text") => {
                let text = block["text"].as_str().unwrap_or_default().trim();
                if !text.is_empty() {
                    text.clone_into(&mut self.said);
                }
            }
            Some("toolCall") => {
                let args = &block["arguments"];
                let tool = block["name"].as_str().unwrap_or_default();
                if tool == "yield" {
                    if let Some(report) = args["report"].as_str() {
                        report.clone_into(&mut self.report);
                    }
                } else if tool != "todo"
                    && let Some(why) = args["intent"].as_str().map(sentence)
                    && self.calls.last() != Some(&why)
                {
                    self.calls.push(why);
                }
            }
            _ => {}
        }
    }
}

fn checklist_step(task: &Value) -> Option<Step> {
    let state = match task["status"].as_str()? {
        "completed" => "done",
        "in_progress" => "now",
        "abandoned" => return None,
        _ => "todo",
    };
    Some(Step {
        text: task["content"].as_str()?.to_owned(),
        state,
    })
}

// ---------- the job in plain words ----------

/// Each lane's goal once its first message was read, `None` when that message names none.
static GOALS: Mutex<BTreeMap<String, Option<String>>> = Mutex::new(BTreeMap::new());

fn goal(lane: &str, path: &Path) -> Option<String> {
    let mut goals = locked(&GOALS);
    if let Some(known) = goals.get(lane) {
        return known.clone();
    }
    let found = goal_in(&first_order(path)?);
    goals.insert(lane.to_owned(), found.clone());
    found
}

/// The goal line of the agent whose session file is at `path`, as `goal` gives it, for a finished job's post. `goal_in`
/// already returns `sentence`'s words, so the goal is not passed through it again.
pub(super) fn goal_of(path: &Path) -> Option<String> {
    goal_in(&first_order(path)?)
}

/// The first message the agent was given, `None` until its session file holds one.
fn first_order(path: &Path) -> Option<String> {
    let mut reader = BufReader::new(File::open(path).ok()?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            return None;
        }
        let Some(message) = message(&line) else {
            continue;
        };
        if message["role"] != "user" {
            continue;
        }
        return Some(match &message["content"] {
            Value::String(text) => text.clone(),
            blocks => blocks
                .as_array()?
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        });
    }
}

/// The first sentence of the order's goal: `Goal: …`, `Goal (why): …`, or the line under a `# Goal` heading.
/// The runbook pasted into an order is skipped, since it has goals of its own.
fn goal_in(order: &str) -> Option<String> {
    let mut in_runbook = false;
    let mut under_heading = false;
    for line in order.lines() {
        let line = line.trim();
        if line == "<playbook>" || line == "</playbook>" {
            in_runbook = line == "<playbook>";
            continue;
        }
        if in_runbook || line.is_empty() {
            continue;
        }
        if under_heading {
            return Some(sentence(line));
        }
        // An order may put its goal on the line that names the agent's role.
        let line = line
            .strip_prefix("You are the ")
            .and_then(|role| role.split_once(" seat. "))
            .map_or(line, |(_, rest)| rest);
        let bare = line.trim_start_matches(['#', '*', ' ']);
        let Some(rest) = bare
            .get(..4)
            .filter(|word| word.eq_ignore_ascii_case("goal"))
            .map(|_| &bare[4..])
        else {
            continue;
        };
        let rest = rest.trim_matches(['*', ' ']);
        let text = if rest.starts_with('(') {
            rest.split_once("):").map(|(_, text)| text)
        } else {
            rest.strip_prefix(':')
        };
        match text.map(|text| text.trim_matches(['*', ' '])) {
            Some(text) if !text.is_empty() => return Some(sentence(text)),
            _ => under_heading = rest.is_empty() || rest == ":",
        }
    }
    None
}

/// The first sentence, with a capital and no full stop.
fn sentence(text: &str) -> String {
    let text = text.trim();
    let text = text.split_once(". ").map_or(text, |(first, _)| first);
    let text = without_addresses(&text.trim_end_matches('.').replace('`', ""));
    let text = super::words::summary(&text, super::words::TITLE);
    let mut letters = text.chars();
    letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default()
}

/// The kind of work and the agent's name as words, for one whose order names no goal.
fn work(seat: &str, name: &str) -> String {
    let kind = match seat {
        "explorer" | "researcher" => "Looks up",
        "reviewer" => "Reviews",
        "verifier" => "Tries out",
        "planner" => "Plans",
        "docs-keeper" => "Updates the docs",
        _ => return words(name),
    };
    format!("{kind}: {}", words(name))
}

/// `PriorArt-37` as `Prior art`: an agent's name as words, for one whose order names no goal.
fn words(name: &str) -> String {
    let name = name
        .rsplit_once('-')
        .filter(|(_, number)| number.bytes().all(|byte| byte.is_ascii_digit()))
        .map_or(name, |(name, _)| name);
    let mut out = String::new();
    let mut after_small = false;
    for letter in name.chars() {
        if letter == '-' || letter == '_' {
            out.push(' ');
            after_small = false;
            continue;
        }
        if letter.is_uppercase() && after_small {
            out.push(' ');
        }
        after_small = letter.is_lowercase() || letter.is_ascii_digit();
        if out.is_empty() {
            out.extend(letter.to_uppercase());
        } else {
            out.extend(letter.to_lowercase());
        }
    }
    out
}

// ---------- one lane in plain words ----------

fn name(lane: &LaneInfo) -> &str {
    attempts::name(lane).unwrap_or("Agent")
}

/// The key of the project whose folder the lane works in, empty when it is in none of them.
fn project_key(lane: &LaneInfo, projects: &[Project]) -> String {
    lane.project
        .as_deref()
        .and_then(|folder| shape::project_of(projects, folder))
        .map(|project| project.key.clone())
        .unwrap_or_default()
}

fn shown_state(lane: &LaneInfo) -> &'static str {
    match lane.state.as_str() {
        "completed" => "done",
        "failed" | "budget" => "failed",
        "cancelled" => "stopped",
        "running" => match lane.activity {
            Some(
                LaneActivity::Working { job: Some(_) }
                | LaneActivity::WaitingChildren { .. }
                | LaneActivity::QueuedBuildSlot { .. }
                | LaneActivity::WaitingProvider { .. }
                | LaneActivity::WaitingUser,
            ) => "waiting",
            Some(
                LaneActivity::Building { .. } | LaneActivity::Gating { .. } | LaneActivity::Landing,
            ) => "working",
            _ if lane.wait_reason.is_some() => "waiting",
            _ if lane.stalled => "stuck",
            _ => "working",
        },
        _ => "stuck",
    }
}

/// What the agent does now, or why it ended badly. It holds no clock, so the row changes only when this does.
fn doing(lane: &LaneInfo) -> String {
    match lane.state.as_str() {
        "running" => {}
        "completed" => return "Finished".to_owned(),
        "cancelled" => return "Stopped".to_owned(),
        "budget" => return "It used up its time or money before it finished".to_owned(),
        "failed" => {
            return lane.error.as_deref().map_or_else(
                || "It ended without a result".to_owned(),
                |error| sentence(error.lines().next().unwrap_or_default()),
            );
        }
        _ => return "Frank has lost track of it".to_owned(),
    }
    match &lane.activity {
        Some(LaneActivity::Working { job: Some(job) }) => match job.what.as_deref() {
            Some("message") => "Waiting for a message".to_owned(),
            Some("sleeping") => "Waiting before it looks again".to_owned(),
            None | Some("job") => "Waiting for something it started".to_owned(),
            Some(what) => format!("Waiting for its {what}"),
        },
        Some(LaneActivity::WaitingChildren { children }) if children.len() == 1 => {
            "Waiting for a helper".to_owned()
        }
        Some(LaneActivity::WaitingChildren { .. }) => "Waiting for its helpers".to_owned(),
        Some(LaneActivity::QueuedBuildSlot {
            ahead,
            gate,
            reason,
        }) => {
            let work = if *gate { "run its checks" } else { "build" };
            match (ahead, reason) {
                (0, None) => format!("Next in line to {work}"),
                (0, Some(reason)) => format!("Waiting to {work}: {reason}"),
                (_, None) => format!("Waiting to {work}, {ahead} ahead of it"),
                (_, Some(reason)) => format!("Waiting to {work}, {ahead} ahead of it: {reason}"),
            }
        }
        Some(LaneActivity::Building { machine, .. }) => match machine {
            Some(machine) => format!("Building on {machine}"),
            None => "Building".to_owned(),
        },
        Some(LaneActivity::Gating { .. }) => "Running the checks".to_owned(),
        Some(LaneActivity::Landing) => "Adding its work to the project".to_owned(),
        Some(LaneActivity::WaitingProvider { .. }) => {
            "The model did not answer, trying again".to_owned()
        }
        Some(LaneActivity::WaitingUser) => "Waiting for your answer".to_owned(),
        Some(LaneActivity::Working { job: None }) | None if lane.wait_reason.is_some() => {
            "Waiting for its turn".to_owned()
        }
        Some(LaneActivity::Working { job: None }) | None if lane.stalled => {
            "Nothing has come from it for a while".to_owned()
        }
        Some(LaneActivity::Working { job: None }) | None => lane
            .last_tool
            .as_ref()
            .and_then(|tool| tool.args.get("intent"))
            .and_then(Value::as_str)
            .map_or_else(|| "Thinking".to_owned(), sentence),
    }
}

/// `anthropic/claude-opus-5-6` as `Opus 5.6`.
fn model_name(model: &str) -> String {
    let model = model.rsplit('/').next().unwrap_or(model);
    let mut out = String::new();
    let mut after_number = false;
    for part in model.split('-').filter(|part| *part != "claude") {
        let number = part.starts_with(|first: char| first.is_ascii_digit());
        if !out.is_empty() {
            out.push(if number && after_number { '.' } else { ' ' });
        }
        if part == "gpt" {
            out.push_str("GPT");
        } else {
            let mut letters = part.chars();
            out.extend(letters.next().into_iter().flat_map(char::to_uppercase));
            out.push_str(letters.as_str());
        }
        after_number = number;
    }
    out
}

/// The count as the page prints it, so a reply that adds a few tokens changes no row.
fn shown_tokens(tokens: u64) -> u64 {
    let step = if tokens < 1_000_000 { 1_000 } else { 100_000 };
    tokens / step * step
}

/// The text with every e-mail address taken out: an account's name never goes to the page.
fn without_addresses(text: &str) -> String {
    text.split_inclusive(char::is_whitespace)
        .map(|word| {
            let bare = word.trim_end();
            let address = bare.split_once('@').is_some_and(|(user, host)| {
                user.ends_with(|last: char| last.is_ascii_alphanumeric()) && host.contains('.')
            });
            if address {
                format!("(an account){}", &word[bare.len()..])
            } else {
                word.to_owned()
            }
        })
        .collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

// ---------- tell and stop ----------

fn field<'a>(say: &Say<'a>, key: &str) -> Result<&'a str, Refusal> {
    say.body[key]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| Refusal::Bad(format!("The {key} is missing.")))
}

fn shown_name(state: &PanelState, id: &str) -> Result<String, Refusal> {
    state
        .lanes
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find(|lane| lane.id == id)
        .map(|lane| name(lane).to_owned())
        .ok_or_else(|| Refusal::Missing("That agent is not in the list any more.".to_owned()))
}

fn tell(portal: &Portal, say: &Say) -> Result<Value, Refusal> {
    let id = field(say, "id")?;
    let text = field(say, "text")?;
    let name = shown_name(live(portal)?.as_ref(), id)?;
    portal
        .daemon
        .call(Op::LaneSend(LaneSend {
            lane: id.to_owned(),
            text: text.to_owned(),
        }))
        .map_err(|refusal| plain_refusal(refusal, &name))?;
    Ok(json!({ "ok": true, "said": format!("{name} has it.") }))
}

/// The daemon's refusal in his words. Its own texts name lanes and commands.
fn plain_refusal(refusal: Refusal, name: &str) -> Refusal {
    let text = match &refusal {
        Refusal::Bad(text) | Refusal::Missing(text) => text,
        Refusal::Down(_) => return refusal,
    };
    if text.contains("is still starting") {
        Refusal::Bad(format!(
            "{name} is still starting. Send it again in a moment."
        ))
    } else if text.contains("daemon is paused") {
        Refusal::Down("Frank is paused, so nothing was sent.".to_owned())
    } else if ["is not running", "is archived", "unknown lane"]
        .iter()
        .any(|ended| text.contains(ended))
    {
        Refusal::Missing(format!("{name} has already ended, so it did not get this."))
    } else {
        refusal
    }
}

/// Stops the agent and its helpers, then asks the daemon how the agent ended: a stop that comes after the
/// end is accepted and changes nothing, so its reply alone does not say.
fn stop(portal: &Portal, say: &Say) -> Result<Value, Refusal> {
    let id = field(say, "id")?;
    let state = live(portal)?;
    let name = shown_name(&state, id)?;
    let helpers = Roster::new(&state).running_under(id);
    portal.daemon.call(Op::LaneCancel(LaneCancel {
        lane: id.to_owned(),
        session: None,
    }))?;
    let reply = portal.daemon.call(Op::Lanes(Lanes {
        lane: Some(id.to_owned()),
        running_or_under: None,
    }))?;
    let ended = match &reply {
        ServerMsg::Lanes { lanes, .. } => lanes.first().map(|lane| lane.state.as_str()),
        _ => None,
    };
    let with_helpers = match helpers {
        0 => String::new(),
        1 => " and its helper".to_owned(),
        many => format!(" and its {many} helpers"),
    };
    let said = match ended {
        Some("cancelled") => format!("Stopped {name}{with_helpers}."),
        Some("completed") => format!("{name} had already finished."),
        Some("failed" | "budget") => format!("{name} had already ended without finishing."),
        _ => return Err(Refusal::Bad(format!("{name} did not stop. Try again."))),
    };
    Ok(json!({ "ok": true, "state": ended, "said": said }))
}

//! What the Agents rows were built from. A publish whose inputs equal these has nothing new to draw,
//! so the rows are rebuilt when the lane data or a drawn age changes, not once a second.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use frank_chat_look::ChatLook;
use frank_panel_wire::{AgentInfo, LaneActivity, LaneInfo, SessionRowView, WhereRuns};

use super::{Root, Sources, Start};
use crate::tab_mode::lane_view;

/// Everything `rows` and `machine_rows` read, owned, so the next paint can tell whether any of it moved.
pub(super) struct Inputs {
    session: Option<String>,
    model: Option<String>,
    lanes: Vec<LaneInfo>,
    agents: Vec<AgentInfo>,
    roster: Vec<LaneInfo>,
    sessions: Vec<SessionRowView>,
    /// Whether the Waiting view is on, which decides the rows' feed words.
    waiting_view: bool,
    /// The machine glyphs the peer groups draw, from the where-it-runs line.
    where_runs: Option<WhereRuns>,
    /// The ages the rows draw (`drawn_ages`).
    ages: Vec<Age>,
    /// `lane_view::streams` for each lane, then each roster lane: whether its row carries the
    /// streaming reply.
    streams: Vec<bool>,
    /// The theme's `taskLastToolChars`, which cuts the rows' last tool call.
    last_tool_chars: usize,
}

impl Inputs {
    pub(super) fn of(
        root: &Root<'_>,
        sources: &Sources<'_>,
        where_runs: Option<&WhereRuns>,
        starts: &BTreeMap<String, Start>,
        now: DateTime<Utc>,
        look: &ChatLook,
    ) -> Self {
        Self {
            session: root.session.map(str::to_owned),
            model: root.model.map(str::to_owned),
            lanes: sources.lanes.to_vec(),
            agents: sources.agents.to_vec(),
            roster: sources.roster.to_vec(),
            sessions: sources.sessions.to_vec(),
            waiting_view: root.waiting_view,
            where_runs: where_runs.cloned(),
            ages: drawn_ages(starts, sources, now).collect(),
            streams: streams(sources).collect(),
            last_tool_chars: look.task_last_tool_chars,
        }
    }

    pub(super) fn are(
        &self,
        root: &Root<'_>,
        sources: &Sources<'_>,
        where_runs: Option<&WhereRuns>,
        starts: &BTreeMap<String, Start>,
        now: DateTime<Utc>,
        look: &ChatLook,
    ) -> bool {
        self.session.as_deref() == root.session
            && self.model.as_deref() == root.model
            && self.waiting_view == root.waiting_view
            && self.lanes == sources.lanes
            && self.agents == sources.agents
            && self.roster == sources.roster
            && self.sessions == sources.sessions
            && self.where_runs.as_ref() == where_runs
            && self.last_tool_chars == look.task_last_tool_chars
            && streams(sources).eq(self.streams.iter().copied())
            && drawn_ages(starts, sources, now).eq(self.ages.iter().copied())
    }
}

/// An age as a row writes it: whole seconds, or whole minutes.
#[derive(Clone, Copy, PartialEq)]
enum Age {
    Seconds(u64),
    Minutes(u64),
}

/// The age a Building or Gating row writes, in whole seconds since `since_ms`.
fn activity_age(since_ms: u64, now: DateTime<Utc>) -> u64 {
    (now.timestamp_millis() - since_ms as i64).max(0) as u64 / 1000
}

/// Every age the rows draw at `now`, in the order of `starts` and then of the feed's lists.
///
/// While any child runs, each held start counts, a settled one too, since a batch draws its oldest
/// member's age. It reads as the tab's `span_text` writes it: seconds under a minute, then minutes.
/// The Waiting view also draws the seconds of each build and gate run.
fn drawn_ages<'a>(
    starts: &'a BTreeMap<String, Start>,
    sources: &Sources<'a>,
    now: DateTime<Utc>,
) -> impl Iterator<Item = Age> + 'a {
    let running = starts.values().any(|start| start.running);
    let children = starts.values().filter(move |_| running).map(move |start| {
        let seconds = (now - start.at).num_seconds().max(0) as u64;
        if seconds < 60 {
            Age::Seconds(seconds)
        } else {
            Age::Minutes(seconds / 60)
        }
    });
    let waiting_view = sources.waiting_view;
    let activities = sources
        .lanes
        .iter()
        .chain(sources.roster)
        .filter_map(|lane| lane.activity.as_ref())
        .chain(
            sources
                .agents
                .iter()
                .filter_map(|agent| agent.activity.as_ref()),
        )
        .filter(move |_| waiting_view)
        .filter_map(move |activity| match activity {
            LaneActivity::Building { since_ms, .. } | LaneActivity::Gating { since_ms, .. } => {
                Some(Age::Seconds(activity_age(*since_ms, now)))
            }
            _ => None,
        });
    children.chain(activities)
}

fn streams<'a>(sources: &Sources<'a>) -> impl Iterator<Item = bool> + 'a {
    sources
        .lanes
        .iter()
        .chain(sources.roster)
        .map(|lane| lane_view::streams(&lane.id))
}

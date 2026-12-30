//! One built row per lane, so a rebuild formats only the rows whose own records moved.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use frank_panel_wire::{AgentInfo, LaneInfo};
use frank_sidebar::OrchestratedAgentSnapshot;

use crate::tab_mode::lane_view;

/// The rows `child_row` and `roster_row` built, keyed by lane id. A row is held as built, before the
/// publish stamps its peer start, root parent or activity word on the copy it takes.
#[derive(Default)]
pub(super) struct RowCache {
    /// The theme's `taskLastToolChars` the held rows were cut at.
    last_tool_chars: usize,
    rows: HashMap<String, Cached>,
}

/// A row and everything its builder read besides the lane id.
struct Cached {
    /// Built by `child_row`, not `roster_row`.
    child: bool,
    lane: Option<LaneInfo>,
    agent: Option<AgentInfo>,
    start: Option<DateTime<Utc>>,
    /// `lane_view::streams` for the lane.
    streams: bool,
    row: OrchestratedAgentSnapshot,
}

impl RowCache {
    /// Drops every row when the cut of the last tool call moved.
    pub(super) fn cut_at(&mut self, last_tool_chars: usize) {
        if self.last_tool_chars != last_tool_chars {
            self.rows.clear();
            self.last_tool_chars = last_tool_chars;
        }
    }

    /// The row for `id`: the held one while its inputs are unchanged, else the one `build` makes.
    pub(super) fn row(
        &mut self,
        id: &str,
        child: bool,
        lane: Option<&LaneInfo>,
        agent: Option<&AgentInfo>,
        start: Option<DateTime<Utc>>,
        build: impl FnOnce() -> OrchestratedAgentSnapshot,
    ) -> OrchestratedAgentSnapshot {
        let streams = lane.is_some_and(|lane| lane_view::streams(&lane.id));
        if let Some(held) = self.rows.get(id)
            && held.child == child
            && held.start == start
            && held.streams == streams
            && held.lane.as_ref() == lane
            && held.agent.as_ref() == agent
        {
            return held.row.clone();
        }
        let row = build();
        self.rows.insert(
            id.to_owned(),
            Cached {
                child,
                lane: lane.cloned(),
                agent: agent.cloned(),
                start,
                streams,
                row: row.clone(),
            },
        );
        row
    }

    /// Drops the rows of lanes the tab no longer lists.
    pub(super) fn retain(&mut self, live: &HashSet<&str>) {
        self.rows.retain(|id, _| live.contains(id.as_str()));
    }
}

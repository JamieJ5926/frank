//! Which lanes the chat's panel lists, and the lane each is drawn under: the one rule Home and the Agents tab use.

use std::collections::{BTreeSet, HashMap, HashSet};

use frank_types::LaneState;

use crate::LaneInfo;
use crate::attempts::Attempts;

/// The longest a finished lane stays on the panels after it settles: the web Agents page's bound, which the
/// chat's Home and Agents rows and its Inbox Done part share.
pub const SETTLED_LIST_MS: u64 = 24 * 60 * 60 * 1000;

/// One lane the panel lists.
#[derive(Debug, Clone, Copy)]
pub struct ListedLane<'a> {
    pub lane: &'a LaneInfo,
    /// The lane its row is drawn under, which is not `lane.parent` once that parent was taken over or left the
    /// list. `None` for a top-level row.
    pub parent: Option<&'a str>,
}

/// The lanes the panel lists at `now` (unix ms), in feed order. A running lane always is. A finished one is while
/// its result is still needed: a failure until a later attempt starts or `opened` holds it, any other end until
/// the launcher has the result. No finished lane is listed past `SETTLED_LIST_MS`, above a running lane, or once
/// the lane above it finished. The lanes of a revive chain are listed or left out together, because the Agents
/// tree draws the newest from all of them.
pub fn listed_lanes<'a>(
    lanes: &'a [LaneInfo],
    opened: &BTreeSet<String>,
    now: u64,
) -> Vec<ListedLane<'a>> {
    let rule = Rule::new(lanes, opened, now);
    lanes
        .iter()
        .filter(|&lane| rule.lists(lane))
        .map(|lane| ListedLane {
            lane,
            parent: rule.drawn_under(lane),
        })
        .collect()
}

/// The key an opened failure is kept under: the lane and the settle time of the run that failed. A revive re-arms
/// the same lane ID, and its next run settles at a new time, so its failure is not the one that was opened.
pub fn opened_key(lane: &str, settled_ms: Option<u64>) -> String {
    format!("{lane}@{}", settled_ms.unwrap_or_default())
}

/// The newest lane of the revive chain `id` belongs to; `successor` holds each replaced lane's revive. Each step
/// follows one revive, so the walk is at most as long as the map.
pub fn newest<'a>(successor: &HashMap<&'a str, &'a str>, id: &'a str) -> &'a str {
    let mut id = id;
    for _ in 0..successor.len() {
        match successor.get(id) {
            Some(next) => id = *next,
            None => break,
        }
    }
    id
}

/// One feed's lanes, indexed for the rule.
struct Rule<'a, 'o> {
    by_id: HashMap<&'a str, &'a LaneInfo>,
    /// Each lane a revive replaced, keyed by that lane and valued by the lane that revived it.
    successor: HashMap<&'a str, &'a str>,
    attempts: Attempts,
    /// The lanes with a running lane anywhere below them.
    above_running: HashSet<&'a str>,
    /// The failures the user has opened.
    opened: &'o BTreeSet<String>,
    now: u64,
}

impl<'a, 'o> Rule<'a, 'o> {
    fn new(lanes: &'a [LaneInfo], opened: &'o BTreeSet<String>, now: u64) -> Self {
        let mut rule = Self {
            by_id: lanes.iter().map(|lane| (lane.id.as_str(), lane)).collect(),
            successor: lanes
                .iter()
                .filter_map(|lane| Some((lane.revived_from.as_deref()?, lane.id.as_str())))
                .collect(),
            attempts: Attempts::new(lanes),
            above_running: HashSet::new(),
            opened,
            now,
        };
        for lane in lanes.iter().filter(|lane| !lane.state.is_settled()) {
            let mut above = rule.parent(lane);
            // A lane already in the set has its own parents in it, so a cycle ends here too.
            while let Some(id) = above
                && rule.above_running.insert(id)
            {
                above = rule.by_id.get(id).and_then(|&lane| rule.parent(lane));
            }
        }
        rule
    }

    /// The lane that does the work of `id` now: its latest attempt when one took over, as the newest lane of that
    /// one's revive chain.
    fn current(&self, id: &'a str) -> &'a str {
        let latest = self
            .attempts
            .latest(id)
            .and_then(|latest| self.by_id.get(latest))
            .map_or(id, |lane| lane.id.as_str());
        newest(&self.successor, latest)
    }

    /// The lane `lane` sits under now. It can name a lane that is not in the feed.
    fn parent(&self, lane: &'a LaneInfo) -> Option<&'a str> {
        lane.parent.as_deref().map(|parent| self.current(parent))
    }

    fn lists(&self, lane: &'a LaneInfo) -> bool {
        // A lane a revive replaced goes with the newest lane of its chain.
        let last = newest(&self.successor, lane.id.as_str());
        let lane = self.by_id.get(last).copied().unwrap_or(lane);
        // The chat's own row is the one that can read settled with no settle time: it is no finished job.
        if !lane.state.is_settled() || lane.settled_ms.is_none() {
            return true;
        }
        if !lane.listed_at(self.now) || self.above_running.contains(lane.id.as_str()) {
            return false;
        }
        // The launcher has the result once the lane is delivered. A failure it has not read stays until it is
        // opened or a later attempt takes it over, whatever its parent did.
        if lane.delivered
            && let Some(parent) = self.parent(lane)
            && self.by_id.get(parent).is_none_or(|parent| parent.state.is_settled())
        {
            return false;
        }
        match lane.state {
            LaneState::Failed | LaneState::Budget => {
                self.attempts.latest(&lane.id).is_none()
                    && !self.opened.contains(&opened_key(&lane.id, lane.settled_ms))
            }
            _ => !lane.delivered,
        }
    }

    /// The nearest listed lane above `lane`. A parent the feed does not hold is kept as it is, since a chat can
    /// draw it.
    fn drawn_under(&self, lane: &'a LaneInfo) -> Option<&'a str> {
        let own = newest(&self.successor, lane.id.as_str());
        let mut above = self.parent(lane)?;
        // At most one step per lane, so a parent cycle ends here.
        for _ in 0..self.by_id.len() {
            let Some(&parent) = self.by_id.get(above) else {
                return Some(above);
            };
            if above != own && self.lists(parent) {
                return Some(above);
            }
            above = self.parent(parent)?;
        }
        None
    }
}

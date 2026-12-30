//! Budget clamping down a lane's ancestry, and the lane/tree forecast rows the daemon reports.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use frank_rpc::protocol::{ForecastRow, LaneBudget};

use super::budget::{Budget, BudgetRemainder};
use super::registry::{Lane, LaneState};
use super::{Orch, lane_seq};

/// Subtree spend totals over every known row (the roster and the archive, the roster winning), kept
/// as lanes are admitted and spend. A lane leaves the session tree when it settles, and its
/// descendants may run on as orphans under its id, so the totals follow the rows' parent links.
#[derive(Default)]
pub(super) struct SubtreeSpend {
    nodes: BTreeMap<String, Node>,
    /// Parent ids some node names that are not known.
    missing: BTreeSet<String>,
    /// The known ids with a USD cap that some known row names as its parent, in admission order.
    leads: BTreeSet<(Option<u64>, String)>,
}

struct Node {
    parent: Option<String>,
    price: u64,
    cap: Option<u64>,
    /// The price of every known row whose parent chain, the row itself first, reaches this one.
    total: Cell<u64>,
}

impl SubtreeSpend {
    /// The node of `id` and each known node up its parent chain, each once.
    fn chain<'a>(&'a self, id: &str) -> impl Iterator<Item = &'a Node> {
        let mut cursor = self.nodes.get_key_value(id);
        let mut seen = BTreeSet::new();
        std::iter::from_fn(move || {
            let (id, node) = cursor?;
            if !seen.insert(id.as_str()) {
                return None;
            }
            cursor = node
                .parent
                .as_deref()
                .and_then(|parent| self.nodes.get_key_value(parent));
            Some(node)
        })
    }

    /// Record what `id`'s parent link makes of the parent: a lead, or a missing row.
    fn link(&mut self, id: &str) {
        let Some(parent) = self.nodes.get(id).and_then(|node| node.parent.as_deref()) else {
            return;
        };
        match self.nodes.get(parent) {
            Some(node) if node.cap.is_some() => {
                self.leads.insert((lane_seq(parent), parent.to_owned()));
            }
            Some(_) => {}
            None => {
                self.missing.insert(parent.to_owned());
            }
        }
    }

    /// Add `id`'s price to every node on its chain.
    fn charge(&self, id: &str) {
        let Some(price) = self.nodes.get(id).map(|node| node.price) else {
            return;
        };
        for node in self.chain(id) {
            node.total.set(node.total.get().saturating_add(price));
        }
    }

    fn total(&self, id: &str) -> u64 {
        self.nodes.get(id).map_or(0, |node| node.total.get())
    }
}

/// An ancestor lane whose USD cap its subtree has spent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpentUsd {
    pub lane: String,
    pub spent_micros: u64,
    pub cap_micros: u64,
}

impl SpentUsd {
    /// The refusal a spawn or revive gets under this spent ancestor: the facts, then a `BLOCKED` line
    /// for the lane to stop on, then the next command an operator can paste. A new root lane has no
    /// parent, so no ancestor's cap bears on it, and its budget is the spent cap. Its `--task` is a whole
    /// writer brief that `task.briefCheck` admits under `--write`; it holds no single quote.
    pub fn refusal_message(&self) -> String {
        let lane = &self.lane;
        let spent = self.spent_micros as f64 / 1e6;
        let cap = self.cap_micros as f64 / 1e6;
        let cap_micros = self.cap_micros;
        format!(
            "tree budget spent: ancestor {lane} spent ${spent:.2} of its ${cap:.2} cap; not admitted\n\
             BLOCKED: stop this lane and report `BLOCKED tree budget spent` to your parent or operator, with what is done and what is left.\n\
             Next command, run in the repository checkout: a new root write lane with its own budget (no --parent, so no spent ancestor bears on it):\n\
             frank lane spawn --write --budget usdMicros={cap_micros} --task '# Goal\n\
             Finish the stopped work under {lane}.\n\
             # Target\n\
             The unfinished work of {lane}.\n\
             # Change\n\
             Run `frank lane show {lane} --report`, merge the branch that report names into your branch, then finish what it lists as left and commit it.\n\
             # Acceptance\n\
             - `git status --porcelain` prints nothing once the finished work is committed\n\
             metric: none the stopped work is committed on the new lane branch'"
        )
    }
}

impl Orch {
    /// The child's budget, clamped by every ancestor's remaining allowance, and the nearest ancestor
    /// whose USD cap its subtree has spent, with that spend and cap. One ancestor walk prices both.
    pub fn child_budget_and_spent(
        &self,
        parent: Option<&str>,
        requested: Budget,
    ) -> (Budget, Option<SpentUsd>) {
        let mut budget = requested;
        let mut spent_ancestor = None;
        let mut cursor = parent;
        while let Some(id) = cursor {
            let Some(lane) = self.lanes.get(id) else {
                break;
            };
            let usd_micros = lane.budget.max_usd_micros.map(|cap| {
                let spent = self.subtree_spend.total(&lane.id);
                if spent >= cap && spent_ancestor.is_none() {
                    spent_ancestor = Some(SpentUsd {
                        lane: lane.id.clone(),
                        spent_micros: spent,
                        cap_micros: cap,
                    });
                }
                cap.saturating_sub(spent)
            });
            budget = budget.clamped_to(self.remainder(lane, usd_micros));
            cursor = lane.parent.as_deref();
        }
        (budget, spent_ancestor)
    }

    /// The child's budget, clamped by every ancestor's remaining allowance.
    pub fn child_budget(&self, parent: Option<&str>, requested: Budget) -> Budget {
        self.child_budget_and_spent(parent, requested).0
    }

    /// What the ancestors of `row` leave it per axis, or a refusal when `set` asks for more than that.
    /// A running lane's caps count its spend so far, which its ancestors' subtree already holds, so that
    /// spend is added back; a stopped lane's next revive counts from zero.
    pub fn budget_room(
        &self,
        row: &Lane,
        running: bool,
        set: &LaneBudget,
    ) -> Result<Budget, String> {
        let mut room = self.child_budget(row.parent.as_deref(), Budget::default());
        if running {
            let spent = self.subtree_spend.total(&row.id);
            room.max_usd_micros = room.max_usd_micros.map(|left| left.saturating_add(spent));
        }
        let axes = [
            ("requests", set.max_requests, room.max_requests),
            ("inputTokens", set.max_input_tokens, room.max_input_tokens),
            ("outputTokens", set.max_output_tokens, room.max_output_tokens),
            ("usdMicros", set.max_usd_micros, room.max_usd_micros),
            ("wallSecs", set.max_wall_secs, room.max_wall.map(|wall| wall.as_secs())),
            (
                "accountUsage",
                set.max_account_usage.map(u64::from),
                room.max_account_usage.map(u64::from),
            ),
        ];
        for (key, asked, left) in axes {
            if let (Some(asked), Some(left)) = (asked, left)
                && asked > left
            {
                return Err(format!(
                    "lane {} cannot have {key}={asked}: the lanes above it leave it {left}; raise {} first",
                    row.id,
                    row.parent.as_deref().unwrap_or("its parent")
                ));
            }
        }
        Ok(room)
    }

    /// Put the caps `set` names on the lane's row, the rest unchanged. `room` is what its ancestors
    /// leave, the price cap of a lane asked to have none.
    pub fn set_budget(&mut self, id: &str, set: &LaneBudget, room: Budget) {
        let Some(row) = self.lanes.get_mut(id) else {
            return;
        };
        row.set_budget = LaneBudget {
            max_requests: set.max_requests.or(row.set_budget.max_requests),
            max_input_tokens: set.max_input_tokens.or(row.set_budget.max_input_tokens),
            max_output_tokens: set.max_output_tokens.or(row.set_budget.max_output_tokens),
            max_usd_micros: set.max_usd_micros.or(row.set_budget.max_usd_micros),
            max_wall_secs: set.max_wall_secs.or(row.set_budget.max_wall_secs),
            max_account_usage: set.max_account_usage.or(row.set_budget.max_account_usage),
        };
        let held = row.budget;
        row.budget = Budget {
            max_requests: set.max_requests.or(held.max_requests),
            max_input_tokens: set.max_input_tokens.or(held.max_input_tokens),
            max_output_tokens: set.max_output_tokens.or(held.max_output_tokens),
            max_usd_micros: match set.max_usd_micros {
                None => held.max_usd_micros,
                Some(0) => room.max_usd_micros,
                cap => cap,
            },
            max_wall: set.max_wall_secs.map(Duration::from_secs).or(held.max_wall),
            max_account_usage: set.max_account_usage.or(held.max_account_usage),
        };
        self.persist(id);
        // The subtree totals keep each lane's price cap.
        self.rebuild_spend();
    }

    /// The caps a revive of `from` runs under: `asked`, then what `frank lane budget` set on `from`.
    pub fn revive_budget(&self, from: &str, asked: Budget) -> Budget {
        let Some(row) = self.lane_or_archived(from) else {
            return asked;
        };
        let set = &row.set_budget;
        Budget {
            max_requests: asked.max_requests.or(set.max_requests),
            max_input_tokens: asked.max_input_tokens.or(set.max_input_tokens),
            max_output_tokens: asked.max_output_tokens.or(set.max_output_tokens),
            max_usd_micros: asked
                .max_usd_micros
                .or(set.max_usd_micros.filter(|cap| *cap > 0)),
            max_wall: asked
                .max_wall
                .or(set.max_wall_secs.map(Duration::from_secs)),
            max_account_usage: asked.max_account_usage.or(set.max_account_usage),
        }
    }

    /// The nearest ancestor of `parent` whose USD cap its subtree has spent, with that spend and cap.
    pub fn spent_usd_ancestor(&self, parent: Option<&str>) -> Option<SpentUsd> {
        self.child_budget_and_spent(parent, Budget::default()).1
    }

    /// A live row's price is in accounting; an archived row, gone from memory, keeps its recorded
    /// price.
    fn spend_node(&self, row: &Lane) -> Node {
        Node {
            parent: row.parent.clone(),
            price: match self.lanes.get(&row.id) {
                Some(_) => self.accounting.get(&row.id).cost_micros,
                None => row.cost_micros.unwrap_or(0),
            },
            cap: row.budget.max_usd_micros,
            total: Cell::new(0),
        }
    }

    /// Build the subtree totals again from every known row.
    pub(super) fn rebuild_spend(&mut self) {
        let mut spend = SubtreeSpend::default();
        let rows: Vec<_> = self.known_rows().collect();
        for row in &rows {
            spend.nodes.insert(row.id.clone(), self.spend_node(row));
        }
        for row in &rows {
            spend.link(&row.id);
            spend.charge(&row.id);
        }
        self.subtree_spend = spend;
    }

    /// Take a newly inserted row into the subtree totals.
    pub(super) fn admit_spend(&mut self, id: &str) {
        // A row already known, or one that known rows name as their parent, changes other chains.
        if self.subtree_spend.nodes.contains_key(id) || self.subtree_spend.missing.contains(id) {
            self.rebuild_spend();
            return;
        }
        let Some(row) = self.lanes.get(id) else {
            return;
        };
        let node = self.spend_node(row);
        self.subtree_spend.nodes.insert(id.to_owned(), node);
        self.subtree_spend.link(id);
        self.subtree_spend.charge(id);
    }

    /// Carry a roster lane's new price up its chain.
    pub(super) fn reprice_spend(&mut self, id: &str) {
        let price = self.accounting.get(id).cost_micros;
        let Some(node) = self.subtree_spend.nodes.get_mut(id) else {
            return;
        };
        let old = std::mem::replace(&mut node.price, price);
        if old == price {
            return;
        }
        for node in self.subtree_spend.chain(id) {
            node.total
                .set(node.total.get().saturating_sub(old).saturating_add(price));
        }
    }

    fn remainder(&self, lane: &Lane, usd_micros: Option<u64>) -> BudgetRemainder {
        let spent = self.accounting.get(&lane.id);
        let caps = lane.budget;
        BudgetRemainder {
            requests: caps.max_requests,
            input_tokens: caps
                .max_input_tokens
                .map(|max| max.saturating_sub(spent.input_tokens.unwrap_or(0))),
            output_tokens: caps
                .max_output_tokens
                .map(|max| max.saturating_sub(spent.output_tokens.unwrap_or(0))),
            // A lane's cap counts its whole subtree's spend, so a child's spend bears on every ancestor cap.
            usd_micros,
            wall: caps.max_wall,
            account_usage: caps.max_account_usage,
        }
    }

    /// One forecast row for each running lane with a USD cap, with its own spend, and one for
    /// each lane with descendants and a USD cap, with its subtree spend. `Accounting` keeps only
    /// running totals and no spend history, so every rate is 0 and `runs_out_secs` is `None`.
    pub fn forecast_rows(&self) -> Vec<ForecastRow> {
        let mut running = self.roster();
        running.sort_by_key(|lane| lane_seq(&lane.id));
        let mut out = Vec::new();
        for lane in running {
            if lane.state != LaneState::Running {
                continue;
            }
            let Some(cap) = lane.budget.max_usd_micros else {
                continue;
            };
            out.push(ForecastRow {
                kind: "lane".to_owned(),
                id: lane.id.clone(),
                spent_usd_micros: self.accounting.get(&lane.id).cost_micros,
                cap_usd_micros: cap,
                rate_usd_micros_per_hour: 0,
                runs_out_secs: None,
            });
        }
        for (_, id) in &self.subtree_spend.leads {
            let Some(node) = self.subtree_spend.nodes.get(id) else {
                continue;
            };
            let Some(cap) = node.cap else {
                continue;
            };
            out.push(ForecastRow {
                kind: "tree".to_owned(),
                id: id.clone(),
                spent_usd_micros: node.total.get(),
                cap_usd_micros: cap,
                rate_usd_micros_per_hour: 0,
                runs_out_secs: None,
            });
        }
        out
    }
}

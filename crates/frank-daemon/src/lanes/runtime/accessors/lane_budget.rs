//! `frank lane budget`: read a lane's caps, or set them on a running lane at once and on a stopped
//! lane for its next revive.

use std::collections::HashMap;

use frank_proc::process_groups::started_by;
use frank_proc::process_table::{ProcEntry, process_table};

use super::*;
use crate::lanes::runtime::children::task_parent_accepts;
use crate::lanes::runtime::spend::COST_AXIS;
use crate::orch::budget::Budget;
use crate::orch::registry::Lane;
use crate::transport::has_controlling_terminal;
use frank_rpc::commands::{entries::Op, lane_budget as wire};
use frank_rpc::protocol::{LANE_BUDGET, LaneBudget};

impl LaneRuntime {
    /// Sets the caps `set` names on `lane`, leaving the others, and returns its row with the caps in
    /// force. A `set` naming none only reads. `local` and `peer` are the connection's, from which
    /// [`calling_lanes`] works out who asks; `by` is the lane the client says it is, which can only
    /// narrow what the daemon found. A lane may set the caps of the lanes under it and never its own,
    /// and a caller the daemon cannot tell may only lower a cap.
    pub async fn set_budget(
        self: &Rc<Self>,
        lane: &str,
        set: &LaneBudget,
        by: Option<&str>,
        local: bool,
        peer: Option<u32>,
    ) -> Result<LaneRow, String> {
        let row = self
            .orch
            .borrow()
            .lane_or_archived(lane)
            .map(std::borrow::Cow::into_owned)
            .ok_or_else(|| format!("unknown lane {lane}"))?;
        if *set != LaneBudget::default() {
            // Before any await, while the calling process is still there.
            let caller = calling_lanes(local, peer);
            self.change_budget(&row, set, by, caller).await?;
        }
        self.shown_row(lane).await
    }

    /// The lane's row with the caps in force, the seat's own limits included.
    async fn shown_row(&self, lane: &str) -> Result<LaneRow, String> {
        let mut shown = match self.row(lane).await {
            Some(row) => row,
            None => self
                .archived_row(lane)
                .ok_or_else(|| format!("unknown lane {lane}"))?,
        };
        self.show_seat_limits(&mut shown);
        Ok(shown)
    }

    async fn change_budget(
        self: &Rc<Self>,
        row: &Lane,
        set: &LaneBudget,
        by: Option<&str>,
        caller: Result<Vec<String>, String>,
    ) -> Result<(), String> {
        let lane = row.id.as_str();
        let running = {
            let orch = self.orch.borrow();
            let found = caller.iter().flatten().map(String::as_str);
            if let Some(by) = found.chain(by).find(|by| !sits_under(&orch, row, by)) {
                return Err(format!(
                    "lane {by} may not set the budget of lane {lane}: only a lane above it, the root or an operator may"
                ));
            }
            let running = row.state == LaneState::Running || orch.held(lane);
            if !running && let Some(next) = orch.successor_anywhere(lane) {
                return Err(format!(
                    "{next} already resumes lane {lane}: set the budget of {next}"
                ));
            }
            running
        };
        let room = self.orch.borrow().budget_room(row, running, set)?;
        if let Err(why) = caller
            && raises(set, &self.shown_row(lane).await?.budget, room)
        {
            return Err(format!(
                "lane {lane}: no cap is raised, the daemon cannot tell who is calling: {why}. Run it from a terminal (over ssh, `ssh -t`) or a root chat; lowering a cap needs neither"
            ));
        }
        if let Some(remote) = &row.remote {
            let machine = &remote.row.machine;
            let Some(there) = remote.row.lane.clone() else {
                return Err(format!("lane {lane} has not started on {machine} yet"));
            };
            // `0` means no price cap of its own. The other machine does not know the lanes above
            // this one, so it gets what they leave, and never a `0` that would mean none.
            let mut budget = set.clone();
            if budget.max_usd_micros == Some(0)
                && let Some(left) = room.max_usd_micros
            {
                budget.max_usd_micros = Some(left.max(1));
            }
            let op = Op::LaneBudget(wire::SetLaneBudget {
                lane: there,
                budget,
                by: None,
            });
            match self.ask_if(machine, op, LANE_BUDGET).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Err(format!(
                        "the daemon on {machine} is an older build that cannot set a lane's budget"
                    ));
                }
                Err(error) => return Err(format!("{machine}: {error}")),
            }
        }
        // Read again: the lane spent on, and may have settled, while a machine answered.
        let before = {
            let mut orch = self.orch.borrow_mut();
            orch.restore(lane);
            let before = orch.lane(lane).map(|row| row.budget).unwrap_or_default();
            orch.set_budget(lane, set, room);
            before
        };
        let chat = self
            .live
            .borrow()
            .get(lane)
            .and_then(|live| live.chat.clone());
        if let Some(chat) = chat {
            let wall_before = chat.lane_wall_secs();
            self.apply_set_budget(lane, &chat);
            self.withdraw_warning(lane, &chat, before.max_usd_micros, wall_before);
        }
        Ok(())
    }

    /// Puts the request and wall caps `frank lane budget` set on `lane` on its chat, in place of the
    /// seat's own. The token and price caps are read off the row on every event.
    pub(in crate::lanes::runtime) fn apply_set_budget(&self, lane: &str, chat: &Chat) {
        let orch = self.orch.borrow();
        let Some(row) = orch.lane(lane) else {
            return;
        };
        if row.set_budget.max_requests.is_some() {
            let cap = row.budget.max_requests;
            chat.budget()
                .set_request_cap(cap.map(|cap| u32::try_from(cap).unwrap_or(u32::MAX)));
        }
        if row.set_budget.max_wall_secs.is_some() {
            chat.set_lane_wall_secs(row.budget.max_wall.map(|wall| wall.as_secs()));
        }
    }

    /// A lane told to hand over because a cap was nearly spent is told to carry on once that cap is
    /// raised. A warning it has not read yet is dropped instead. A lane that got none, or
    /// was also warned about a cap that still holds, is not steered.
    fn withdraw_warning(
        &self,
        lane: &str,
        chat: &Chat,
        usd_before: Option<u64>,
        wall_before: Option<u64>,
    ) {
        let raised = |before: Option<u64>, now: Option<u64>| {
            before.is_some_and(|before| now.is_none_or(|now| now > before))
        };
        let usd_now = self
            .orch
            .borrow()
            .lane(lane)
            .and_then(|row| row.budget.max_usd_micros);
        let (withdrawn, others): (Vec<&'static str>, bool) = {
            let mut counts = self.counts.borrow_mut();
            let Some(counts) = counts.get_mut(lane) else {
                return;
            };
            let withdrawn = [
                (COST_AXIS, raised(usd_before, usd_now)),
                (
                    budget::SpentKind::Wall.as_str(),
                    raised(wall_before, chat.lane_wall_secs()),
                ),
            ]
            .into_iter()
            .filter(|&(axis, raised)| raised && counts.budget_warned.remove(axis))
            .map(|(axis, _)| axis)
            .collect();
            (withdrawn, !counts.budget_warned.is_empty())
        };
        let (queued, _) = chat.queued_texts();
        let (unread, read): (Vec<String>, Vec<String>) = withdrawn
            .iter()
            .map(|axis| budget::grace_message(axis))
            .partition(|warning| queued.contains(warning));
        chat.clear_queued(&unread, &[]);
        if !unread.is_empty()
            && let Err(error) = chat.record_queued_steers()
        {
            eprintln!("frank-daemon: lane {lane}: steer record not refreshed after withdrawing a warning: {error}");
        }
        if read.is_empty() || others {
            return;
        }
        if let Err(error) = chat.steer(budget::RAISED_MESSAGE) {
            eprintln!("frank-daemon: lane {lane}: budget raise not queued: {error}");
        }
    }

    /// Puts the seat's own request and wall limits on a wire row that names none tighter, unless
    /// `frank lane budget` replaced them, so the row shows the caps the lane runs under.
    fn show_seat_limits(&self, row: &mut LaneRow) {
        let set = self
            .orch
            .borrow()
            .lane_or_archived(&row.lane)
            .map(|found| found.set_budget.clone())
            .unwrap_or_default();
        let generation = self.cached_held_generation();
        let Some(seat) = generation
            .seats
            .seats
            .iter()
            .find(|seat| seat.name == row.seat)
        else {
            return;
        };
        let tighter = |own: Option<u64>, seat: Option<u64>| match (own, seat) {
            (Some(own), Some(seat)) => Some(own.min(seat)),
            (own, seat) => own.or(seat),
        };
        if set.max_requests.is_none() {
            row.budget.max_requests =
                tighter(row.budget.max_requests, seat.requests.map(u64::from));
        }
        if set.max_wall_secs.is_none() {
            row.budget.max_wall_secs = tighter(row.budget.max_wall_secs, seat.wall_secs);
        }
    }
}

/// The lanes the calling process belongs to, none for the root and an operator, or why the daemon
/// cannot tell. A lane's process is one whose ancestors, this process excluded, include a group the
/// daemon started for a lane, released or not, so clearing the environment or claiming another
/// lane's id changes nothing. A caller outside those is the operator or the root when it descends
/// from this daemon through a shell it knows was started outside any lane (a root chat's shell), is
/// the ssh server carrying another machine's daemon, or has a controlling terminal. A process that
/// left its lane (`setsid`, a double fork) has none of these, and neither has a child of this
/// daemon whose starter it cannot tell, such as one from before a restart.
fn calling_lanes(local: bool, peer: Option<u32>) -> Result<Vec<String>, String> {
    // The TCP listener admits only a holder of this daemon's token: another machine's daemon.
    if !local {
        return Ok(Vec::new());
    }
    let Some(peer) = peer.and_then(|pid| i32::try_from(pid).ok()) else {
        return Err("the socket names no calling process".to_owned());
    };
    let table: HashMap<i32, ProcEntry> = process_table()
        .into_iter()
        .map(|entry| (entry.pid, entry))
        .collect();
    let Some(first) = table.get(&peer) else {
        return Err(format!("calling process {peer} is gone"));
    };
    let forwarded = first.comm.starts_with("sshd");
    let daemon = std::process::id() as i32;
    let mut lanes: Vec<String> = Vec::new();
    let mut terminal = false;
    let mut root_shell = false;
    let mut pid = peer;
    // Bounded, so a parent chain read while processes come and go cannot loop.
    for _ in 0..table.len() {
        if pid == daemon {
            if root_shell || !lanes.is_empty() {
                return Ok(lanes);
            }
            return Err(format!(
                "process {peer} descends from this daemon, but under no shell whose starter it knows"
            ));
        }
        let Some(entry) = table.get(&pid).filter(|_| pid > 1) else {
            break;
        };
        match started_by(pid, entry.pgid) {
            Some(Some(lane)) if !lanes.contains(&lane) => lanes.push(lane),
            Some(None) => root_shell = true,
            _ => {}
        }
        terminal |= has_controlling_terminal(pid);
        pid = entry.ppid;
    }
    if !lanes.is_empty() || forwarded || terminal {
        return Ok(lanes);
    }
    Err(format!(
        "process {peer} has no controlling terminal and does not descend from this daemon"
    ))
}

/// Whether `set` asks for more than any cap in `now`, the caps in force. A cap that is not there yet
/// is only ever lowered to; `usdMicros=0` asks for all `room` leaves, without bound when that is all.
fn raises(set: &LaneBudget, now: &LaneBudget, room: Budget) -> bool {
    let over = |asked: Option<u64>, now: Option<u64>| {
        asked.zip(now).is_some_and(|(asked, now)| asked > now)
    };
    let usd = set.max_usd_micros.map(|asked| match asked {
        0 => room.max_usd_micros.unwrap_or(u64::MAX),
        asked => asked,
    });
    over(set.max_requests, now.max_requests)
        || over(set.max_input_tokens, now.max_input_tokens)
        || over(set.max_output_tokens, now.max_output_tokens)
        || over(usd, now.max_usd_micros)
        || over(set.max_wall_secs, now.max_wall_secs)
        || over(
            set.max_account_usage.map(u64::from),
            now.max_account_usage.map(u64::from),
        )
}

/// Whether `row` sits under the lane `by`: `by`, or a lane it revives, is one of its ancestors.
fn sits_under(orch: &Orch, row: &Lane, by: &str) -> bool {
    if row.id == by {
        return false;
    }
    let mut above = row.parent.clone();
    // Bounded, so a bad parent link cannot loop.
    for _ in 0..=row.depth {
        let Some(id) = above else {
            return false;
        };
        if task_parent_accepts(orch, Some(&id), Some(by)) {
            return true;
        }
        above = orch.lane_or_archived(&id).and_then(|row| row.parent.clone());
    }
    false
}

//! What a mirror still owes its machine, one file per lane kept on disk: the spawn request sent and
//! not answered, and the cancel the machine has not answered. A lost reply leaves the machine running
//! a lane this daemon holds no id for. A repeat of the same keyed request answers with that lane. The
//! spawn part exists while an attempt may have reached the machine and is unresolved, so a spawn that
//! was never sent is not sent by a cancel or a restart. The cancel part outlives the lane's row and a
//! restart, and names the machine and the lane there.

use frank_rpc::commands::spawn_lane::SpawnLaneRequest;
use serde::{Deserialize, Serialize};

use super::*;

/// The file of a lane with a cancel its machine has not answered. A lane with none holds the bare
/// [`SpawnLaneRequest`].
#[derive(Serialize, Deserialize)]
struct CancelRecord {
    cancel: PendingCancel,
}

#[derive(Serialize, Deserialize)]
struct PendingCancel {
    machine: String,
    /// The lane to cancel there; `None` until the machine answers `spawn`.
    lane: Option<String>,
    spawn: Option<SpawnLaneRequest>,
}

/// The lane an older build admitted and answered with an error: its lane-store write failed, and it
/// sent `lane <id> is running, but <error>` where this build sends `LaneSpawned`.
fn older_peer_lane(message: &str) -> Option<&str> {
    message
        .strip_prefix("lane ")?
        .split_once(" is running, but ")
        .map(|(lane, _)| lane)
}

impl LaneRuntime {
    fn spawn_file(&self, lane: &str) -> PathBuf {
        self.agent_dir()
            .join("remote-spawns")
            .join(format!("{lane}.json"))
    }

    pub(super) fn store_spawn(&self, lane: &str, request: &SpawnLaneRequest) -> std::io::Result<()> {
        self.store_record(lane, request)
    }

    fn store_record(&self, lane: &str, record: &impl Serialize) -> std::io::Result<()> {
        let path = self.spawn_file(lane);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, serde_json::to_vec(record)?)
    }

    fn store_cancel(&self, lane: &str, cancel: PendingCancel) {
        if let Err(error) = self.store_record(lane, &CancelRecord { cancel }) {
            eprintln!(
                "frank-daemon: cancel of lane {lane} not stored, so a restart drops it: {error}"
            );
        }
    }

    fn load_cancel(&self, lane: &str) -> Option<PendingCancel> {
        let text = std::fs::read(self.spawn_file(lane)).ok()?;
        Some(serde_json::from_slice::<CancelRecord>(&text).ok()?.cancel)
    }

    pub(in crate::lanes::runtime) fn load_spawn(&self, lane: &str) -> Option<SpawnLaneRequest> {
        if let Some(cancel) = self.load_cancel(lane) {
            return cancel.spawn;
        }
        serde_json::from_slice(&std::fs::read(self.spawn_file(lane)).ok()?).ok()
    }

    pub(super) fn forget_spawn(&self, lane: &str) {
        if let Err(error) = std::fs::remove_file(self.spawn_file(lane))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("frank-daemon: stored record of lane {lane} not removed: {error}");
        }
    }

    /// Ask the machine for the lane. A repeat under the same key is answered with the lane the first
    /// one started.
    pub(super) async fn send_spawn(
        &self,
        lane_id: &str,
        remote: &mut Remote,
        request: &SpawnLaneRequest,
    ) -> Step {
        let answer = self.ask_spawn(&remote.row.machine, request).await;
        match answer {
            Ok((peer, warnings)) => {
                // The spawn answered before the machine did, so the row carries its warnings.
                if !warnings.is_empty() {
                    let placed = self.orch.borrow().lane(lane_id).map(|row| row.placed.clone());
                    if let Some(placed) = placed {
                        let placed = format!("{placed}; {}", warnings.join("; "));
                        self.orch.borrow_mut().set_placed(lane_id, placed);
                    }
                }
                self.run_here.borrow_mut().remove(lane_id);
                remote.row.lane = Some(peer);
                Step::Probe(Probe::Answered)
            }
            Err(step) => {
                if matches!(step, Step::Settle(_)) {
                    remote.row.link = RemoteLink::Live;
                    self.forget_spawn(lane_id);
                } else {
                    // No answer: the machine may hold the lane, so it never runs here.
                    self.run_here.borrow_mut().remove(lane_id);
                }
                step
            }
        }
    }

    /// The id the machine's lane for `request` has and the warnings it sent with it, or the step a
    /// failed ask takes.
    async fn ask_spawn(
        &self,
        machine: &str,
        request: &SpawnLaneRequest,
    ) -> Result<(String, Vec<String>), Step> {
        match self
            .ask(machine, Op::SpawnLane(Box::new(request.clone())))
            .await
        {
            Ok(ServerMsg::LaneSpawned { lane, warnings, .. }) => {
                let warnings: Vec<String> = warnings
                    .iter()
                    .map(|warning| format!("{machine}: {warning}"))
                    .collect();
                for warning in &warnings {
                    eprintln!("frank-daemon: {warning}");
                }
                self.peer_rosters.forget_lane(machine, &lane.lane);
                Ok((lane.lane, warnings))
            }
            // The machine answered, so the link is live: a refusal is an answer, not a silence.
            Ok(other) => Err(Step::Settle(LaneOutcome::Failed(format!(
                "{machine}: unexpected spawn reply {other:?}"
            )))),
            Err(CallError::Refused { code, message }) => match older_peer_lane(&message) {
                Some(peer) if code.is_none() => {
                    self.peer_rosters.forget_lane(machine, peer);
                    Ok((peer.to_owned(), vec![format!("{machine}: {message}")]))
                }
                _ => Err(Step::Settle(LaneOutcome::Failed(refusal(code, &message)))),
            },
            Err(other) => Err(Step::Probe(Probe::Failed(other.to_string()))),
        }
    }

    /// Ask the machine to cancel the lane a local cancel just ended. The lane is cancelled here
    /// either way, but it holds its `[machines].slots` slot until the machine answers, so a cancel
    /// the machine did not answer is sent again after each backoff until it does.
    pub(in crate::lanes::runtime) fn cancel_remote(self: &Rc<Self>, lane: &str) {
        let Some(remote) = self.remote_of(lane) else {
            return;
        };
        if remote.row.lane.is_some() {
            self.cancel_peer(lane, &remote);
        } else if let Some(spawn) = self.load_spawn(lane) {
            // With no stored request nothing was sent, so there is nothing to cancel.
            let machine = remote.row.machine;
            self.store_cancel(
                lane,
                PendingCancel {
                    machine: machine.clone(),
                    lane: None,
                    spawn: Some(spawn),
                },
            );
            self.cancel_unanswered(lane, machine);
        }
    }

    /// Take up every cancel stored before this daemon stopped, and name their lanes. A record needs
    /// no roster row, so one whose row has retired is sent too.
    pub(super) fn resume_cancels(self: &Rc<Self>) -> BTreeSet<String> {
        let mut resumed = BTreeSet::new();
        let dir = self.agent_dir().join("remote-spawns");
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("frank-daemon: stored cancels not read: {error}");
                }
                return resumed;
            }
        };
        for path in entries.filter_map(|entry| Some(entry.ok()?.path())) {
            let Some(lane) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let Some(cancel) = self.load_cancel(lane) else {
                continue;
            };
            match cancel.lane {
                Some(peer) => self.cancel_on(lane, cancel.machine, peer),
                None => self.cancel_unanswered(lane, cancel.machine),
            }
            resumed.insert(lane.to_owned());
        }
        resumed
    }

    /// Whether `[machines]` still names `machine`. Settings that cannot be read do not drop a cancel.
    async fn machine_configured(&self, machine: &str) -> bool {
        self.live_generation().await.map_or(true, |generation| {
            generation
                .setup
                .global_only
                .settings
                .get::<MachinesSettings>()
                .get(machine)
                .is_some()
        })
    }

    /// Give up the cancel of `lane`, whose machine `[machines]` no longer names, and say so in the
    /// daemon log and on the lane's row if it has one: the machine may still run `peer`.
    fn drop_cancel(&self, lane: &str, machine: &str, peer: Option<&str>) {
        let peer = peer.map_or_else(|| "its lane".to_owned(), |peer| format!("lane {peer}"));
        let note =
            format!("cancel not sent: {machine} is not in [machines], {peer} there may still run");
        eprintln!("frank-daemon: cancel of lane {lane} dropped: {note}");
        self.orch.borrow_mut().set_action(lane, note);
        self.forget_spawn(lane);
    }

    /// Cancel the machine's lane `remote` names. It reads no roster row: the row of `lane` may have
    /// retired while the spawn call that learned the id was in flight.
    pub(in crate::lanes::runtime) fn cancel_peer(self: &Rc<Self>, lane: &str, remote: &Remote) {
        if let Some(peer) = remote.row.lane.clone() {
            self.cancel_on(lane, remote.row.machine.clone(), peer);
        }
    }

    /// Send the cancel of `machine`'s lane `remote_lane` until the machine answers it. It is stored
    /// meanwhile, in place of the spawn request, which has nothing left to find.
    fn cancel_on(self: &Rc<Self>, lane: &str, machine: String, remote_lane: String) {
        let pending = |machine: &str, peer: &str| PendingCancel {
            machine: machine.to_owned(),
            lane: Some(peer.to_owned()),
            spawn: None,
        };
        self.store_cancel(lane, pending(&machine, &remote_lane));
        let runtime = Rc::clone(self);
        let lane = lane.to_owned();
        crate::slow_step::spawn_named("remote_cancel_retry", async move {
            let mut remote_lane = remote_lane;
            let mut attempt = 1;
            loop {
                if !runtime.machine_configured(&machine).await {
                    runtime.drop_cancel(&lane, &machine, Some(&remote_lane));
                    return;
                }
                let op = Op::LaneCancel(frank_rpc::commands::lane_cancel::LaneCancel {
                    lane: remote_lane.clone(),
                    session: None,
                });
                let settled = match runtime.ask(&machine, op).await {
                    Ok(_) => true,
                    // The machine answers a cancel of a lane it settled, archived or does not know
                    // with one of these refusals. A revive it started is the lane the work moved to,
                    // so the cancel reaches that one too.
                    Err(CallError::Refused { message, .. })
                        if crate::lanes::runtime::rows::holds_no_run(&message) =>
                    {
                        match runtime.revived_on(&machine, &remote_lane, REVIVE_ASKS).await {
                            Ok(Some(next)) => {
                                remote_lane = next.lane;
                                runtime.store_cancel(&lane, pending(&machine, &remote_lane));
                                continue;
                            }
                            Ok(None) => true,
                            // The roster could not be read: the cancel is sent again, as the poll is.
                            Err(_) => false,
                        }
                    }
                    Err(error) => {
                        eprintln!(
                            "frank-daemon: cancel of {remote_lane} on {machine} not delivered, sent again in {}s: {error}",
                            backoff(attempt).as_secs()
                        );
                        false
                    }
                };
                if settled {
                    if let Some(mut remote) = runtime.remote_of(&lane) {
                        remote.ended = true;
                        runtime.write_remote(&lane, &remote);
                    }
                    runtime.forget_spawn(&lane);
                    return;
                }
                tokio::time::sleep(backoff(attempt)).await;
                attempt = attempt.saturating_add(1);
                if runtime.remote_of(&lane).is_some_and(|remote| remote.ended) {
                    runtime.forget_spawn(&lane);
                    return;
                }
            }
        });
    }

    /// The cancel of a lane whose spawn the machine has not answered: repeat the stored spawn until
    /// it answers, which names the lane to cancel. It needs no row of `lane`, which may retire
    /// meanwhile.
    fn cancel_unanswered(self: &Rc<Self>, lane: &str, machine: String) {
        let runtime = Rc::clone(self);
        let lane = lane.to_owned();
        crate::slow_step::spawn_named("remote_cancel_unanswered", async move {
            let mut attempt = 1;
            loop {
                if let Some(stored) = runtime.remote_of(&lane) {
                    if stored.ended {
                        runtime.forget_spawn(&lane);
                        return;
                    }
                    // The mirror learned the id first.
                    if stored.row.lane.is_some() {
                        runtime.cancel_peer(&lane, &stored);
                        return;
                    }
                }
                if !runtime.machine_configured(&machine).await {
                    runtime.drop_cancel(&lane, &machine, None);
                    return;
                }
                // Gone once the machine refused the spawn (it holds no lane) or its id is known.
                let Some(request) = runtime.load_spawn(&lane) else {
                    return;
                };
                match runtime.ask_spawn(&machine, &request).await {
                    // The row may have retired during the call: the id is cancelled without it.
                    Ok((peer, _)) => {
                        if let Some(mut stored) = runtime.remote_of(&lane) {
                            stored.row.lane = Some(peer.clone());
                            runtime.write_remote(&lane, &stored);
                        }
                        runtime.cancel_on(&lane, machine, peer);
                        return;
                    }
                    Err(Step::Settle(_)) => {
                        runtime.forget_spawn(&lane);
                        if let Some(mut stored) = runtime.remote_of(&lane) {
                            stored.ended = true;
                            runtime.write_remote(&lane, &stored);
                        }
                        return;
                    }
                    Err(Step::Probe(Probe::Failed(error))) => eprintln!(
                        "frank-daemon: cancel of lane {lane} waits for {machine} to answer its spawn, sent again in {}s: {error}",
                        backoff(attempt).as_secs()
                    ),
                    Err(Step::Probe(Probe::Answered) | Step::Done | Step::Cancelled | Step::RunHere(_)) => return,
                }
                tokio::time::sleep(backoff(attempt)).await;
                attempt = attempt.saturating_add(1);
            }
        });
    }
}

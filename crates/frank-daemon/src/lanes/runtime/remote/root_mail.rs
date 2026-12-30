//! Mail to `root` from a lane placed on another machine, and from that lane's children. The machine
//! that runs the lane keeps it in its own root inbox and, as it is sent, in a small outbox of that
//! placed lane (`Hub::send`); the placing machine's mirror reads the outbox on each poll, as it asks
//! for the lane's report, and posts it to the root here. A quiet lane costs one look at its mark.
//!
//! The request's session is `placed:<lane> <byte> [end]`: the outbox byte read so far, and `end` when
//! the mirror stops following. Each reply's `seq` is the byte its message ends at.

use std::collections::HashSet;

use frank_fs::durable_write::durable_write;
use frank_fs::ordered_writer::Ack;
use frank_rpc::commands::msg::MailInbox;
use frank_rpc::protocol::{MAIL_INBOX, MailMessage};
use frank_tools_lanes::msg::inbox::{placed_marker, placed_owner, read_placed};

use super::*;
use crate::lanes::runtime::lane_files;

thread_local! {
    /// Lanes whose last mail read failed, so a failure that repeats each poll is logged once.
    static UNREAD: RefCell<HashSet<String>> = RefCell::default();
}

/// Points the mark at `marker` at the placed lane's own mark, `owner`. Runs as a job on the lane files
/// writer.
fn write_mark(marker: &Path, owner: &Path) {
    let name = owner.file_name().map_or(&b""[..], |name| name.as_encoded_bytes());
    let written = marker
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .map_err(|error| error.to_string())
        .and_then(|()| durable_write(marker, name).map_err(|error| error.to_string()));
    if let Err(error) = written {
        eprintln!("frank-daemon: {} not written: {error}", marker.display());
    }
}

impl LaneRuntime {
    /// The directory every project hub's directory sits in.
    pub(in crate::lanes::runtime) fn msg_dir(&self) -> PathBuf {
        self.agent_dir.join(&self.settings.get::<MsgSettings>().dir)
    }

    /// Queues the note that another machine is placing the hub agent `agent` here. The caller awaits the
    /// [`Ack`] before it spawns the lane, because `placed_here` reads the mark back.
    pub fn mark_placed(&self, agent: &str) -> Ack<()> {
        let owner = placed_marker(&self.msg_dir(), agent);
        // A queued last read of the earlier lane writes the same `.ended`: it lands before this job.
        lane_files::submit_acked(move || {
            // What an earlier lane of this name left behind is not this one's.
            if std::fs::remove_file(owner.with_extension("ended")).is_ok() {
                let _ = std::fs::remove_file(owner.with_extension("jsonl"));
            }
            write_mark(&owner, &owner);
        })
    }

    /// The ids a placed mark for `lane`, hub agent `agent`, may stand under: its lane id, its agent, and
    /// the lane it revives. A revive an operator starts here is this machine's lane, so it names no origin.
    pub(in crate::lanes::runtime) fn placed_ids(&self, lane: &str, agent: Option<&str>) -> Vec<String> {
        let revived_from = self
            .orch
            .borrow()
            .lane(lane)
            .filter(|row| row.revived_by != Some(Reviver::Operator))
            .and_then(|row| row.revived_from.clone());
        [Some(lane.to_owned()), agent.map(str::to_owned), revived_from]
            .into_iter()
            .flatten()
            .collect()
    }

    /// The mark of the placed lane that `ids` ([`Self::placed_ids`]) are marked for, or `None` when no
    /// machine placed it here or the one that did has stopped following it. `dir` is [`Self::msg_dir`].
    /// It reads files and writes none, so a lane's start calls it on the blocking pool.
    pub(in crate::lanes::runtime) fn followed_owner(dir: &Path, ids: &[String]) -> Option<PathBuf> {
        ids.iter()
            .find_map(|id| placed_owner(dir, id))
            .filter(|owner| !owner.with_extension("ended").exists())
    }

    /// Whether `lane`, hub agent `agent`, is a lane another machine placed here, or a revive of one,
    /// that it still follows. It then gets a mark under its lane id, so it is still known after a
    /// restart, when its `task` identity is not.
    /// The mark is queued, not waited for: it goes in before the lane's saved start, so the
    /// `lane_files::written` a caller awaits for the start covers it.
    pub(in crate::lanes::runtime) fn placed_here(&self, lane: &str, agent: Option<&str>) -> bool {
        let dir = self.msg_dir();
        let Some(owner) = Self::followed_owner(&dir, &self.placed_ids(lane, agent)) else {
            return false;
        };
        let marker = placed_marker(&dir, lane);
        if lane_files::submit(move || write_mark(&marker, &owner)).is_err() {
            eprintln!("frank-daemon: lane {lane} not marked placed: the lane files writer is gone");
        }
        true
    }

    /// The machine's side: the outbox of the placed lane past the byte in `request`, oldest first, at
    /// most `limit` messages. `dir` is [`Self::msg_dir`]. It writes the lane's marks, so it runs on the
    /// lane files writer ([`lane_files`]), never on the serving thread.
    /// A message the lane itself sent is named by its lane id, which the placing machine knows.
    pub(in crate::lanes::runtime) fn placed_mail_in(
        dir: &Path,
        limit: usize,
        request: &str,
    ) -> Result<Vec<MailMessage>, String> {
        let unknown = || format!("unknown agent: {PLACED_MAIL}{request}");
        let mut words = request.split(' ');
        let lane = words.next().ok_or_else(unknown)?;
        let after: u64 = words.next().and_then(|byte| byte.parse().ok()).ok_or_else(unknown)?;
        let Some(owner) = placed_owner(dir, lane) else {
            return Ok(Vec::new());
        };
        let heard = std::fs::File::options()
            .write(true)
            .open(&owner)
            .and_then(|file| file.set_modified(std::time::SystemTime::now()));
        if let Err(error) = heard {
            eprintln!("frank-daemon: {} not touched: {error}", owner.display());
        }
        // Before the read: a send the read misses then sees that the lane is not followed.
        let ended = owner.with_extension("ended");
        if words.next() == Some("end") {
            std::fs::write(&ended, b"1")
                .map_err(|error| format!("{} not written: {error}", ended.display()))?;
        } else {
            let _ = std::fs::remove_file(&ended);
        }
        let held = read_placed(&owner, after, limit).map_err(|error| format!("{error:#}"))?;
        Ok(held
            .into_iter()
            .map(|envelope| {
                let lead = envelope.from == lane || placed_marker(dir, &envelope.from) == owner;
                MailMessage {
                    seq: envelope.seq,
                    from: if lead { lane.to_owned() } else { envelope.from },
                    body: envelope.body,
                    reply_to: envelope.reply_to,
                    urgent: envelope.urgent,
                    at: envelope.at,
                    fanout: envelope.fanout,
                }
            })
            .collect())
    }

    /// The placing side: post to the root here what `remote_lane` and the agents under it have sent
    /// their machine's root since the last read. A failed read is logged, never passed on: the lane's
    /// result does not wait for its mail. `end` says this mirror reads no more.
    pub(super) async fn relay_root_mail(
        &self,
        lane: &str,
        machine: &str,
        remote_lane: &str,
        mail: &LaneMail,
        end: bool,
    ) {
        let read = self.post_root_mail(lane, machine, remote_lane, mail, end).await;
        UNREAD.with_borrow_mut(|unread| match read {
            Ok(()) => {
                unread.remove(lane);
            }
            Err(error) => {
                if unread.insert(lane.to_owned()) {
                    eprintln!("frank-daemon: lane {lane} root mail not read from {machine}: {error}");
                }
            }
        });
    }

    /// The inbox and the cursor are written on the lane files writer, so a slow disk does not hold the
    /// serving thread, and a clean exit flushes the writer, so a batch that sent its messages also wrote
    /// its cursor. Each batch is one job, which runs to its end even when a cancel stops waiting for it.
    async fn post_root_mail(
        &self,
        lane: &str,
        machine: &str,
        remote_lane: &str,
        mail: &LaneMail,
        end: bool,
    ) -> Result<(), String> {
        let cursor = self.msg_dir().join("placed").join(format!("{lane}.seq"));
        let seen = cursor.clone();
        let mut after = tokio::task::spawn_blocking(move || -> u64 {
            std::fs::read_to_string(&seen)
                .ok()
                .and_then(|text| text.parse().ok())
                .unwrap_or(0)
        })
        .await
        .map_err(|error| error.to_string())?;
        let end = if end { " end" } else { "" };
        loop {
            let op = Op::MailInbox(MailInbox {
                session: format!("{PLACED_MAIL}{remote_lane} {after}{end}"),
                peek: true,
                after: None,
            });
            let messages = match self.ask_if(machine, op, MAIL_INBOX).await {
                Ok(Some(ServerMsg::MailInbox { messages, .. })) => messages,
                // A machine on a build with no mail read has nothing to give.
                Ok(None) => return Ok(()),
                Ok(Some(other)) => return Err(format!("unexpected mail reply {other:?}")),
                Err(error) => return Err(error.to_string()),
            };
            if messages.is_empty() {
                return Ok(());
            }
            let hub = Arc::clone(&mail.hub);
            let agent = mail.agent.clone();
            let remote_lane = remote_lane.to_owned();
            let cursor = cursor.clone();
            after = lane_files::submit_acked(move || -> Result<u64, String> {
                for message in messages {
                    let from = if message.from == remote_lane { &agent } else { &message.from };
                    let was = hub.agent(from).map(|row| row.state);
                    if was.is_none() {
                        hub.open_agent(from, Some(&agent), from);
                    }
                    // A lane written off as unreachable has a parked row, and a parked agent cannot send.
                    hub.set_state(from, AgentState::Running);
                    let sent = hub.send(
                        from,
                        &hub.root(),
                        &message.body,
                        message.reply_to.as_deref(),
                        message.urgent,
                    );
                    if matches!(was, None | Some(AgentState::Parked)) {
                        hub.close_agent(from);
                    }
                    sent?;
                    after = message.seq;
                    cursor
                        .parent()
                        .map_or(Ok(()), std::fs::create_dir_all)
                        .map_err(|error| error.to_string())
                        .and_then(|()| {
                            durable_write(&cursor, after.to_string().as_bytes())
                                .map_err(|error| error.to_string())
                        })
                        .map_err(|error| format!("{} not written: {error}", cursor.display()))?;
                }
                Ok(after)
            })
            .await
            .ok_or_else(|| "the lane files writer did not finish the mail batch".to_owned())??;
        }
    }
}

//! The `hub` tool: an agent messages its parent or a peer, reads its inbox, waits for mail,
//! and manages channels on the messaging hub. Donor: old Frank `crates/frank_chat/src/hub.rs`
//! (`execute_inner`) at commit b134a9536. Process ops stay with the `jobs` tool and are not
//! carried over.

use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use frank_fmt::truncate::ToolLimits;
use frank_panel_wire::IrcChannel;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, CallSignals, ToolUpdate};
use frank_types::{JsonObject, LaneState, Tool};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::msg::{self, AgentRow, Envelope, Hub, Receipt, presence};
use crate::tools::task::{self, Subagents};
use frank_session::session::store::SessionManager;
use frank_tools::jobs::Jobs;
use frank_types::ToolName;

mod json;

use self::json::{bool_arg, channel_arg, group_arg, map_str, receipts_json, str_arg, u64_arg};

pub const NAME: ToolName = ToolName::new("hub");

/// How long the machine that placed a lane here may go without asking for its mail before a send to
/// `root` says it is not reached. It asks every second while the link is up.
const PLACER_SILENT_SECS: u64 = 15;

use crate::host::LaneHost;
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};
use frank_tool_api::output::text_result;
use frank_tool_api::spill::{self, Spill, SpillConfig};

#[path = "hub_reach.rs"]
mod hub_reach;

pub fn entry<C: AsRef<SpillConfig>, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card {
            args: Some(card_args),
            ..Card::NONE
        },
    }
}

fn build<C: AsRef<SpillConfig>, H: LaneHost>(
    env: &ToolEnv<'_, C, H>,
) -> anyhow::Result<Option<ToolDefinition>> {
    let Some(mount) = env.host.services.msg() else {
        return Ok(None);
    };
    let subagents = env.host.services.subagents();
    let spill: &SpillConfig = env.config.as_ref();
    Ok(Some(ToolDefinition {
        tool: Box::new(HubTool::new(
            mount.hub.clone(),
            mount.agent.clone(),
            env.host.services.jobs().clone(),
            subagents.clone(),
            env.host.services.session().cloned(),
            subagents
                .as_ref()
                .and_then(|subagents| subagents.spawning_agent()),
            ResultCap::new(env.limits, spill, env.scratch_dir),
        )),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

pub const PROMPT_SNIPPET: &str = "Message peer agents, read your hub inbox, and wait for replies";

const DESCRIPTION: &str = include_str!("../../../../assets/prompts/hub_tool.md");

const OPS: &[&str] = &[
    "send",
    "wait",
    "inbox",
    "list",
    "list_agents",
    "subscribe",
    "unsubscribe",
    "members",
    "list_channels",
    "remove_session",
    "describe",
];

static DEFINITION: LazyLock<Tool> = LazyLock::new(|| Tool {
    name: NAME.as_str().to_owned(),
    description: DESCRIPTION.trim_end().to_owned(),
    parameters: parameters(),
});

pub struct HubTool {
    hub: Arc<Hub>,
    agent: String,
    /// This session's background jobs, whose settled results a `wait` hands over.
    jobs: Arc<Jobs>,
    /// This session's children, for `list_agents` and for a `wait` that ends when one settles.
    /// `None` where the build runs no child.
    subagents: Option<Rc<Subagents>>,
    /// The sending session's journal, where each delivered send leaves an `irc:relay` row. `None`
    /// in a build with no journal at all, such as `frank config show`.
    journal: Option<Rc<RefCell<SessionManager>>>,
    /// The child this agent is, which is who owns the children its `wait` reports.
    owner: Option<frank_lanes::children::ChildId>,
    /// The byte cap on `inbox`, `wait` and `list_agents` results.
    cap: ResultCap,
}

/// The per-result byte cap and the spill file that keeps what the cap cuts.
#[derive(Clone)]
pub struct ResultCap {
    limits: ToolLimits,
    spill: Spill,
    spill_dir: std::path::PathBuf,
    /// The most `Spill::save_result` writes whole. A read takes no more mail than fits this.
    spill_max_bytes: usize,
}

impl ResultCap {
    pub fn new(limits: ToolLimits, config: &SpillConfig, scratch_dir: &std::path::Path) -> Self {
        Self {
            spill: Spill::new(&limits, config, scratch_dir),
            spill_dir: spill::spill_dir(config, scratch_dir),
            spill_max_bytes: config.spill_max_bytes,
            limits,
        }
    }

    /// The same cap with half its bytes, for the mail a `task` wait shows below the results of its
    /// settled children: `reports` cuts those to the rest, so both stay within one cap.
    pub(crate) fn half(&self) -> Self {
        let mut half = self.clone();
        half.limits.max_bytes /= 2;
        half
    }

    /// How many of `envelopes`, oldest first, one read takes: as many as keep the text `build`
    /// makes of them within what a spill file holds, and at least one. All of them with
    /// `spillResults` off.
    fn batch(&self, envelopes: &[Envelope], build: impl Fn(&[Envelope]) -> Value) -> Result<usize> {
        if !self.spill.is_enabled() {
            return Ok(envelopes.len());
        }
        let mut bytes = serde_json::to_string(&build(&[]))?.len();
        for (taken, envelope) in envelopes.iter().enumerate() {
            bytes += serde_json::to_string(envelope)?.len() + 1;
            if bytes > self.spill_max_bytes && taken > 0 {
                return Ok(taken);
            }
        }
        Ok(envelopes.len())
    }

    /// `value` as the result text. Over the cap, the whole text goes to a spill file first, and
    /// what comes back is one line per item naming it (a message by its id and sender), the
    /// beginning of the text and the handle `read` pages. `left` says what mail this result does
    /// not hold. An error means the whole text was not saved, so the caller must not mark
    /// anything read. With `spillResults` off there is nowhere to keep the cut part, so the text
    /// comes back whole: cutting it would lose mail.
    fn text(&self, value: &Value, left: &str) -> Result<String> {
        let mut full = serde_json::to_string(value)?;
        if self.fits(&full, left) {
            full.push_str(left);
            return Ok(full);
        }
        self.spilled(&full, value, left)
    }

    fn fits(&self, full: &str, left: &str) -> bool {
        full.len() + left.len() <= self.limits.max_bytes || !self.spill.is_enabled()
    }

    /// `full` saved whole, and in its place one line per item of `items`, the beginning of
    /// `full`, the handle `read` pages and `left`, all within the cap.
    fn spilled(&self, full: &str, items: &Value, left: &str) -> Result<String> {
        let cap = self.limits.max_bytes;
        // `save_result` leaves the middle out of a longer text, and one message alone can be
        // longer: it is written whole, so that it can still be read and then left behind.
        let handle = if full.len() > self.spill_max_bytes {
            spill::save_bytes(&self.spill_dir, full.as_bytes())?
        } else {
            self.spill.save_result(full)?
        };
        let notice = format!(
            "\n\n[Showing the beginning of {} bytes. Full output: {handle}. Page it with `read` \
             and `page`.]{left}",
            full.len()
        );
        let room = cap.saturating_sub(notice.len());
        // The list of items takes at most half, so the beginning of the text always shows.
        let mut shown = item_lines(items, room / 2);
        let mut end = room.saturating_sub(shown.len()).min(full.len());
        while !full.is_char_boundary(end) {
            end -= 1;
        }
        shown.push_str(&full[..end]);
        shown.push_str(&notice);
        Ok(shown)
    }

    /// Hands `peeked`, the unread mail of `agent`, to a `task` wait with `after` below it: cut to
    /// the cap as a `hub` read is, and marked read only once saved, exactly what was saved. An
    /// error means the mail stays unread. `None` means another reader took all of it since the
    /// peek: nothing is handed over.
    pub(crate) async fn hand_over_mail(
        &self,
        hub: &Arc<Hub>,
        agent: &str,
        peeked: &[Envelope],
        after: &str,
    ) -> Result<Option<String>> {
        let build = |envelopes: &[Envelope]| json!(envelopes);
        let taken = self.batch(peeked, build)?;
        let shown = &peeked[..taken];
        let waiting = waiting(hub, agent, None, None, peeked, taken);
        let mut left = left_line(waiting, shown.last(), true, "task wait");
        left.push('\n');
        left.push_str(after);
        let text = self
            .text(&build(shown), &left)
            .context("the result was not saved, so no mail was marked read")?;
        let limit = if taken == peeked.len() {
            usize::MAX
        } else {
            taken
        };
        let taken_mail = hub
            .drain_inbox(agent, None, limit)
            .await
            .map_err(anyhow::Error::msg)
            .context("marking the mail read")?;
        let (drained, rebuilt) = self.settle(shown, taken_mail, &left, build);
        if drained == 0 {
            return Ok(None);
        }
        Ok(Some(rebuilt.unwrap_or(text)))
    }

    /// `reports`, the results of the settled children `ids`, with `after` below them, cut to the
    /// cap. The children are already claimed, so when the save fails they come back whole.
    pub(crate) fn reports(&self, reports: &str, ids: &[&str], after: &str) -> String {
        if self.fits(reports, after) {
            return format!("{reports}{after}");
        }
        let settled: Vec<Value> = ids.iter().map(|id| json!({ "id": id })).collect();
        self.spilled(reports, &json!({ "settled": settled }), after)
            .unwrap_or_else(|error| {
                format!("{reports}{after}\n\n[Shown whole, as it could not be saved: {error:#}]")
            })
    }

    /// Marks the mail of `agent` read after the text showing `shown` was saved, at most `limit`
    /// messages. The take runs on the blocking pool and is awaited. What landed since that peek is
    /// drained too, so the result is then built again over what was drained (`settle`). A caller
    /// dropped during the await loses what was drained, though it is marked read. Returns how many
    /// messages it drained, and the text when they differ from `shown`.
    async fn consume(
        &self,
        (hub, agent): (&Arc<Hub>, &str),
        from: Option<&str>,
        shown: &[Envelope],
        limit: usize,
        left: &str,
        build: impl Fn(&[Envelope]) -> Value,
    ) -> Result<(usize, Option<String>)> {
        // The hub caps `limit` at its history limit.
        let drained = hub
            .drain_inbox(agent, from, limit)
            .await
            .map_err(anyhow::Error::msg)
            .context("marking the mail read")?;
        Ok(self.settle(shown, drained, left, build))
    }

    /// The result of a consuming read that drained `drained`, when `shown` was built from the mail
    /// a peek saw. It is built again over what was drained, when the two differ. That mail is already
    /// marked read, so a failed save returns it whole. Returns how many messages were drained, and
    /// the text when they differ from `shown`.
    fn settle(
        &self,
        shown: &[Envelope],
        drained: Vec<Envelope>,
        left: &str,
        build: impl Fn(&[Envelope]) -> Value,
    ) -> (usize, Option<String>) {
        if drained == shown {
            return (drained.len(), None);
        }
        let value = build(&drained);
        let text = self.text(&value, left).unwrap_or_else(|_| value.to_string());
        (drained.len(), Some(text))
    }
}

/// The sentence an answer of `wait` or `task wait` carries beside its ordinary payload when an
/// earlier call of the reply did not run and so ended the wait. `None` when no call was refused.
pub(crate) fn unrun_sentence(signals: CallSignals<'_>) -> Option<String> {
    let note = signals.steer_note.get()?;
    Some(format!(
        "An earlier call of this reply did not run; the call's result is above. {note}"
    ))
}

/// How many messages of the read of `target` follow the first `taken` of `peeked`.
fn waiting(
    hub: &Hub,
    target: &str,
    cursor: Option<u64>,
    from: Option<&str>,
    peeked: &[Envelope],
    taken: usize,
) -> usize {
    // A peek stops at the history limit: below it, it holds all the read covers.
    if taken == peeked.len() && peeked.len() < hub.config().history_limit {
        return 0;
    }
    // A count that cannot be read, or that another reader has lowered, never goes below what
    // the peek holds: a claimed child result must not be lost to it.
    let pending = hub
        .pending(target, cursor, from)
        .map_or(peeked.len(), |count| count.max(peeked.len()));
    pending - taken
}

/// The line saying `waiting` more messages follow `last`, the newest one the result holds. Empty
/// when none do. A read that `consumes` mail leaves the rest to the next one; a `cursor` read
/// marks nothing, so only a peek is told to go on with it. `next` names the call that reads on.
fn left_line(waiting: usize, last: Option<&Envelope>, consumes: bool, next: &str) -> String {
    match last {
        Some(_) if waiting > 0 && consumes => {
            format!("\n[{waiting} more message(s) wait unread; the next `{next}` reads them.]")
        }
        Some(last) if waiting > 0 => format!(
            "\n[{waiting} more message(s) wait after seq {0}; `cursor: {0}` reads past it.]",
            last.seq
        ),
        _ => String::new(),
    }
}

/// One line per message, settled child, job and agent in `value`, each naming what to look for in
/// the full text, as many whole lines as fit `budget` bytes.
fn item_lines(value: &Value, budget: usize) -> String {
    let rows = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    };
    let plain = |item: &Value, key: &str| match &item[key] {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let message = |item: &Value| {
        format!(
            "message {} from {}",
            plain(item, "seq"),
            plain(item, "from")
        )
    };
    let mut lines = value
        .as_array()
        .into_iter()
        .flatten()
        .chain(rows("messages"))
        .map(message)
        .chain(rows("settled").map(|item| format!("settled child {}", plain(item, "id"))))
        .chain(rows("jobs").map(|item| format!("job {}", plain(item, "id"))))
        .chain(
            rows("agents")
                .map(|item| format!("agent {} {}", plain(item, "id"), plain(item, "status"))),
        );
    let mut out = String::new();
    // Room for the closing count and the blank line.
    let budget = budget.saturating_sub(32);
    while let Some(line) = lines.next() {
        if out.len() + line.len() + 1 > budget {
            let _ = writeln!(out, "and {} more", lines.count() + 1);
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }
    out.push('\n');
    out
}

impl HubTool {
    pub fn new(
        hub: Arc<Hub>,
        agent: String,
        jobs: Arc<Jobs>,
        subagents: Option<Rc<Subagents>>,
        journal: Option<Rc<RefCell<SessionManager>>>,
        owner: Option<frank_lanes::children::ChildId>,
        cap: ResultCap,
    ) -> Self {
        Self {
            hub,
            agent,
            jobs,
            subagents,
            journal,
            owner,
            cap,
        }
    }

    async fn run(&self, args: &JsonObject, signals: CallSignals<'_>) -> Result<AgentToolResult> {
        let op = str_arg(args, "op").ok_or_else(|| anyhow!("hub requires string `op`"))?;
        // `to` only names a target for these two; on any other op the model would get a successful
        // result for mail that went nowhere it asked for.
        if !matches!(op, "send" | "inbox")
            && let Some(to) = str_arg(args, "to")
        {
            bail!("`to` is not an argument of `{op}` ({to})");
        }
        let value = match op {
            "send" => self.send(args).await?,
            "wait" => return Ok(text_result(self.wait(args, signals).await?)),
            "inbox" => return Ok(text_result(self.inbox(args).await?)),
            "list" => return Ok(text_result(self.list(args))),
            "list_agents" => return Ok(text_result(self.cap.text(&self.list_agents(args), "")?)),
            "subscribe" => {
                let channel = channel_arg(args, op)?;
                self.hub
                    .subscribe(&self.agent, str_arg(args, "room"), channel)
                    .map_err(anyhow::Error::msg)?;
                json!({})
            }
            "unsubscribe" => {
                let channel = channel_arg(args, op)?;
                self.hub
                    .unsubscribe(&self.agent, str_arg(args, "room"), channel);
                json!({})
            }
            "members" => {
                let channel = channel_arg(args, op)?;
                let room = self.room_name(args);
                let members = self.hub.members(str_arg(args, "room"), channel);
                json!({"room": room, "channel": channel, "members": members})
            }
            "list_channels" => {
                let room = self.room_name(args);
                let channels = self.hub.list_channels(str_arg(args, "room"));
                json!({"room": room, "channels": channels})
            }
            "remove_session" => {
                let session_id = str_arg(args, "session_id")
                    .ok_or_else(|| anyhow!("remove_session requires `session_id` string"))?;
                if session_id != self.agent {
                    bail!("cannot remove another agent's session ({session_id})");
                }
                self.hub.close_agent(session_id);
                json!({})
            }
            "describe" => self.describe()?,
            other => bail!("unsupported hub operation `{other}`"),
        };
        Ok(text_result(serde_json::to_string(&value)?))
    }

    async fn send(&self, args: &JsonObject) -> Result<Value> {
        let message = str_arg(args, "message").unwrap_or_default();
        if message.is_empty() {
            bail!("send requires a non-empty `message`");
        }
        let urgent = bool_arg(args, "urgent").unwrap_or(false);
        if let Some(group) = group_arg(args) {
            if str_arg(args, "to").is_some() {
                bail!("send accepts exactly one of `to` or `group`");
            }
            if urgent {
                bail!("send accepts `urgent` only for one agent, not a `group`: send the question to that agent alone");
            }
            let channel = map_str(group, "channel")
                .ok_or_else(|| anyhow!("group requires `channel` string"))?;
            let room = map_str(group, "room").or(str_arg(args, "room"));
            let posted = self.hub.channel(room, channel);
            let (hub, agent) = (Arc::clone(&self.hub), self.agent.clone());
            let (room, channel, body) = (
                room.map(str::to_owned),
                channel.to_owned(),
                message.to_owned(),
            );
            // Off the loop: each delivery appends to an inbox and syncs it.
            let receipts = tokio::task::spawn_blocking(move || {
                hub.send_group(&agent, room.as_deref(), &channel, &body)
            })
            .await
            .map_err(|error| anyhow!("hub send did not finish: {error}"))?
            .map_err(anyhow::Error::msg)?;
            let failures = self.relay(&receipts, message, None, Some(&posted));
            return Ok(sent_json(&receipts, &failures, true));
        }
        let to = str_arg(args, "to")
            .ok_or_else(|| anyhow!("send requires `to` for peers or `group` for a channel"))?;
        if to == "all" {
            if urgent {
                bail!("send accepts `urgent` only for one agent, not `all`: send the question to that agent alone");
            }
            let (hub, agent) = (Arc::clone(&self.hub), self.agent.clone());
            let body = message.to_owned();
            let receipts = tokio::task::spawn_blocking(move || hub.broadcast(&agent, &body))
                .await
                .map_err(|error| anyhow!("hub send did not finish: {error}"))?
                .map_err(anyhow::Error::msg)?;
            let failures = self.relay(&receipts, message, None, None);
            return Ok(sent_json(&receipts, &failures, true));
        }
        let reply_to = str_arg(args, "replyTo").or(str_arg(args, "reply_to"));
        let mut out = hub_reach::send(self, to, message, reply_to, urgent).await?;
        let root = self.hub.root();
        if out["queued"] == json!([root])
            && let Some(silent) = self.placer_silent()
        {
            out["sent"] = json!([]);
            out["reasons"] = json!({ root: format!(
                "not sent yet: the machine that placed this lane has not been heard from for {}s; the message is held here and goes once when the link is back, if that machine still follows the lane",
                silent.as_secs()
            ) });
        }
        Ok(out)
    }

    /// How long the placing machine has been silent, when this agent is a lane another machine placed
    /// here, or is under one, and the silence is past `PLACER_SILENT_SECS`.
    fn placer_silent(&self) -> Option<Duration> {
        let owner = self.hub.placed_owner_of(&self.agent)?;
        let silent = std::fs::metadata(owner).ok()?.modified().ok()?.elapsed().ok()?;
        (silent > Duration::from_secs(PLACER_SILENT_SECS)).then_some(silent)
    }

    /// Journals a send to named agents and returns its result.
    fn relayed(&self, receipts: &[Receipt], message: &str, reply_to: Option<&str>) -> Value {
        let failures = self.relay(receipts, message, reply_to, None);
        sent_json(receipts, &failures, false)
    }

    /// Journal one `irc:relay` row per recipient this send delivered, in the sending session. A post
    /// to `channel` that reached anyone is one row naming the channel. A
    /// fan-out relays no `reply_to`: one channel message answers nothing. Old Frank's
    /// `relay_hub_send` (`crates/frank_chat/src/hub.rs:449-462@b134a9536`). Returns one line per row
    /// that could not be written.
    fn relay(
        &self,
        receipts: &[Receipt],
        message: &str,
        reply_to: Option<&str>,
        channel: Option<&IrcChannel>,
    ) -> Vec<String> {
        // No session journal, as in a build that only lists tools: the hub's own ring already took
        // the send (`Hub::note`), so the IRC tab still has the row from the daemon feed.
        let Some(journal) = &self.journal else {
            return Vec::new();
        };
        let mut failures = Vec::new();
        let reply_to = reply_to.map(str::to_owned);
        // Every receipt of a channel post carries the post's id, so the first delivered one stands for it.
        let rows = if channel.is_some() { 1 } else { receipts.len() };
        for receipt in receipts.iter().filter(|receipt| receipt.delivered).take(rows) {
            let to = channel.map_or(receipt.to.as_str(), |channel| channel.name.as_str());
            // The mail is delivered whatever the journal does, so a failed row never fails the
            // send: it comes back on the result instead of disappearing.
            if let Err(error) = msg::irc::journal(
                &mut journal.borrow_mut(),
                &receipt.id,
                &self.agent,
                to,
                message,
                reply_to.clone(),
                channel.cloned(),
            ) {
                failures.push(format!("{to}: {error:#}"));
            }
        }
        failures
    }

    /// Blocks until mail reaches this inbox, one of this agent's children settles, the steer signal
    /// fires, or the deadline passes. Mail is drained, so an envelope comes back from one wait and
    /// never again. Lifted from old Frank's `execute_wait` and `wait_ready`
    /// (`crates/frank_chat/src/hub.rs`, commit b134a9536): a read, then a sleep on the hub's arrivals, then the same read again.
    async fn wait(&self, args: &JsonObject, signals: CallSignals<'_>) -> Result<String> {
        let cancel = signals.cancel;
        let cursor = u64_arg(args, "cursor");
        let from = str_arg(args, "from");
        let timeout = match u64_arg(args, "timeoutMs") {
            Some(millis) if millis > 0 => Duration::from_millis(millis),
            _ => Duration::from_millis(self.hub.config().wait_timeout_ms),
        };
        let deadline = Instant::now() + timeout;
        let mut arrivals = self.hub.arrivals();
        let mut settles = self
            .subagents
            .as_ref()
            .map(|subagents| subagents.children.settled_watch());
        let mut job_settles = self.jobs.settled_watch();
        loop {
            // A peek: the mail is marked read only once its result text is saved.
            let mut messages = self
                .hub
                .peek_inbox(&self.agent, cursor, from)
                .await
                .map_err(anyhow::Error::msg)?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self
                .hand_over(cursor, from, &messages, remaining.is_zero(), signals)
                .await?
            {
                Some(text) => return Ok(text),
                // Another reader took the mail the peek saw, and nothing is claimed: the wait goes on as if the peek found none.
                None => messages.clear(),
            }
            tokio::select! {
                _ = cancel.cancelled() => bail!("hub wait was cancelled"),
                _ = signals.steer.cancelled() => {
                    let steered = match signals.steer_note.get() {
                        Some(note) => format!(
                            "An earlier call of this reply did not run, so the wait ended. Nothing \
                             was read; the call's result is above. {note}"
                        ),
                        None => "A message arrived, so the wait ended. Nothing was read; mail and \
                                 settled children still arrive at the next wait."
                            .to_owned(),
                    };
                    return Ok(json!({
                        "messages": messages,
                        "settled": [],
                        "steered": steered,
                    })
                    .to_string());
                }
                _ = arrivals.changed() => {}
                _ = settled_child(settles.as_mut()) => {}
                _ = settled_job(&mut job_settles) => {}
                _ = tokio::time::sleep(remaining) => {}
            }
        }
    }

    /// What a `wait` ends with, or `None` when there is nothing to hand over and `last` is false:
    /// no mail was peeked and no child or job settled. `last` is set when the deadline has passed.
    /// The settled children and jobs are claimed here, not in the wait loop, so a claim is never
    /// held across an await that a dropped wait could lose it in. With mail to take, the mail is
    /// taken first (an await: a dropped wait loses only what that take drained, and the claims are
    /// still queued) and the claims after it. The mail is marked read only when its text was saved.
    /// `None` after a take also means another reader took all the mail the peek saw and nothing is
    /// claimed.
    async fn hand_over(
        &self,
        cursor: Option<u64>,
        from: Option<&str>,
        messages: &[Envelope],
        last: bool,
        signals: CallSignals<'_>,
    ) -> Result<Option<String>> {
        let consumes = cursor.is_none();
        let awaits = consumes && !messages.is_empty();
        let (settled, jobs) = if awaits {
            (Vec::new(), Vec::new())
        } else {
            (self.take_settled(), self.take_finished_jobs())
        };
        if messages.is_empty() && settled.is_empty() && jobs.is_empty() && !last {
            return Ok(None);
        }
        let build = |messages: &[Envelope], settled: &[Value], jobs: &[Value]| {
            let mut value = json!({"messages": messages, "settled": settled, "jobs": jobs});
            if let Some(sentence) = unrun_sentence(signals) {
                value["unrun"] = json!(sentence);
            }
            value
        };
        let claimed = !settled.is_empty() || !jobs.is_empty();
        let taken = self
            .cap
            .batch(messages, |messages| build(messages, &settled, &jobs))?;
        let waiting = waiting(&self.hub, &self.agent, cursor, from, messages, taken);
        let limit = if taken == messages.len() {
            usize::MAX
        } else {
            taken
        };
        let messages = &messages[..taken];
        let left = left_line(waiting, messages.last(), consumes, "inbox");
        let text = match self.cap.text(&build(messages, &settled, &jobs), &left) {
            Ok(text) => text,
            Err(error) if !claimed => {
                return Err(error.context("the result was not saved, so no mail was marked read"));
            }
            // Claimed results cannot be put back: they go whole, and the mail waits.
            Err(error) => {
                let mut value = build(&[], &settled, &jobs);
                value["unread"] = json!(format!("mail left unread, not saved: {error:#}"));
                return Ok(Some(value.to_string()));
            }
        };
        if !awaits {
            return Ok(Some(text));
        }
        // The mail is drained, and only then are the children and jobs claimed: nothing is claimed
        // while this await is pending.
        let drained = self
            .hub
            .drain_inbox(&self.agent, from, limit)
            .await
            .map_err(anyhow::Error::msg)
            .context("marking the mail read")?;
        let (settled, jobs) = (self.take_settled(), self.take_finished_jobs());
        if drained.is_empty() && settled.is_empty() && jobs.is_empty() {
            return Ok(None);
        }
        if drained == messages && settled.is_empty() && jobs.is_empty() {
            return Ok(Some(text));
        }
        // The mail is already marked read, so a failed save returns the result whole.
        let value = build(&drained, &settled, &jobs);
        Ok(Some(
            self.cap
                .text(&value, &left)
                .unwrap_or_else(|_| value.to_string()),
        ))
    }

    /// The background jobs that settled and were not reported yet, each once, in start order. They
    /// are marked reported here, so the turn-boundary notice does not deliver them again.
    fn take_finished_jobs(&self) -> Vec<Value> {
        self.jobs
            .drain_completions()
            .into_iter()
            .map(|(summary, outcome)| {
                json!({
                    "id": summary.id,
                    "command": summary.command,
                    "exitCode": outcome.exit_code,
                    "timedOut": outcome.timed_out,
                    "cancelled": outcome.cancelled,
                    "wallSecs": outcome.wall_secs,
                    "output": outcome.output,
                    "truncated": outcome.truncated,
                })
            })
            .collect()
    }

    /// The results of this agent's children that settled and were not handed over yet, each once,
    /// in completion order.
    fn take_settled(&self) -> Vec<Value> {
        let Some(subagents) = &self.subagents else {
            return Vec::new();
        };
        subagents
            .claim_settled(self.owner.as_ref())
            .into_iter()
            .map(|(id, result)| {
                json!({
                    "id": id.as_str(),
                    "status": task::protocol_word(result.status),
                    "output": crate::tools::task::envelope::wait_excerpt(&result.output, id.as_str()),
                    "error": result.error,
                })
            })
            .collect()
    }

    async fn inbox(&self, args: &JsonObject) -> Result<String> {
        let target = str_arg(args, "to").unwrap_or(self.agent.as_str());
        let own = target == self.agent;
        if !own && self.agent != self.hub.root() {
            bail!("only the root may read another agent's inbox (`{target}`)");
        }
        let cursor = u64_arg(args, "cursor");
        let from = str_arg(args, "from");
        // Reading someone else's mail never consumes it.
        let peek = !own || bool_arg(args, "peek").unwrap_or(false);
        let envelopes = self
            .hub
            .peek_inbox(target, cursor, from)
            .await
            .map_err(anyhow::Error::msg)?;
        let build = |envelopes: &[Envelope]| json!(envelopes);
        let taken = self.cap.batch(&envelopes, build)?;
        let consumes = !peek && cursor.is_none();
        let waiting = waiting(&self.hub, target, cursor, from, &envelopes, taken);
        let limit = if taken == envelopes.len() {
            usize::MAX
        } else {
            taken
        };
        let envelopes = &envelopes[..taken];
        let left = left_line(waiting, envelopes.last(), consumes, "inbox");
        let text = self
            .cap
            .text(&build(envelopes), &left)
            .context("the result was not saved, so no mail was marked read")?;
        if !consumes || envelopes.is_empty() {
            return Ok(text);
        }
        let mailbox = (&self.hub, self.agent.as_str());
        let (_, rebuilt) = self
            .cap
            .consume(mailbox, from, envelopes, limit, &left, build)
            .await?;
        Ok(rebuilt.unwrap_or(text))
    }

    /// The roster as plain text: a header, then one tab-separated line per shown agent, then a count
    /// of the finished agents. Live agents are shown; finished ones only when a `name` filter matches
    /// their id, name or lane, so a finished agent is found by asking for it.
    fn list(&self, args: &JsonObject) -> String {
        let filter = str_arg(args, "name").map(str::to_lowercase);
        let mut finished = 0usize;
        let mut shown: Vec<AgentRow> = Vec::new();
        for id in self.hub.ids() {
            let Some(row) = self.hub.agent(&id) else {
                continue;
            };
            let live = row.state.takes_mail();
            if !live {
                finished += 1;
            }
            let keep = match &filter {
                Some(needle) => [
                    Some(row.id.as_str()),
                    Some(row.name.as_str()),
                    row.lane.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(|field| field.to_lowercase().contains(needle.as_str())),
                None => live,
            };
            if keep {
                shown.push(row);
            }
        }
        let me = self.hub.agent(&self.agent);
        let my_parent = me.and_then(|row| row.parent);
        let root = self.hub.root();
        let rank = |row: &AgentRow| {
            if my_parent.as_deref() == Some(row.id.as_str()) {
                0
            } else if row.parent.as_deref() == Some(self.agent.as_str()) {
                1
            } else if row.id == root {
                2
            } else if row.id == self.agent {
                3
            } else {
                4
            }
        };
        shown.sort_by_key(|row| rank(row));
        let mut out = String::from("name\tlane\tseat\tparent\tstate\n");
        for row in &shown {
            let _ = writeln!(
                out,
                "{}\t{}\t{}\t{}\t{}",
                row.name,
                row.lane.as_deref().unwrap_or("-"),
                row.seat,
                row.parent.as_deref().unwrap_or("-"),
                presence::state_label(row.state),
            );
        }
        let _ = write!(
            out,
            "{finished} finished; call list with name set to part of a name to find one"
        );
        out
    }

    /// Whether a status still names a child that has not settled, including a start-only ledger
    /// row whose lane the daemon cannot answer for after a restart.
    fn running_or_unfinished(status: &str) -> bool {
        status == "running" || status == frank_archive::child_ledger::UNFINISHED
    }

    /// The children this session started, one row each: a live or settled one from the registry,
    /// and one a daemon restart forgot read back from the ledger beside their session files.
    /// Without `name`, only running children are shown and transcript paths are omitted; with
    /// `name`, matching finished children are shown too, with their transcript, error and time.
    /// The text roster and the `agents` array hold the same shown rows.
    fn list_agents(&self, args: &JsonObject) -> Value {
        let filter = str_arg(args, "name").map(str::to_lowercase);
        let keep = |id: &str, seat: &str, lane: Option<&str>, status: &str| match &filter {
            Some(needle) => [Some(id), Some(seat), lane]
                .into_iter()
                .flatten()
                .any(|field| field.to_lowercase().contains(needle.as_str())),
            None => status == "running",
        };
        let mut agents = Vec::new();
        let mut finished = 0usize;
        if let Some(subagents) = &self.subagents {
            let mut seen = HashSet::new();
            let spawner = subagents.lane_spawner();
            for row in subagents.children.snapshot() {
                seen.insert(row.id.as_str().to_owned());
                let result = row.phase.result();
                // A child still running answers with the daemon's lane row: a child a restart adopted
                // carries the model its ledger named and no transcript until its run settles, and the
                // daemon holds both for the live lane.
                let live = match (result, spawner.as_ref(), row.lane.as_deref()) {
                    (None, Some(spawner), Some(lane)) => spawner.progress(lane),
                    _ => None,
                };
                let (model, transcript) = match (result, live) {
                    (Some(result), _) => (result.model.clone(), result.transcript.clone()),
                    (None, Some(progress)) => (
                        progress.model.unwrap_or_else(|| row.model.clone()),
                        progress.transcript,
                    ),
                    (None, None) => (row.model.clone(), None),
                };
                let status = result.map_or("running", |result| task::protocol_word(result.status));
                if !Self::running_or_unfinished(status) {
                    finished += 1;
                }
                if !keep(row.id.as_str(), &row.seat, row.lane.as_deref(), status) {
                    continue;
                }
                let mut item = json!({
                    "id": row.id.as_str(),
                    "status": status,
                    "seat": row.seat,
                    "model": model,
                    "lane": row.lane,
                    "parent": row.parent.as_ref().map(|parent| parent.as_str()),
                });
                if filter.is_some() {
                    item["transcript"] = json!(transcript);
                }
                agents.push(item);
            }
            if let Some(dir) = subagents.children_dir() {
                for entry in frank_archive::child_ledger::read(&dir) {
                    if seen.contains(&entry.id) {
                        continue;
                    }
                    // A ledger row with no End line is what a daemon restart leaves: the registry is
                    // new and the child's lane may have been resumed in place, so the daemon's own
                    // answer decides the row. A running lane reads running with the model and
                    // transcript the daemon holds; a lane that ended reads the state it ended in. The
                    // bare `unfinished` stays when no daemon answers for the lane, when the ledger
                    // names none, or when the daemon's answer is not settled, so a parent never reads
                    // a live child as lost and re-spawns it. A row with an End keeps the answer its
                    // own lane wrote; only rows without one are asked, so a client mode pays one
                    // round trip per child the restart left unfinished, not per ledger row.
                    let live = match (spawner.as_ref(), entry.lane.as_deref()) {
                        (Some(spawner), Some(lane)) if entry.duration_ms.is_none() => {
                            spawner.progress(lane)
                        }
                        _ => None,
                    };
                    let (status, model, transcript) = match live {
                        // An unsettled answer is no answer: the row keeps what the ledger says.
                        Some(progress) if progress.state != LaneState::Unknown => (
                            progress.state.as_str().to_owned(),
                            progress.model.or(entry.model),
                            progress.transcript.or(entry.transcript),
                        ),
                        _ => (entry.status, entry.model, entry.transcript),
                    };
                    if !Self::running_or_unfinished(&status) {
                        finished += 1;
                    }
                    if !keep(&entry.id, &entry.seat, entry.lane.as_deref(), &status) {
                        continue;
                    }
                    let mut item = json!({
                        "id": entry.id,
                        "status": status,
                        "seat": entry.seat,
                        "model": model,
                        "lane": entry.lane,
                        "parent": null,
                    });
                    if filter.is_some() {
                        item["transcript"] = json!(transcript);
                        item["error"] = json!(entry.error);
                        item["at"] = json!(entry.at);
                    }
                    agents.push(item);
                }
            }
        }
        let mut text = String::from("id\tlane\tseat\tparent\tstatus\n");
        for item in &agents {
            let _ = writeln!(
                text,
                "{}\t{}\t{}\t{}\t{}",
                item["id"].as_str().unwrap_or("-"),
                item["lane"].as_str().unwrap_or("-"),
                item["seat"].as_str().unwrap_or("-"),
                item["parent"].as_str().unwrap_or("-"),
                item["status"].as_str().unwrap_or("-"),
            );
        }
        let _ = write!(
            text,
            "{finished} finished; call list_agents with name set to part of a name to find one"
        );
        json!({ "text": text, "finished": finished, "agents": agents })
    }

    fn describe(&self) -> Result<Value> {
        let row = self
            .hub
            .agent(&self.agent)
            .ok_or_else(|| anyhow!("unknown agent: {}", self.agent))?;
        Ok(json!({
            "id": row.id,
            "name": row.name,
            "parent": row.parent,
            "seat": row.seat,
            "model": row.model,
            "state": row.state,
            "root": self.hub.root(),
        }))
    }

    fn room_name(&self, args: &JsonObject) -> String {
        str_arg(args, "room").map_or_else(|| self.hub.config().default_room.clone(), str::to_owned)
    }
}

impl AgentTool for HubTool {
    fn definition(&self) -> &Tool {
        &DEFINITION
    }

    /// Only `wait` blocks: every other operation answers at once.
    fn interruptible(&self, arguments: &JsonObject) -> bool {
        str_arg(arguments, "op") == Some("wait")
    }

    /// A caller with no steering channel, such as a hook, gets a signal that never fires.
    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            let never = CancellationToken::new();
            let no_note = OnceLock::new();
            let signals = CallSignals {
                cancel,
                steer: &never,
                steer_note: &no_note,
            };
            self.run(args, signals).await
        })
    }

    fn execute_with<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        signals: CallSignals<'a>,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(args, signals))
    }
}

/// The send's result, with any `irc:relay` row that could not be written reported beside it. The mail
/// is delivered whatever the journal does, so a failed row is a warning on the result, never a failed
/// send.
fn sent_json(receipts: &[Receipt], failures: &[String], fanout: bool) -> Value {
    let mut out = receipts_json(receipts, fanout);
    if !failures.is_empty() {
        out["journalErrors"] = json!(failures);
    }
    out
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "required": ["op"],
        "properties": {
            "op": {"type": "string", "enum": OPS},
            "to": {"type": "string"},
            "group": {
                "type": "object",
                "properties": {
                    "room": {"type": "string"},
                    "channel": {"type": "string"}
                },
                "required": ["channel"]
            },
            "room": {"type": "string"},
            "channel": {"type": "string"},
            "name": {"type": "string"},
            "message": {"type": "string"},
            "replyTo": {"type": "string"},
            "urgent": {
                "type": "boolean",
                "description": "To your own parent: for a question, as it ends the parent's `task` wait; a plain note omits it."
            },
            "cursor": {"type": "integer", "minimum": 0},
            "peek": {"type": "boolean"},
            "from": {"type": "string"},
            "timeoutMs": {"type": "integer", "minimum": 0},
            "session_id": {"type": "string"}
        }
    })
}

/// Resolves when a background job of this session settles.
async fn settled_job(settles: &mut watch::Receiver<u64>) {
    if settles.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Resolves when this agent's child settles, or never where the build runs no child.
async fn settled_child(settles: Option<&mut watch::Receiver<u64>>) {
    match settles {
        Some(settles) => {
            let _ = settles.changed().await;
        }
        None => std::future::pending().await,
    }
}

pub fn card_args(args: &JsonObject) -> Option<String> {
    let op = args.get("op")?.as_str()?;
    let group = group_arg(args);
    let target = str_arg(args, "to")
        .or_else(|| group.and_then(|group| map_str(group, "channel")))
        .or_else(|| str_arg(args, "channel"))
        .or_else(|| group.and_then(|group| map_str(group, "room")));
    Some(match target {
        Some(target) => format!("{op} {target}"),
        None if group.is_some() => format!("{op} group"),
        None => op.to_owned(),
    })
}

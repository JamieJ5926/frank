//! Goal mode: one objective the session works on in bounded rounds, each round ending in a
//! schema-checked handoff.
//!
//! Source: reference repository `packages/coding-agent/src/goals/state.ts` and `runtime.ts` @ 4a780a40cd, the
//! persisted goal with its objective and status, and `packages/coding-agent/src/goals/settings.ts`,
//! the `goal.*` settings rows. Reshaped: the reference repository carries a token budget and continues every turn
//! it finds the session idle; Frank bounds a goal by rounds, bounds each round by turns, and takes
//! a typed handoff from each round's last reply, so no round starts on an unreadable report.
//! deepseek-harness `packages/goal/goal/src/types.ts` and `domain.ts` @ 687f282e contribute the
//! phase set and the rule that a stale or malformed report never advances the goal.

use frank_types::Message;
use frank_types::handover::{FENCE, Handover, last_block, read};
use serde::{Deserialize, Serialize};

use crate::Chat;
use crate::prompt::{PromptTexts, Text};

pub use frank_session::session::entries::{GoalHandoff, GoalPhase, GoalRecord};
pub use frank_types::handover::HandoffError;

impl Chat {
    /// Waits until this chat's child agents and plain background jobs have no running work, and
    /// returns true. Every goal-sourced prompt waits for it in `send_sourced`, so a round does not
    /// start while its children or jobs still run. Jobs are waited for at most `job_limit` (zero is
    /// no limit), so a hung job cannot stall the goal; it keeps running. Returns false at once when
    /// `cancel` fires first. Services are left out: a persistent service runs until its session ends.
    pub async fn wait_running_work(
        &self,
        job_limit: std::time::Duration,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> bool {
        let expired = tokio::time::sleep(job_limit);
        tokio::pin!(expired);
        let mut overdue = false;
        let mut jobs_settled = self.jobs().settled_watch();
        let mut children_settled = self.child_settled_watch();
        while self.running_children() > 0 || (!overdue && self.jobs_plain_work().0 > 0) {
            tokio::select! {
                _ = jobs_settled.changed() => {}
                _ = children_settled.changed() => {}
                () = &mut expired, if !overdue && !job_limit.is_zero() => overdue = true,
                () = cancel.cancelled() => return false,
            }
        }
        true
    }

    /// The count of running work `wait_running_work` waits on: child agents and plain background
    /// jobs, services left out.
    pub fn goal_work_running(&self) -> usize {
        self.running_children() + self.jobs_plain_work().0
    }
}

/// The settings key that names the round prompt file.
pub const PROMPT_KEY: &str = "goal.prompt";

/// The round prompt file `goal.prompt` defaults to, also the key that admits the seeded copy.
pub const DEFAULT_PROMPT: &str = "assets/prompts/goal_round.md";

/// The refusal a `done` with no evidence line gets: the goal goes on without running the done check.
const EVIDENCE_REFUSAL: &str = "the done report has no evidence line";

/// Reads the last fenced JSON block of `reply` and checks it against the handoff schema.
pub fn parse_handoff(reply: &str) -> Result<GoalHandoff, HandoffError> {
    let block = last_block(reply).ok_or(HandoffError::Missing)?;
    read(block).map(goal_handoff)
}

/// The `wait_minutes` of `reply`'s handoff: `0` says a row can be worked now.
pub fn wait_minutes(reply: &str) -> Option<u64> {
    let block = last_block(reply)?;
    read(block).ok()?.wait_minutes
}

/// The session's record of a round's handoff, from the checked reader's.
fn goal_handoff(handover: Handover) -> GoalHandoff {
    GoalHandoff {
        done: handover.done,
        summary: handover.summary,
        next_steps: handover.next_steps,
        evidence: handover.evidence,
        blocked: handover.blocked,
    }
}

/// `reply` without its last ```` ```json ```` block (the handoff); text before and after the block is
/// kept and the result is trimmed. `reply` unchanged when it holds no such block.
pub fn reply_without_handoff(reply: &str) -> String {
    let Some(block) = last_block(reply) else {
        return reply.to_owned();
    };
    let Some(at) = reply.rfind(block) else {
        return reply.to_owned();
    };
    let before = &reply[..at];
    let Some(open) = before.rfind(FENCE) else {
        return reply.to_owned();
    };
    let after = &reply[at + block.len()..];
    let after = match after.find(FENCE) {
        Some(close) => &after[close + FENCE.len()..],
        None => "",
    };
    format!("{}{}", &reply[..open], after).trim().to_owned()
}

/// One goal: its objective, the rounds it has finished, the bounds it runs under, and where it now
/// stands. A goal is born `Active` and every change is recorded by the caller that owns the
/// session entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    pub objective: String,
    /// Rounds finished so far. Round `round + 1` is the next to run while `Active`.
    pub round: u32,
    pub max_rounds: u32,
    pub max_turns: u32,
    /// Tokens the goal may spend in total; `0` is no cap.
    pub max_tokens: u64,
    /// Tokens spent by this goal's model calls so far, counted while the goal runs in this process.
    pub tokens: u64,
    /// Rounds in a row that did no work.
    pub idle_rounds: u32,
    /// Idle rounds in a row that end the goal; `0` is off.
    pub max_idle_rounds: u32,
    /// Whether the round under way has done work. Not persisted: it means nothing between rounds.
    #[serde(skip)]
    round_worked: bool,
    pub phase: GoalPhase,
    /// The last handoff taken. A round that reported nothing leaves it as it was.
    pub handoff: Option<GoalHandoff>,
    /// The output of the done check that refused the last round's `done`, shown to the next round.
    /// Not persisted, so a goal resumed from its record starts without it.
    pub refusal: Option<String>,
}

impl Goal {
    /// A goal at round zero, ready to run its first round.
    pub fn start(objective: &str, max_rounds: u32, max_turns: u32, max_tokens: u64) -> Self {
        Self {
            objective: objective.trim().to_owned(),
            round: 0,
            max_rounds: max_rounds.max(1),
            max_turns: max_turns.max(1),
            max_tokens,
            tokens: 0,
            idle_rounds: 0,
            max_idle_rounds: 0,
            round_worked: false,
            phase: GoalPhase::Active,
            handoff: None,
            refusal: None,
        }
    }

    /// The goal under the idle cap the settings hold.
    pub fn with_idle_cap(mut self, max_idle_rounds: u32) -> Self {
        self.max_idle_rounds = max_idle_rounds;
        self
    }

    /// Opens a round. Work already running counts as the round's work, because a round that only
    /// waits on it is not idle.
    pub fn begin_round(&mut self, work_running: bool) {
        self.round_worked = work_running;
    }

    /// Marks the round under way as one that did work.
    pub fn note_work(&mut self) {
        self.round_worked = true;
    }

    /// Makes the goal active again. An idle goal counts from 0, or its next idle round would end
    /// it at once.
    pub fn resume(&mut self) {
        if self.phase == GoalPhase::Idle {
            self.idle_rounds = 0;
        }
        self.phase = GoalPhase::Active;
    }

    /// The round number about to run: one past the rounds finished.
    pub fn next_round(&self) -> u32 {
        self.round + 1
    }

    /// Adds one model call's tokens to the goal's total. A provider that sent no total counts the
    /// parts it did send, so a cap still trips when `total_tokens` is missing.
    pub fn count_tokens(&mut self, usage: &frank_types::Usage) {
        let count = usage.total_tokens.unwrap_or_else(|| {
            [
                usage.input,
                usage.output,
                usage.cache_read,
                usage.cache_write,
            ]
            .into_iter()
            .flatten()
            .sum::<u64>()
        });
        self.tokens += count;
    }

    /// Whether the goal has spent its token cap. Always false when `max_tokens` is 0.
    pub fn token_cap_reached(&self) -> bool {
        self.max_tokens > 0 && self.tokens >= self.max_tokens
    }

    /// Takes a round's handoff. This is the only path out of `Active` into `Done`, `Blocked`,
    /// `LimitReached` or `Idle`, so a goal never advances on a report that was not read. A `done`
    /// the host has checked goes through `record_checked` first. A round that crosses the token cap
    /// ends the goal as its round bound does. Under an idle cap, a round that did no work adds to
    /// the idle count and a round that did clears it.
    pub fn record(&mut self, handoff: GoalHandoff) {
        self.refusal = None;
        self.round += 1;
        if self.max_idle_rounds > 0 {
            self.idle_rounds = if self.round_worked {
                0
            } else {
                self.idle_rounds + 1
            };
        }
        self.round_worked = false;
        self.phase = if handoff.done {
            GoalPhase::Done
        } else if handoff.blocked.is_some() {
            GoalPhase::Blocked
        } else if self.round >= self.max_rounds || self.token_cap_reached() {
            GoalPhase::LimitReached
        } else if self.max_idle_rounds > 0 && self.idle_rounds >= self.max_idle_rounds {
            GoalPhase::Idle
        } else {
            GoalPhase::Active
        };
        self.handoff = Some(handoff);
    }

    /// Ends the goal for a reason no handoff reports.
    pub fn stop(&mut self, phase: GoalPhase) {
        self.phase = phase;
    }

    /// Takes a round that reported `done` whose done check failed: the round counts, the goal goes
    /// on unless its bound is spent, and the next round is told `output`. The handoff is recorded
    /// with `done` false, because the goal did not end on it.
    pub fn refuse_done(&mut self, mut handoff: GoalHandoff, output: String) {
        handoff.done = false;
        handoff.blocked = None;
        self.record(handoff);
        self.refusal = Some(output);
    }

    /// The round prompt for `next_round`, with the template's `{objective}`, `{round}`,
    /// `{max_rounds}`, `{max_turns}` and `{previous}` filled in.
    pub fn round_prompt(&self, template: &str) -> String {
        let previous = match &self.handoff {
            Some(handoff) if self.round > 0 => {
                let mut steps = String::new();
                for (index, step) in handoff.next_steps.iter().enumerate() {
                    steps.push_str(&format!("\n{}. {step}", index + 1));
                }
                format!(
                    "Last round ({}) reported: {}\nNext steps it named:{}",
                    self.round, handoff.summary, steps
                )
            }
            _ => "This is the first round.".to_owned(),
        };
        let previous = match &self.refusal {
            Some(output) => format!(
                "{previous}\nThe done check refused that report, so the goal goes on. It said:\n{output}"
            ),
            None => previous,
        };
        let mut prompt = template.to_owned();
        for (slot, value) in [
            ("objective", self.objective.clone()),
            ("round", self.next_round().to_string()),
            ("max_rounds", self.max_rounds.to_string()),
            ("max_turns", self.max_turns.to_string()),
            ("previous", previous),
        ] {
            prompt = prompt.replace(&format!("{{{slot}}}"), &value);
        }
        prompt
    }

    /// The session entry that records this goal as it stands, with `reason` for a goal that ended
    /// on something other than a handoff.
    pub fn entry_record(&self, reason: Option<&str>) -> GoalRecord {
        GoalRecord {
            objective: self.objective.clone(),
            round: self.round,
            max_rounds: self.max_rounds,
            max_turns: self.max_turns,
            idle_rounds: self.idle_rounds,
            phase: self.phase,
            handoff: self.handoff.clone(),
            reason: reason.map(str::to_owned),
        }
    }
}

/// The goal the record `record` names, under the token and idle caps the settings hold now. The
/// record does not keep a cap, and a resumed goal counts its tokens from 0.
pub fn goal_of(record: &GoalRecord, max_tokens: u64, max_idle_rounds: u32) -> Goal {
    Goal {
        objective: record.objective.clone(),
        round: record.round,
        max_rounds: record.max_rounds,
        max_turns: record.max_turns,
        max_tokens,
        tokens: 0,
        idle_rounds: record.idle_rounds,
        max_idle_rounds,
        round_worked: false,
        phase: record.phase,
        handoff: record.handoff.clone(),
        refusal: None,
    }
}

/// The key `run_done_check`'s failures name.
pub const DONE_CHECK_KEY: &str = "goal.doneCheck";

/// Bytes of a refused check's output the next round is shown, counted from the end.
const DONE_CHECK_OUTPUT_MAX_BYTES: usize = 4096;

/// Runs the `goal.doneCheck` command in `cwd` under `sh -c`. `None` when it exits 0; otherwise the
/// text the next round is told: how the check ended and the end of its output. A check that runs
/// past `timeout` is stopped and counts as failed. A command that cannot start is an error.
pub async fn run_done_check(
    command: &str,
    cwd: &std::path::Path,
    timeout: std::time::Duration,
) -> anyhow::Result<Option<String>> {
    let child = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| anyhow::anyhow!("{DONE_CHECK_KEY} could not start: {error}"))?;
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(output) => output.map_err(|error| anyhow::anyhow!("{DONE_CHECK_KEY} failed: {error}"))?,
        Err(_) => {
            return Ok(Some(format!(
                "the check ran past {} seconds and was stopped",
                timeout.as_secs()
            )));
        }
    };
    if output.status.success() {
        return Ok(None);
    }
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    let text = text.trim_end();
    let mut start = text.len().saturating_sub(DONE_CHECK_OUTPUT_MAX_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    Ok(Some(format!(
        "the check exited with {}:\n{}",
        output.status,
        &text[start..]
    )))
}

/// Takes a round's handoff into `goal`. A round that reports `done` first runs the `command` done
/// check from `cwd`: a check that fails keeps the goal going, with its output for the next round.
/// An empty `command` takes the handoff exactly as `Goal::record` does.
pub async fn record_checked(
    goal: &mut Goal,
    handoff: GoalHandoff,
    command: &str,
    timeout: std::time::Duration,
    cwd: &std::path::Path,
) -> anyhow::Result<()> {
    if handoff.done && handoff.evidence.is_none() {
        goal.refuse_done(handoff, EVIDENCE_REFUSAL.to_owned());
        return Ok(());
    }
    if !handoff.done || command.is_empty() {
        goal.record(handoff);
        return Ok(());
    }
    match run_done_check(command, cwd, timeout).await? {
        None => goal.record(handoff),
        Some(output) => goal.refuse_done(handoff, output),
    }
    Ok(())
}

/// The goal the newest `goal` record of a branch names, as a resumed chat restores it. `None` when
/// the branch recorded none.
pub fn fold(records: impl IntoIterator<Item = GoalRecord>) -> Option<GoalRecord> {
    records.into_iter().last()
}

/// The text of the last assistant message with text since the newest user message in `messages`. The
/// reply to an advisor's note counts, so this is what the person was told last. A round's handoff is
/// read from `round_reply_text` instead.
pub fn last_reply_text(messages: &[Message]) -> Option<&str> {
    let round = messages
        .iter()
        .rev()
        .take_while(|message| !matches!(message, Message::User(_)));
    round.into_iter().find_map(|message| match message {
        Message::Assistant(reply) => reply
            .content
            .iter()
            .filter_map(|block| match block {
                frank_types::AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .reduce(|left, right| {
                if right.len() > left.len() {
                    right
                } else {
                    left
                }
            }),
        _ => None,
    })
}

/// The round's closing reply, which its handoff is read from: the text of the last assistant message
/// with text that answers the round's own prompt, the newest user message or ask round in `messages`,
/// or their start when they hold neither. The chat passes its whole history, so a round that wrote no
/// text must not read an earlier round's handoff again. The search ends at the first later prompt, the
/// advisor's note: the advisor's reply is not the round's.
pub fn round_reply_text(messages: &[Message]) -> Option<&str> {
    last_reply_text(round_messages(messages))
}

/// The round's last assistant message, whether or not it carried text. A round whose closing reply
/// failed or was cut off has one here with no text to read a handoff from.
pub fn round_reply(messages: &[Message]) -> Option<&frank_types::AssistantMessage> {
    round_messages(messages).iter().rev().find_map(|message| match message {
        Message::Assistant(reply) => Some(reply),
        _ => None,
    })
}

/// The messages of the round that answers the newest prompt in `messages`, up to the first later
/// prompt.
fn round_messages(messages: &[Message]) -> &[Message] {
    let start = messages
        .iter()
        .rposition(|message| matches!(message, Message::User(_)) || message.is_ask_round())
        .unwrap_or(0);
    let round = &messages[start..];
    let end = round
        .iter()
        .skip(1)
        .position(Message::is_prompt)
        .map_or(round.len(), |later| later + 1);
    &round[..end]
}

/// The prompt text for the `goal.prompt` value `rel`: the file there when it exists, else the
/// seeded default `Text::GoalRound` when `rel` is `DEFAULT_PROMPT`, else an error naming `PROMPT_KEY`
/// and `rel`.
pub fn prompt_text(
    rel: &str,
    agent_dir: &std::path::Path,
    texts: &PromptTexts,
) -> anyhow::Result<String> {
    let path = frank_fs::path_utils::resolve_to_cwd(rel, agent_dir)
        .map_err(|error| anyhow::anyhow!("{PROMPT_KEY} names {rel}: {error}"))?;
    let text = if path.is_file() {
        std::fs::read_to_string(&path)
            .map_err(|error| anyhow::anyhow!("{PROMPT_KEY} names {rel}: {error}"))?
    } else if rel == DEFAULT_PROMPT {
        texts.get(Text::GoalRound).to_owned()
    } else {
        anyhow::bail!(
            "{PROMPT_KEY} names {rel}, which does not exist at {}",
            path.display()
        );
    };
    Ok(text.trim_end().to_owned())
}


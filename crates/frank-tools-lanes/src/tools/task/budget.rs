//! A child's budget warning and the message a spent child's result carries.
//!
//! The loop owns the tool-call and request counts (`frank_tool_trait::budget::Budget`). This module
//! arms the wall timer, which records the wall limit and cancels the child's token when the seat's
//! seconds pass, words the hand-over warning a lane is steered at 90 percent of one axis of its
//! budget (wall time, tool calls or cost), and words the message a spent child's result carries.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use frank_tool_trait::budget::Budget;
pub use frank_tool_trait::budget::SpentKind;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The warning a lane is steered once `axis` of its budget is 90 percent spent: `wall time`,
/// `tool calls` or `cost`. It asks for the hand-over the cap will cut short otherwise: the work
/// committed, the branch pushed and a yield that says what is done and what is left.
pub fn grace_message(axis: &str) -> String {
    format!(
        "budget nearly spent at 90% of {axis}: commit what you have, push your branch and yield a hand-over that says what is done and what is left"
    )
}

/// The steer that withdraws a [`grace_message`] once the cap it was about is raised.
pub const RAISED_MESSAGE: &str = "budget raised: the earlier budget warning no longer applies, carry on with the task";

/// The share of a budget axis after which the warning is sent: the issue's 90 percent.
const WARN_FRACTION: f64 = 0.9;

/// Whether `used` has reached the warning share of `cap`: false while nothing is used, else true
/// once `used` is at least the floor of 90 percent of `cap` (400 warns at 360, 10 at 9, 5 at 4).
pub fn nearly_spent(used: u64, cap: u64) -> bool {
    used > 0 && used >= (cap as f64 * WARN_FRACTION).floor() as u64
}

/// What the wall timer did. `warned` is set when the warning was queued into the child's steering
/// queue. `passed` is set once the budget's seconds pass while the child's turn is still running:
/// a lane that settles with it set ended past its wall budget, inside its grace turn.
#[derive(Clone, Default)]
pub struct WallClock {
    warned: Arc<AtomicBool>,
    passed: Arc<AtomicBool>,
}

impl WallClock {
    pub fn warned(&self) -> bool {
        self.warned.load(Ordering::SeqCst)
    }

    pub fn passed(&self) -> bool {
        self.passed.load(Ordering::SeqCst)
    }
}

/// Arms the wall timer. With a zero `grace`, once `secs` pass the budget records the wall limit and
/// the child's token is cancelled. Otherwise `warn` runs at 90 percent of `secs` while the child
/// still runs and returns whether it queued the warning, the clock is set once `secs` pass, and the
/// child is cut when `grace` more have passed. `running` is `true` while the child's turn is still
/// going; a child that finished first flips it to `false` and keeps its own outcome, so the timer
/// does nothing. `secs` may change while the timer runs, `None` for no limit: the time already run
/// counts, and a limit moved past it takes back the warning and the clock it had set.
pub fn watch_wall(
    budget: Budget,
    mut secs: watch::Receiver<Option<u64>>,
    grace: Duration,
    cancel: &CancellationToken,
    running: Arc<AtomicBool>,
    warn: impl Fn() -> bool + 'static,
) -> WallClock {
    let clock = WallClock::default();
    let warned = Arc::clone(&clock.warned);
    let passed = Arc::clone(&clock.passed);
    let cancel = cancel.clone();
    let start = Instant::now();
    tokio::task::spawn_local(async move {
        // The limit the warning was asked for, so a raise that is itself nearly spent warns again.
        let mut asked: Option<Duration> = None;
        let mut passed_at = None;
        while running.load(Ordering::SeqCst) {
            let limit = secs.borrow_and_update().map(Duration::from_secs);
            let ran = start.elapsed();
            if limit.is_none_or(|wall| ran < wall.mul_f64(WARN_FRACTION)) {
                asked = None;
                warned.store(false, Ordering::SeqCst);
            }
            if limit.is_none_or(|wall| ran < wall) {
                passed_at = None;
                passed.store(false, Ordering::SeqCst);
            }
            // How long until the limit next asks for something, `None` with no limit.
            let due = match limit {
                None => None,
                Some(wall) if grace.is_zero() => Some(wall.saturating_sub(ran)),
                Some(wall) => {
                    let warn_at = wall.mul_f64(WARN_FRACTION);
                    if ran >= warn_at && asked.is_none_or(|before| wall > before) {
                        asked = Some(wall);
                        warned.store(warn(), Ordering::SeqCst);
                    }
                    if ran < warn_at {
                        Some(warn_at - ran)
                    } else if ran < wall {
                        Some(wall - ran)
                    } else {
                        passed.store(true, Ordering::SeqCst);
                        let since = *passed_at.get_or_insert(ran);
                        Some((since + grace).saturating_sub(ran))
                    }
                }
            };
            if due.is_some_and(|due| due.is_zero()) {
                running.store(false, Ordering::SeqCst);
                budget.spend(SpentKind::Wall);
                cancel.cancel();
                return;
            }
            let changed = tokio::select! {
                () = tokio::time::sleep(due.unwrap_or_default()), if due.is_some() => Ok(()),
                changed = secs.changed() => changed,
            };
            // The child is gone, so nothing is left to time.
            if changed.is_err() {
                return;
            }
        }
    });
    clock
}

/// The message a spent child's result carries. A spent tool-call budget names its cap, so the parent
/// sees the number that stopped the child.
pub fn message(kind: SpentKind, tool_call_cap: Option<u32>) -> String {
    match (kind, tool_call_cap) {
        (SpentKind::ToolCalls, Some(cap)) => {
            format!("The child spent its budget: tool calls ran out (maxToolCalls {cap}).")
        }
        _ => message_for_cap(kind.as_str()),
    }
}

/// The cap a tool-call budget message names, `None` for any other message. The message is the one
/// text a lane's row keeps for a spent budget, so the report reads the cap from it.
pub fn tool_call_cap_in(message: &str) -> Option<u32> {
    let rest = message.split_once("(maxToolCalls ")?.1;
    rest.split(')').next()?.parse().ok()
}

/// The first line of a report for a child or lane whose tool-call cap ran out; the cap is read from
/// the spent message. `None` for any other message.
pub fn blocked_line(message: &str) -> Option<String> {
    tool_call_cap_in(message).map(|cap| format!("BLOCKED maxToolCalls {cap}"))
}

/// The report a lane or child leaves when a budget ran out: the BLOCKED maxToolCalls line for a
/// tool-call cap unless its own text already opens with a verdict, then its own text (a lane's
/// ends with its handover line), then the spent message once.
pub fn cap_report(message: &str, own: Option<&str>) -> String {
    let own = own.filter(|text| !text.is_empty());
    let opens_with_verdict =
        own.is_some_and(|text| text.starts_with("BLOCKED") || text.starts_with("ISSUES"));
    let mut parts: Vec<String> = Vec::new();
    if !opens_with_verdict {
        parts.extend(blocked_line(message));
    }
    parts.extend(own.map(str::to_owned));
    if !own.is_some_and(|text| text.ends_with(message)) {
        parts.push(message.to_owned());
    }
    parts.join("\n\n")
}

/// The line that names the running helper children a budget-ended lane leaves: handed to its successor
/// when `handed_to` is set, else told to save and finish. Each is `id`, or `id (label)`. `None` for none.
pub fn helpers_line(handed_to: Option<&str>, helpers: &[(String, Option<String>)]) -> Option<String> {
    if helpers.is_empty() {
        return None;
    }
    let names = helpers
        .iter()
        .map(|(id, label)| match label {
            Some(label) => format!("{id} ({label})"),
            None => id.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    Some(match handed_to {
        Some(next) => format!("running helpers handed to successor {next}: {names}"),
        None => format!("running helpers told to save and finish: {names}"),
    })
}

/// The message a lane that reached one of its own caps carries. `cap` names the axis: prompt
/// tokens, reply tokens and price have no `SpentKind` of their own, because their count is kept on
/// the lane's row rather than by the chat's [`Budget`].
pub fn message_for_cap(cap: &str) -> String {
    format!("The child spent its budget: {cap} ran out.")
}

/// The message a lane carries when it ran past its wall budget and was cut at the end of its grace.
pub fn message_grace() -> String {
    "budget (grace used): wall time ran out, and the child was given its grace turn.".to_owned()
}

/// The result line a lane that reached its wall cap ends with: the cap it ran out of, the branch its
/// work is on and the commit that holds it, so the next lane, or a revive, continues from that head
/// instead of from zero. `push_error` is the push's failure when the branch did not reach origin,
/// or a `local only...` note when no push was attempted, rendered without the `push failed:` prefix.
pub fn wall_handover(cap_secs: u64, branch: &str, head: &str, push_error: Option<&str>) -> String {
    let mut line = format!("ended on wall-time cap: wallSecs {cap_secs}s; branch {branch} head {head}");
    push_note(&mut line, push_error);
    line
}

/// Says why the named head may not be on origin: the push's failure, or a `local only...` note.
fn push_note(line: &mut String, push_error: Option<&str>) {
    if let Some(error) = push_error {
        if error.starts_with("local only") {
            line.push_str(&format!("; {error}"));
        } else {
            line.push_str(&format!("; push failed: {error}"));
        }
    }
}

/// What a lane a cap ended leaves its parent to continue from.
pub struct Handover<'a> {
    pub place: Place<'a>,
    /// `None` for a lane with no worktree of its own.
    pub leftovers: Option<Leftovers<'a>>,
    /// The todo items still open, in list order.
    pub open_steps: &'a [String],
}

/// Where the lane's work is.
pub enum Place<'a> {
    /// No branch holds the lane's work, for the reason given.
    NoBranch(&'a str),
    Branch {
        branch: &'a str,
        head: &'a str,
        push_error: Option<&'a str>,
    },
}

/// What became of the work the lane had not committed.
pub enum Leftovers<'a> {
    Clean,
    /// The only changes are in paths the settle's save leaves out.
    Skipped,
    SavedAs { wip: &'a str, commit: &'a str },
    SavedOn { wip: &'a str },
    NotSaved(&'a str),
    Unknown,
}

impl Handover<'_> {
    /// The handover as one line: step titles and errors lose their newlines.
    pub fn line(&self) -> String {
        let flat = |text: &str| text.replace(['\r', '\n'], " ");
        let mut line = String::from("handover: ");
        match &self.place {
            Place::NoBranch(reason) => line.push_str(&format!("no branch ({reason})")),
            Place::Branch { branch, head, push_error } => {
                line.push_str(&format!("branch {branch} head {head}"));
                push_note(&mut line, push_error.map(flat).as_deref());
            }
        }
        if let Some(leftovers) = &self.leftovers {
            line.push_str("; uncommitted changes: ");
            match leftovers {
                Leftovers::Clean => line.push_str("none"),
                Leftovers::Skipped => line.push_str("only in paths the settle does not save"),
                Leftovers::SavedAs { wip, commit } => {
                    line.push_str(&format!("saved as {wip} {commit}"));
                }
                Leftovers::SavedOn { wip } => line.push_str(&format!("saved on {wip}")),
                Leftovers::NotSaved(reason) => {
                    line.push_str(&format!("not saved: {}", flat(reason)));
                }
                Leftovers::Unknown => line.push_str("unknown"),
            }
        }
        line.push_str("; unfinished steps: ");
        if self.open_steps.is_empty() {
            line.push_str("none listed");
        } else {
            let steps: Vec<String> = self.open_steps.iter().map(|step| flat(step)).collect();
            line.push_str(&steps.join(" | "));
        }
        line
    }
}

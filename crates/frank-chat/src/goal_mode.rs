//! `/goal`: one objective the chat works on in bounded rounds, each round ending in a handoff.
//!
//! The round driver lives in the chat's idle loop beside `/loop`'s (`app/goaling.rs`): a round is
//! one `turn`, awaited inline, so two rounds never overlap and a user message typed between them
//! takes its own turn first. The bounds, the prompt and the handoff schema are `frank_runtime::goal`'s;
//! this module holds only what a `/goal` line asks for and the notice each outcome reports.
//!
//! Source: oh-my-pi `packages/coding-agent/src/goals/runtime.ts` @ 4a780a40cd, the `/goal` command's
//! status and stop words and the continuation the session takes when goal work stops.

use frank_config::text::GoalText;
use frank_fmt::text::fill;
use frank_runtime::goal::Goal;
use frank_session::session::entries::GoalPhase;

/// What a `/goal` line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Start(String),
    Stop,
    /// Continue a goal a resume restored, which is not continued on its own.
    Resume,
    Status,
}

/// Why a `/goal` line was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// `/goal <objective>` while a goal is already on the session.
    AlreadyRunning(GoalPhase),
    Nothing,
}

/// Reads the rest of a `/goal` line: nothing is the status, `stop` stops, `resume` continues a
/// restored goal, and anything else is the objective a new goal starts on.
pub fn parse(rest: &str) -> Request {
    let rest = rest.trim();
    match rest {
        "" => Request::Status,
        "stop" => Request::Stop,
        "resume" => Request::Resume,
        objective => Request::Start(objective.to_owned()),
    }
}

/// Whether a new goal may start while `current` is on the session. A goal that already ended leaves
/// its record for the footer and the status line, and a new objective replaces it.
pub fn refusal(current: Option<&Goal>, request: &Request) -> Option<Refusal> {
    match (request, current) {
        (Request::Start(_), Some(goal)) if goal.phase.is_active() => {
            Some(Refusal::AlreadyRunning(goal.phase))
        }
        (Request::Resume, None) => Some(Refusal::Nothing),
        _ => None,
    }
}

/// The text for a refused `/goal` line.
pub fn refusal_text(refusal: &Refusal, text: &GoalText) -> String {
    match refusal {
        Refusal::AlreadyRunning(phase) => fill(&text.already_running, &[("phase", phase.name())]),
        Refusal::Nothing => text.nothing_to_resume.clone(),
    }
}

/// The footer label for `goal` with `text`.
pub fn footer_label(goal: &Goal, text: &GoalText) -> String {
    fill(
        &text.footer_label,
        &[
            ("round", &goal.round.to_string()),
            ("max", &goal.max_rounds.to_string()),
            ("phase", goal.phase.name()),
        ],
    )
}

/// The notice for a round that is about to start.
pub fn round_notice(goal: &Goal, text: &GoalText) -> String {
    fill(
        &text.round_notice,
        &[
            ("round", &goal.next_round().to_string()),
            ("max", &goal.max_rounds.to_string()),
        ],
    )
}

/// The notice for a goal that ended, whichever way it ended. `reason` names the handoff failure of
/// a goal that stopped on one.
pub fn ended_text(goal: &Goal, reason: Option<&str>, text: &GoalText) -> String {
    let round = goal.round.to_string();
    let summary = goal
        .handoff
        .as_ref()
        .map(|handoff| handoff.summary.clone())
        .unwrap_or_default();
    match goal.phase {
        GoalPhase::Done => fill(
            &text.done_notice,
            &[("round", &round), ("summary", &summary)],
        ),
        // A goal over its token cap stopped at the budget, not at the round bound.
        GoalPhase::LimitReached if goal.token_cap_reached() => fill(
            text.budget_notice.as_deref().unwrap_or(&text.limit_notice),
            &[
                ("tokens", &goal.tokens.to_string()),
                ("max", &goal.max_rounds.to_string()),
                ("summary", &summary),
            ],
        ),
        GoalPhase::LimitReached => fill(
            &text.limit_notice,
            &[("max", &goal.max_rounds.to_string()), ("summary", &summary)],
        ),
        // No handoff was taken, so `round` still counts the finished rounds; the failed one is next.
        GoalPhase::InvalidHandoff => fill(
            &text.invalid_handoff_notice,
            &[
                ("round", &goal.next_round().to_string()),
                ("reason", reason.unwrap_or_default()),
            ],
        ),
        GoalPhase::Stopped => fill(&text.stopped_notice, &[("round", &round)]),
        GoalPhase::Blocked => fill(
            &text.blocked_notice,
            &[
                ("round", &round),
                (
                    "reason",
                    goal.handoff
                        .as_ref()
                        .and_then(|handoff| handoff.blocked.as_deref())
                        .unwrap_or_default(),
                ),
            ],
        ),
        GoalPhase::Idle => fill(
            &text.idle_notice,
            &[
                ("rounds", &goal.idle_rounds.to_string()),
                ("summary", &summary),
            ],
        ),
        GoalPhase::Active => String::new(),
    }
}

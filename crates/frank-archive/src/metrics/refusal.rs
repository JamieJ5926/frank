//! The one classifier that tells a tool call Frank refused on purpose, or a user or a stop cut off,
//! from a call that failed. It reads the first line of the error text; no other file matches refusal
//! or abort text.

use frank_tool_api::dispatch::{DENIED_BY_DENY_LIST, NOT_ALLOWED, denied};
use frank_tool_api::names;
use serde_json::Value;

/// What the gate answers a call it does not let run, for any tool. Such a result has no duration,
/// so these count only for a call that did not run.
///
/// `approval cancelled: ` (`safety_gate.rs`) is not listed: the run was aborted, nothing was refused
/// (see [`is_aborted`]).
const GATE_PREFIXES: &[&str] = &[
    // `frank-agent/src/safety_gate.rs` and `safety_gate/policy.rs`: a deny rule.
    "blocked by deny policy: ",
    // `safety_gate.rs`, `decide`: the tool's approval policy is deny.
    "tool denied by approval policy: ",
    // `safety_gate.rs`: a permission hook's deny, or an approver's (`denied_text`).
    "denied: ",
    // `safety_gate.rs`: a ticket is held and nobody can be asked.
    "approval required: ",
    // `safety_gate.rs`, `unattended_text`: no client was attached to ask.
    "approval not answered: ",
    // `safety_gate.rs`, `await_verdict`: the ticket still waits.
    "approval awaiting an answer: ",
    // `safety_gate.rs`: the ticket ended with no verdict.
    "approval released: ",
    // `frank-agent/src/agent_loop.rs`: a hook blocked the call and gave no reason.
    "Tool execution was blocked",
];

/// The one reason the gate gave before it named the list that refused; older rows hold it.
const DENIED_BEFORE: &str = "tool denied by allowlist";

/// What a call that was cut off answers, as the whole first line.
const ABORTED_LINES: &[&str] = &[
    // `assets/text/common.toml`, `aborted`: the agent loop's answer for a cancelled run.
    "Operation aborted",
    // `frank-tools-lanes/src/tools/task/spawn.rs`.
    "task wait cancelled",
    // `frank-tools-lanes/src/tools/hub.rs`.
    "hub wait was cancelled",
    // `assets/ext/py-eval/runner.py` and `js-eval/runner.js`.
    "cell cancelled",
    // `frank-tools`, `bash`, `jobs` and `tool_trees.rs`: the call's cancel token or its job's fired.
    "Command aborted",
];

/// `frank-agent/src/safety_gate.rs`: the run was cancelled while a call waited for approval.
const APPROVAL_CANCELLED: &str = "approval cancelled: ";

/// Whether an errored call was cut off by a user or a stop, so it neither failed nor was refused.
pub(super) fn is_aborted(line: &str) -> bool {
    ABORTED_LINES.contains(&line) || line.starts_with(APPROVAL_CANCELLED)
}

/// [`is_aborted`] as a SQL condition on `tool_call.error_text`. No listed text holds a quote or a
/// GLOB wildcard.
pub(super) fn aborted_condition() -> String {
    format!(
        "(error_text IN ('{}') OR error_text GLOB '{APPROVAL_CANCELLED}*')",
        ABORTED_LINES.join("', '")
    )
}

/// A text one of `tools` refuses with, whether or not the call ran: the line opens with `prefix` and
/// holds `part` after it. An empty `part` asks for the opening alone.
struct Rule {
    tools: &'static [&'static str],
    prefix: &'static str,
    part: &'static str,
}

impl Rule {
    fn says(&self, line: &str) -> bool {
        line.strip_prefix(self.prefix)
            .is_some_and(|rest| rest.contains(self.part))
    }
}

/// `frank-agent/src/agent_loop.rs`, `refuse`, with the reason `frank-runtime/src/runtime/build.rs`
/// gives it: any tool, and only a call that did not run. Truncated and malformed arguments open the
/// same way and are failures.
const SPENT_BUDGET: Rule = Rule {
    tools: &[],
    prefix: "Tool call \"",
    part: "\" was not executed: the child spent its tool-call budget",
};

const BASH: &[&str] = &[names::BASH.as_str()];
const TASK: &[&str] = &[names::TASK.as_str()];
const YIELD: &[&str] = &[names::YIELD.as_str()];
const HUB: &[&str] = &[names::HUB.as_str()];
/// The one tool that asks `ReadScope::admit` (`frank-tools/src/read/load.rs`).
const READ: &[&str] = &[names::READ.as_str()];
/// The tools whose writes `frank-sandbox/src/write_scope.rs` checks.
const WRITERS: &[&str] = &[
    names::EDIT.as_str(),
    names::WRITE.as_str(),
    names::AST_REWRITE.as_str(),
    "generate_image",
    "tts",
];

const TOOL_RULES: &[Rule] = &[
    // `frank-daemon/src/lane_workspace/mod.rs`, `GitError`, and `lane_workspace/shell_guard.rs`,
    // `shell_refusal`.
    Rule {
        tools: BASH,
        prefix: "lane workspace is read-only: ",
        part: "",
    },
    Rule {
        tools: BASH,
        prefix: "git stash is refused",
        part: "",
    },
    // `frank-daemon/src/lane_workspace/shell_guard.rs`: git against the main worktree.
    Rule {
        tools: BASH,
        prefix: "refused: git ",
        part: "",
    },
    // `frank-daemon/src/lane_workspace/cargo.rs`.
    Rule {
        tools: BASH,
        prefix: "cargo is not run from a read-only seat",
        part: "",
    },
    // `frank-tools/src/bash/invoke.rs`: a search from `/`, or a command a tool replaces.
    Rule {
        tools: BASH,
        prefix: "Blocked: `find /` walks the whole machine",
        part: "",
    },
    Rule {
        tools: BASH,
        prefix: "Blocked: use the ",
        part: "",
    },
    // `frank-sandbox/src/lib.rs`: what the sandbox cannot run.
    Rule {
        tools: BASH,
        prefix: "unsupported-capability: ",
        part: "",
    },
    // `frank-tools-lanes/src/tools/task/spawn.rs`.
    Rule {
        tools: TASK,
        prefix: "task refused, no child spawned",
        part: "",
    },
    // `spawn.rs`: a job under `task.inlineMaxBytes`.
    Rule {
        tools: TASK,
        prefix: "task: this job is one small thing (",
        part: "",
    },
    // `spawn.rs`: a run whose delegation is off.
    Rule {
        tools: TASK,
        prefix: "delegation off: this agent runs at delegation off",
        part: "",
    },
    // `frank-tools-lanes/src/tools/task/subagents.rs`: past `task.serialLaunchLimit`.
    Rule {
        tools: TASK,
        prefix: "task: ",
        part: " single-item calls in a row",
    },
    // What `spawn.rs` answered before it put this text under `task refused`; older rows hold it.
    Rule {
        tools: TASK,
        prefix: "model overrides are off (task.allowModelOverride = false)",
        part: "",
    },
    // `frank-tools-lanes/src/tools/yield_tool/blocked.rs`.
    Rule {
        tools: YIELD,
        prefix: "BLOCKED refused: ",
        part: "",
    },
    // The project's landing script.
    Rule {
        tools: YIELD,
        prefix: "READY refused: ",
        part: "",
    },
    // `frank-tools-lanes/src/tools/yield_tool.rs` and `yield_tool/{blocked,code_shape}.rs`.
    Rule {
        tools: YIELD,
        prefix: "yield rejected the result: ",
        part: "",
    },
    Rule {
        tools: YIELD,
        prefix: YIELD_STOPPED,
        part: "",
    },
    // `frank-tools-lanes/src/tools/hub.rs`.
    Rule {
        tools: HUB,
        prefix: "only the root may read another agent's inbox",
        part: "",
    },
    // `frank-sandbox/src/write_scope.rs`, `check_scope`.
    Rule {
        tools: WRITERS,
        prefix: "path is outside the write scope: ",
        part: "",
    },
    // `frank-sandbox/src/lib.rs` and `frank-fs/src/path_utils.rs`: a write outside the workspace.
    Rule {
        tools: WRITERS,
        prefix: "path escapes cwd: ",
        part: "",
    },
    // `frank-tool-api/src/api.rs`, `ReadScope::admit`: bare from a format reader, and behind the
    // path from a plain read (`frank-tools/src/read.rs`).
    Rule {
        tools: READ,
        prefix: "read outside the read scope: ",
        part: "",
    },
    Rule {
        tools: READ,
        prefix: "cannot read ",
        part: ": read outside the read scope: ",
    },
];

const YIELD_STOPPED: &str = "yield stopped this child: ";
/// In a [`YIELD_STOPPED`] line, marks a payload that stayed empty or off schema
/// (`yield_tool.rs`): the child failed, nothing was refused.
const PAYLOAD_FAILURE: &str = " payload(s) in a row";

/// The two parts of `check_main_checkout`'s refusal (`frank-sandbox/src/write_scope.rs`), which
/// opens with the path and so has no prefix to match.
const MAIN_CHECKOUT: [&str; 2] = [
    " is in the main checkout ",
    ", which this lane may not write",
];

/// Whether an errored call of `tool` was refused by Frank rather than failed. `line` is the first
/// line of its error text, `ran` whether its result carries a duration, and `details` the result's
/// details where the caller has them.
pub(super) fn is_refusal(tool: &str, line: &str, ran: bool, details: Option<&Value>) -> bool {
    // `write` runs other tools as devices and records their result under its own name.
    let device = tool == names::WRITE.as_str();
    let named = |tools: &[&str]| device || tools.contains(&tool);
    // `yield_tool/results.rs`, `refusal`: a retry that names the case it was refused for. A retry
    // with no case is a payload the child got wrong.
    if named(YIELD)
        && details
            .and_then(|details| details.get("yield"))
            .is_some_and(|mark| {
                mark.get("status").and_then(Value::as_str) == Some("retry")
                    && mark.get("case").is_some()
            })
    {
        return true;
    }
    // `frank-tool-api/src/dispatch.rs`, `denied`: the run's filter does not grant the tool. Exact,
    // so program output that only starts with the text stays a failure.
    if [DENIED_BY_DENY_LIST, NOT_ALLOWED, DENIED_BEFORE].iter().any(|reason| {
        line.strip_prefix(&denied(reason, ""))
            .is_some_and(|name| name == tool || device && !name.is_empty() && !name.contains(' '))
    }) {
        return true;
    }
    if !ran && GATE_PREFIXES.iter().any(|prefix| line.starts_with(prefix)) {
        return true;
    }
    if !ran && SPENT_BUDGET.says(line) {
        return true;
    }
    if named(WRITERS) && MAIN_CHECKOUT.iter().all(|part| line.contains(part)) {
        return true;
    }
    TOOL_RULES.iter().any(|rule| {
        named(rule.tools)
            && rule.says(line)
            && !(rule.prefix == YIELD_STOPPED && line.contains(PAYLOAD_FAILURE))
    })
}

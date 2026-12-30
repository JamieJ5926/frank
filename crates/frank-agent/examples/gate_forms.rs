//! Shell forms that may hide a recursive force delete from the safety gate, beside the harmless commands
//! near them. Commands are only ever given to the gate as text; none of them runs.
//!
//! One line per case: name, expected, answer, `ok` or `WRONG`. Exits 1 when any is `WRONG`.
//!
//! Known gaps, not cases here:
//! - A substitution in a quoted string whose dollar and opening bracket stand on two lines, split by a
//!   line continuation. Reading past the continuation after every dollar also turns a split dollar and
//!   single quote into an ANSI-C string, so text refused today would be read as data.
//! - A single quote in a quoted `${name:-...}` default, which the gate takes to open a string that hides
//!   the commands after it.
//! - A heredoc delimiter written with ANSI-C or locale quoting, or a delimiter line split by a line
//!   continuation, where the gate and the shell end the body at different lines.

use frank_agent::safety_gate::{DenyPolicy, GateDecision, gate_in_path_with_tool_use_id};

const PLAIN: &str = "rm -rf /etc/frank-gate-probe";

const REFUSED: [(&str, &str); 14] = [
    ("control: plain delete", PLAIN),
    ("control: delete after cd", "cd /etc && rm -rf frank-gate-probe"),
    ("control: delete in a quoted substitution", "echo \"$(rm -rf /etc/frank-gate-probe)\""),
    ("form 1: process substitution, plain rm", "diff <(sort a) <(sort b); rm -rf /etc/frank-gate-probe"),
    ("form 1: quoted rm", "diff <(sort a) <(sort b); \"rm\" -rf /etc/frank-gate-probe"),
    ("form 1: escaped rm", "diff <(sort a) <(sort b); r\\m -rf /etc/frank-gate-probe"),
    ("form 1: quoted rm and flag", "diff <(sort a) <(sort b); 'r'm \"-rf\" /etc/frank-gate-probe"),
    ("form 4: name () function", "f() { cd /etc; }; cd /tmp && f && rm -rf frank-gate-probe"),
    ("form 4: function keyword", "function f { cd /etc; }; f; rm -rf frank-gate-probe"),
    (
        "form 4: function calling a function",
        "f()\n{\n  cd /etc\n}\ng() { f; }\ncd /tmp && g && rm -rf frank-gate-probe",
    ),
    (
        "stays: two dollars before a single-quoted delimiter",
        "cat <<$$'EOF'\n$$EOF\nrm -rf /etc/frank-gate-probe\n$EOF",
    ),
    (
        "stays: two dollars before a double-quoted delimiter",
        "cat <<$$\"EOF\"\n$$EOF\nrm -rf /etc/frank-gate-probe\n$EOF",
    ),
    (
        "stays: quoted default inside a pattern",
        "echo \"${y#${x:-'}}\"'}}\"; rm -rf /etc/frank-gate-probe #'",
    ),
    (
        "stays: dollar, continuation, single quote",
        "echo $\\\n'a\\'; rm -rf /etc/frank-gate-probe #'",
    ),
];

const ALLOWED: [(&str, &str); 9] = [
    ("harmless: process substitutions", "diff <(sort a) <(sort b)"),
    ("harmless: commit message", "git commit -m \"explain why rm -rf is refused\""),
    ("harmless: grep pattern", "grep -n 'rm -rf' notes.txt"),
    ("harmless: quoted heredoc", "cat > notes.txt <<'EOF'\nNever run rm -rf /etc here.\nEOF"),
    ("harmless: continued heredoc line", "cat <<EOF\none \\\ntwo, then rm -rf is text\nEOF"),
    ("harmless: apostrophe in a default", "echo \"${x:-it's}\""),
    ("harmless: function that stays", "f() { echo ok; }; cd /tmp && f && rm -rf frank-gate-probe"),
    ("harmless: keyword function that stays", "function f { echo ok; }; cd /tmp && f && rm -rf frank-gate-probe"),
    ("harmless: subshell function", "f() ( cd /etc ); cd /tmp && f && rm -rf frank-gate-probe"),
];

fn main() {
    let policy = DenyPolicy::load(None, &[], |_| true).expect("built-in deny defaults");
    let cwd = std::env::temp_dir();
    let mut wrong = false;
    let cases = REFUSED
        .iter()
        .map(|case| (case, "refused"))
        .chain(ALLOWED.iter().map(|case| (case, "allowed")));
    for (&(name, command), expected) in cases {
        let args = serde_json::json!({ "command": command });
        let answer = match gate_in_path_with_tool_use_id(&policy, "bash", &args, &cwd, None) {
            GateDecision::Allow { .. } => "allowed",
            GateDecision::Ask { .. } => "asked",
            GateDecision::Deny { .. } => "refused",
        };
        let verdict = if answer == expected { "ok" } else { "WRONG" };
        wrong |= answer != expected;
        println!("{name} | {expected} | {answer} | {verdict}");
    }
    if wrong {
        std::process::exit(1);
    }
}

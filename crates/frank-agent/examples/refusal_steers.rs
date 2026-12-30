//! A refused call names the call to make next, and that call is not refused.
//!
//! Each case refuses a command, prints the verbatim refusal, then checks the
//! named next call is allowed and prints it.

use frank_agent::safety_gate::DenyPolicy;
use serde_json::{Value, json};
use std::path::Path;

/// The shipped `safety.bashRefuse` entries. They are the `DEFAULTS` of `frank-settings`, which this crate
/// does not depend on, so they are read from its source: each entry is one `'...',` line of that list.
fn shipped_refuse() -> Vec<String> {
    const SOURCE: &str = include_str!("../../frank-settings/src/safety.rs");
    const OPEN: &str = "bashRefuse = [\n";
    let start = SOURCE.find(OPEN).expect("bashRefuse list in safety.rs") + OPEN.len();
    let end = start + SOURCE[start..].find("\n]\n").expect("end of the bashRefuse list");
    SOURCE[start..end]
        .lines()
        .filter_map(|line| line.strip_prefix('\'')?.strip_suffix("',"))
        .map(str::to_owned)
        .collect()
}

fn policy(refuse: &[String]) -> DenyPolicy {
    DenyPolicy::load(None, refuse, |_| true).expect("the shipped policy loads")
}

/// Refuses `command` under `seat`, checks the refusal names `names`, prints it, then checks the
/// named next call `next_tool` with `next_args` is allowed and prints it.
fn case(seat: &DenyPolicy, cwd: &Path, command: &str, names: &str, next_tool: &str, next_args: Value) {
    let reason = seat
        .deny_hit("bash", &json!({ "command": command }), cwd)
        .unwrap_or_else(|| panic!("`{command}` is refused"));
    assert!(reason.contains(names), "the refusal of `{command}` names `{names}`: {reason}");
    println!("{command}");
    println!("{reason}");
    println!("next call {next_tool} {next_args} -> allowed");
    assert!(
        seat.deny_hit(next_tool, &next_args, cwd).is_none(),
        "the next call {next_tool} {next_args} is allowed"
    );
}

fn main() {
    let refuse = shipped_refuse();
    let seat = policy(&refuse);
    let read_only = policy(&refuse).read_only_seat();
    let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));

    case(
        &seat,
        cwd,
        "sed -i s/a/b/ f",
        r#"edit {"path""#,
        "edit",
        json!({ "path": "f", "edits": [{ "oldText": "a", "newText": "b" }] }),
    );
    case(
        &seat,
        cwd,
        "ls > out.log",
        r#"write {"path""#,
        "write",
        json!({ "path": "out.log", "content": "" }),
    );
    case(&read_only, cwd, "ls > out.log", "Nothing ran: call bash again", "bash", json!({ "command": "ls" }));
}

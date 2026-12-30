//! Proof that the panel document drops an ended lane's last tool call and keeps a running lane's.
//! Builds a document from one failed and one running row with the real feed builder, prints each
//! checked row and exits 1 on the first failed check.

#![allow(unused_crate_dependencies)]

use frank_daemon::feed::{self, PanelFeed, SessionFacts};
use frank_panel_wire::{LaneInfo, SessionPhase};
use serde_json::{Value, json};

const SETTLED_TOOL_TEXT: &str = "settled-last-tool-sentinel";
const RUNNING_TOOL_TEXT: &str = "running-last-tool-sentinel";

fn check(ok: bool, what: &str) {
    if !ok {
        println!("FAIL: {what}");
        std::process::exit(1);
    }
}

fn lane(row: Value) -> LaneInfo {
    serde_json::from_value(row).expect("a lane row decodes")
}

/// The row of `section` whose id is `id`, printed as it is checked.
fn row<'a>(document: &'a Value, section: &str, id: &str) -> &'a Value {
    let found = document[section]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == id));
    let Some(found) = found else {
        println!("FAIL: {section} has no row {id}");
        std::process::exit(1);
    };
    println!("{section} {found}");
    found
}

fn main() {
    let lanes = vec![
        lane(json!({
            "id": "lane-settled",
            "label": "SettledUnit",
            "displayName": "SettledUnit",
            "depth": 0,
            "seat": "implementer",
            "state": "failed",
            "action": "failed",
            "startedMs": 1_000,
            "settledMs": 2_000,
            "lastTool": { "name": "yield", "args": { "report": SETTLED_TOOL_TEXT } },
            "error": "settled error text",
            "failed": true,
            "report": "settled report text",
        })),
        lane(json!({
            "id": "lane-running",
            "label": "RunningUnit",
            "displayName": "RunningUnit",
            "depth": 0,
            "seat": "implementer",
            "state": "running",
            "action": "generating",
            "startedMs": 1_000,
            "lastTool": { "name": "bash", "args": { "command": RUNNING_TOOL_TEXT } },
        })),
    ];
    let agents = PanelFeed::new().agents(&lanes);
    let facts = SessionFacts {
        id: None,
        name: None,
        turn: 0,
        queued: 0,
        phase: SessionPhase::Idle,
        started_at_ms: None,
        last_event_ms: None,
        live: None,
        model_id: String::new(),
        provider: None,
        thinking_level: None,
        window_tokens: None,
        last_reply: None,
        retry: None,
        compaction: None,
        todos: Vec::new(),
        asks: Vec::new(),
        jobs: Vec::new(),
        subagents: Vec::new(),
        lanes,
        chars_per_token: 4,
        devices: Vec::new(),
        machine: None,
        replies: Vec::new(),
    };
    let state = feed::document(&facts, &agents, &[], Vec::new(), 200);
    let text = serde_json::to_string(&state).expect("the document serializes");
    let document: Value = serde_json::from_str(&text).expect("the document parses");

    for section in ["lanes", "agents"] {
        let settled = row(&document, section, "lane-settled");
        check(
            settled.get("lastTool").is_none(),
            &format!("{section}: settled row carries lastTool"),
        );
        println!("{section} settled lastTool=absent");
        check(settled["state"] == "failed", &format!("{section}: settled state"));
        check(settled["label"] == "SettledUnit", &format!("{section}: settled label"));

        let running = row(&document, section, "lane-running");
        check(
            running["lastTool"]["args"]["command"] == RUNNING_TOOL_TEXT,
            &format!("{section}: running row lost lastTool"),
        );
        println!("{section} running lastTool=present");
    }

    let settled = row(&document, "lanes", "lane-settled");
    check(settled["displayName"] == "SettledUnit", "lanes: settled displayName");
    check(settled["error"] == "settled error text", "lanes: settled error");
    check(settled["report"] == "settled report text", "lanes: settled report");

    let settled = row(&document, "agents", "lane-settled");
    check(settled["role"] == "implementer", "agents: settled role");
    check(settled["lane"] == "lane-settled", "agents: settled lane");
    check(settled["lastEvent"] == "yield", "agents: settled lastEvent");

    check(
        !text.contains(SETTLED_TOOL_TEXT),
        "the document still carries the settled row's tool text",
    );
    println!("PASS: settled tool text absent from the whole document");
}

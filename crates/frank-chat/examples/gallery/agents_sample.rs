//! The Agents tab's sample for the gallery: the root row, the chat's direct children, a grandchild and another chat's lane.

use frank_sidebar as sidebar;

/// Publishes the sample Agents feed to the sidebar.
pub fn publish() {
    let row = |lane: &str, name: Option<&str>, parent: Option<&str>, session_id: Option<&str>, state: &str, section| {
        sidebar::OrchestratedAgentSnapshot {
            lane: lane.to_owned(),
            parent: parent.map(str::to_owned),
            session_id: session_id.map(str::to_owned),
            seat: None,
            model: None,
            step: None,
            state: state.to_owned(),
            input_tokens: None,
            output_tokens: None,
            cached_tokens: None,
            cost_usd: None,
            dispatched_at: None,
            duration_ms: None,
            last_activity_at: None,
            action: None,
            last_tool: None,
            streaming: None,
            display_name: name.map(str::to_owned),
            section,
            error: None,
            revivable: false,
            playbook: None,
            machine: None,
            project: None,
            session_cwd: None,
        }
    };
    let chat = Some("gallery-chat");
    let active = frank_types::AgentSection::Active;
    let completed = frank_types::AgentSection::Completed;
    sidebar::publish_host_snapshot(vec![
        row("main", None, None, None, "running", active),
        row("child-docs", Some("Child reading docs"), None, chat, "running", active),
        row("child-done", Some("Child finished"), None, chat, "completed", completed),
        row("grandchild-search", Some("Grandchild search"), Some("child-docs"), None, "running", active),
        row("other-lane", Some("Other chat's lane"), None, None, "running", active),
    ]);
    sidebar::daemon_answered();
}

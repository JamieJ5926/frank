//! v2's hook tally as old Frank's Hooks tab rows.
//!
//! Old Frank's reader (`frank_sidebar::hook_live`) paints one row per `HookRow`: the
//! entry's name, its event, what it matches, how often it ran, how often it was refused and its
//! last run. v2's panel document carries the same facts per declared extension hook, so the whole
//! set is published into the rows the reader already reads. A hook that nobody declares
//! leaves no row, exactly as a bus with no entries leaves the tab empty.

use frank_sidebar::hook_live::{self, HookRow};
use frank_types::hook::HookEvent;
use frank_panel_wire::HookInfo;

use super::super::Ui;

pub(super) fn publish(ui: &Ui<'_>) {
    let hooks = ui
        .document
        .as_ref()
        .and_then(|document| document.hooks.as_deref())
        .unwrap_or_default();
    fill(hooks);
}

/// Publishes the feed's hooks into the rows the Hooks tab reads. A `SessionEnd` hook has no
/// row: old Frank's event names (the wire names `event` carries) have no session-end variant, and that
/// tab is kept as it was approved.
pub(crate) fn fill(hooks: &[HookInfo]) {
    hook_live::publish(hooks.iter().filter_map(row).collect());
}

fn row(hook: &HookInfo) -> Option<HookRow> {
    Some(HookRow {
        name: hook.name.clone(),
        event: event(hook.event)?,
        matcher: hook.guards.clone(),
        fired: hook.fired,
        // v2 counts refusals; a run that failed or timed out leaves no count of its own.
        denied: hook.refused,
        refusal: hook.last.as_ref().and_then(|last| match last.outcome {
            frank_types::hook::HookOutcome::Refused => {
                Some(last.reason.clone().unwrap_or_default())
            }
            frank_types::hook::HookOutcome::Allowed
            | frank_types::hook::HookOutcome::TimedOut
            | frank_types::hook::HookOutcome::Failed => None,
        }),
    })
}

fn event(event: HookEvent) -> Option<&'static str> {
    Some(match event {
        HookEvent::SessionStart => "SessionStart",
        HookEvent::UserPromptSubmit => "UserPromptSubmit",
        HookEvent::PreToolUse => "PreToolUse",
        HookEvent::PostToolUse => "PostToolUse",
        HookEvent::PermissionRequest => "PermissionRequest",
        HookEvent::Stop => "Stop",
        HookEvent::SessionEnd
        | HookEvent::ModelSelect
        | HookEvent::ThinkingLevelSelect
        | HookEvent::SessionInfoChanged
        | HookEvent::McpServersChange
        | HookEvent::AgentSettled
        | HookEvent::Context
        | HookEvent::ContextWithSystem
        | HookEvent::SessionBeforeTree
        | HookEvent::UserBash => return None,
    })
}

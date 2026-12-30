use frank_runtime::generation::{ReloadOutcome, Surface};
use frank_mcp::mcp::reload::SurfaceResult;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[
    CommandDef {
        command: Command::Reload,
        timing: Timing::Immediate,
        name: "reload",
        description: "Reload settings, seats, skills and MCP rows between turns.",
        argument_hint: None,
        arguments: no_arguments,
    },
];

/// `/reload`: reloads the surfaces and reports each one. During a reply the daemon swaps the
/// shared generation at once and leaves the agent rebuild for the reply's end.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat) -> bool {
    match chat.reload().await {
        Ok(outcome) => {
            ui.refresh_commands(chat);
            if let Err(error) = ui.apply_approvals(chat.trust_override()) {
                ui.state.push_error(format!("{error:#}"));
            }
            ui.state.push_notice(report(&outcome));
        }
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
    for warning in chat.take_warnings() {
        ui.state.push_warning(warning);
    }
    true
}

/// The `/reload` report: one line per surface, in surface order.
fn report(outcome: &ReloadOutcome) -> String {
    let mut lines: Vec<String> = outcome
        .surfaces
        .iter()
        .map(|(surface, result)| reload_line(*surface, result))
        .collect();
    lines.push(format!("reload: {}", prompt_detail(&outcome.prompt)));
    lines.join("\n")
}

/// One line for a profile switch: the subsystems the reload changed or kept, `; `-joined behind a
/// single `reload:`. `None` when every subsystem was unchanged.
pub(in crate) fn changed_summary(outcome: &ReloadOutcome) -> Option<String> {
    let mut parts: Vec<String> = outcome
        .surfaces
        .iter()
        .filter(|(_, result)| !matches!(result, SurfaceResult::Unchanged))
        .map(|(surface, result)| reload_detail(*surface, result))
        .collect();
    if !matches!(outcome.prompt, SurfaceResult::Unchanged) {
        parts.push(prompt_detail(&outcome.prompt));
    }
    (!parts.is_empty()).then(|| format!("reload: {}", parts.join("; ")))
}

/// The text after `reload: ` for the prompt row. Names only, never prompt text.
fn prompt_detail(result: &SurfaceResult) -> String {
    match result {
        SurfaceResult::Unchanged => "prompt unchanged".to_string(),
        SurfaceResult::Kept { error } => format!("prompt kept previous ({})", kept_error(error)),
        SurfaceResult::Applied { new_agent, .. } => {
            format!("prompt applied (new agent: {})", new_agent.join(", "))
        }
    }
}

fn kept_error(error: &str) -> String {
    error
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn reload_line(surface: Surface, result: &SurfaceResult) -> String {
    format!("reload: {}", reload_detail(surface, result))
}

fn reload_detail(surface: Surface, result: &SurfaceResult) -> String {
    let label = surface_label(surface);
    match result {
        SurfaceResult::Unchanged => format!("{label} unchanged"),
        SurfaceResult::Kept { error } => format!("{label} kept previous ({})", kept_error(error)),
        SurfaceResult::Applied {
            live,
            next_turn,
            new_agent,
            new_process,
        } => {
            if surface == Surface::Children {
                let items: Vec<&str> = new_agent
                    .iter()
                    .chain(new_process)
                    .chain(live)
                    .map(String::as_str)
                    .collect();
                return format!("{label} {}", items.join(", "));
            }
            let mut buckets = Vec::new();
            if !next_turn.is_empty() {
                buckets.push(format!("next turn: {}", next_turn.join(", ")));
            }
            if !new_agent.is_empty() {
                buckets.push(format!("new agent: {}", new_agent.join(", ")));
            }
            if !new_process.is_empty() {
                buckets.push(format!("new process: {}", new_process.join(", ")));
            }
            if !live.is_empty() {
                buckets.push(format!("live: {}", live.join(", ")));
            }
            if buckets.is_empty() {
                format!("{label} applied")
            } else {
                format!("{label} applied ({})", buckets.join("; "))
            }
        }
    }
}

fn surface_label(surface: Surface) -> &'static str {
    match surface {
        Surface::Settings => "settings",
        Surface::Models => "models",
        Surface::Accounts => "accounts",
        Surface::Seats => "seats",
        Surface::Skills => "skills",
        Surface::Themes => "themes",
        Surface::Children => "children",
    }
}


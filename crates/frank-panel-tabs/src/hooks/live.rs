//! The Hooks tab's view: which hooks draw under which heading, and the words for one hook's
//! outcome. The rows themselves come from the panel document, so this module holds no hook state.

use frank_tui_chat::chat::PanelLook;
use frank_types::hook::{HookBand, HookOutcome};
use frank_panel_wire::HookInfo;

use crate::local_clock;

/// The hooks drawing under one heading, in document order.
pub struct Grouped<'a> {
    pub band: HookBand,
    pub hooks: Vec<&'a HookInfo>,
}

/// The tab's whole view: the groups to draw, and the hook the detail block describes.
pub struct View<'a> {
    pub groups: Vec<Grouped<'a>>,
    pub focus: Option<&'a HookInfo>,
}

impl View<'_> {
    /// Whether `hook` is the hook the cursor points at.
    pub fn is_selected(&self, hook: &HookInfo) -> bool {
        self.focus.is_some_and(|focus| std::ptr::eq(focus, hook))
    }

    /// The body row `hook` draws on in the tab's list. Each heading and each hook is one row; the
    /// detail block below the list is not counted.
    pub fn row_of(&self, hook: &HookInfo) -> Option<usize> {
        let mut row = 0;
        for group in &self.groups {
            row += 1;
            for &candidate in &group.hooks {
                if std::ptr::eq(candidate, hook) {
                    return Some(row);
                }
                row += 1;
            }
        }
        None
    }
}

/// Groups `hooks` under the bands they belong to, pre hooks first. The cursor indexes that draw
/// order, and the hook it names is the one the detail block describes. The hooks come from the
/// panel document, so a redraw with the same cursor describes the same hook.
pub fn view(hooks: &[HookInfo], selected: usize) -> View<'_> {
    let mut groups = Vec::new();
    for band in [HookBand::Pre, HookBand::Post, HookBand::Other] {
        let found: Vec<&HookInfo> = hooks
            .iter()
            .filter(|hook| hook.event.band() == band)
            .collect();
        if !found.is_empty() {
            groups.push(Grouped { band, hooks: found });
        }
    }
    let focus = groups
        .iter()
        .flat_map(|group| group.hooks.iter().copied())
        .nth(selected);
    View { groups, focus }
}

/// The right-hand text of one hook row: its last outcome, when it last ran, then how often it ran.
pub fn summary(look: &PanelLook, hook: &HookInfo) -> String {
    let counts = look
        .theme
        .panel_hook_counts
        .replace("{fired}", &hook.fired.to_string())
        .replace("{refused}", &hook.refused.to_string());
    match &hook.last {
        Some(run) => format!(
            "{} {} · {counts}",
            outcome(look, hook),
            local_clock(run.at_ms)
        ),
        None => counts,
    }
}

/// What the last run did, in a word. A timed-out run keeps the time it took. A refusal's reason is
/// the detail block's, so the row keeps room for its time and counts.
pub fn outcome(look: &PanelLook, hook: &HookInfo) -> String {
    let Some(run) = &hook.last else {
        return look.theme.panel_hook_none.clone();
    };
    match run.outcome {
        HookOutcome::Allowed => look.theme.panel_hook_allowed.clone(),
        HookOutcome::Refused => look.theme.panel_hook_refused.clone(),
        HookOutcome::TimedOut => look
            .theme
            .panel_hook_timed_out
            .replace("{elapsed}", &run.elapsed_ms.to_string()),
        HookOutcome::Failed => look.theme.panel_hook_failed.clone(),
    }
}

/// The selected hook's last refusal: when it happened and why, or `none`.
pub fn last_refused(look: &PanelLook, hook: &HookInfo) -> String {
    let Some(run) = hook
        .last
        .as_ref()
        .filter(|run| run.outcome == HookOutcome::Refused)
    else {
        return look.theme.panel_hook_none.clone();
    };
    let at = local_clock(run.at_ms);
    match &run.reason {
        Some(reason) => format!("{at} · {reason}"),
        None => at,
    }
}

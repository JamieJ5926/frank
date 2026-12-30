use std::hash::{Hash, Hasher};

use frank_fmt::token_format::TokenFormat;
use frank_panel_wire::SessionPhase;
use frank_runtime::runtime::setup::{Setup, listing};
use frank_settings::prompt::PromptSettings;
use frank_tui::keybindings::{get_keybindings, key_text};
use frank_tui_chat::chat::footer::{DelegationView, UsageBar, UsageReading};

pub(super) fn token_fingerprint(tokens: &TokenFormat<'_>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (
        tokens.plain_below,
        tokens.kilo_decimal_below,
        tokens.kilo_whole_below,
        tokens.mega_decimal_below,
        tokens.giga,
        tokens.decimal_places,
        tokens.kilo_suffix,
        tokens.mega_suffix,
    )
        .hash(&mut hasher);
    hasher.finish()
}
/// The sidechat drawer's hint row: what the keys do while it is open. The ask key is the bound
/// `app.chat.send` and the collapse key is `interrupt_key`; an unbound key drops its part.
pub(super) fn side_hint(log_key: &str, interrupt_key: &str) -> String {
    let ask = get_keybindings()
        .get_keys("app.chat.send")
        .first()
        .map(|key| format!("{} ask", key_text(key)));
    // The hint rows write the Escape key as `esc`.
    let interrupt_key = match interrupt_key {
        "escape" => "esc",
        key => key,
    };
    let collapse = (!interrupt_key.is_empty()).then(|| format!("{interrupt_key} collapse"));
    let log = (!log_key.is_empty()).then(|| format!("{log_key} log"));
    [ask, log, collapse]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The usage segment's reading, and each active window's key (account and window id) with its
/// percent, in the order of `bars`. `None` while the index file is missing or unreadable.
///
/// The text is the busiest window with its reset time as local `HH:MM`; the bars are every active
/// window, and the plan is the one `plans.toml` names for today.
pub(super) fn footer_usage(setup: &Setup) -> Option<(UsageReading, Vec<(String, f64)>)> {
    let index = setup.index_location();
    if !index.path().ok()?.exists() {
        return None;
    }
    let conn = index.open().ok()?.conn;
    let windows = frank_archive::metrics::quota::latest_active(&conn).ok()?;
    let busiest = windows
        .iter()
        .max_by(|a, b| a.used_percent.total_cmp(&b.used_percent))?;
    let keyed = windows
        .iter()
        .map(|window| {
            (
                format!("{}|{}", window.account_key, window.window_id),
                window.used_percent.clamp(0.0, 100.0),
            )
        })
        .collect();
    // With windows of more than one account, each bar names its account, so the bars of two
    // accounts that share a window id (`5h`, `weekly`) can be told apart. One account keeps the bare label.
    let accounts = windows
        .iter()
        .map(|window| &window.account_key)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    // The shown names are read only when a bar names its account. This runs on the footer's usage thread.
    let names = if accounts > 1 {
        frank_archive::accounts::account_names(&setup.agent_dir)
    } else {
        std::collections::BTreeMap::new()
    };
    let bars = windows
        .iter()
        .map(|window| {
            let window_name = frank_archive::accounts::usage::window_label(&window.window_id);
            let label = if accounts > 1 {
                let account = names
                    .get(&window.account_key)
                    .cloned()
                    .unwrap_or_else(|| frank_archive::usage::mask_account(&window.account_key));
                format!("{account} {window_name}")
            } else {
                window_name.to_owned()
            };
            UsageBar {
                label,
                percent: window.used_percent.clamp(0.0, 100.0),
            }
        })
        .collect();
    let reading = UsageReading {
        window: frank_archive::accounts::usage::window_label(&busiest.window_id).to_owned(),
        percent: busiest.used_percent.clamp(0.0, 100.0),
        resets: busiest.cycle_end_ms.and_then(|ms| {
            chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
                .map(|at| at.with_timezone(&chrono::Local).format("%H:%M").to_string())
        }),
        bars,
        plan: frank_diagnostics::usage::plans::current_plan(
            &setup.agent_dir,
            chrono::Local::now().date_naive(),
        ),
    };
    Some((reading, keyed))
}

/// The footer's delegation segment: the level `prompt.delegation` names and the layer that set it,
/// with the layer's label as `frank config show` prints it. `None` when the settings do not load.
pub(super) fn footer_delegation(setup: &Setup) -> Option<DelegationView> {
    let level = setup
        .loaded
        .settings
        .get::<PromptSettings>()
        .default_level()
        .name()
        .to_owned();
    let row = listing::rows(&setup)
        .ok()?
        .into_iter()
        .find(|row| row.id == "prompt.delegation")?;
    Some(DelegationView {
        level,
        source: row.source.label().into_owned(),
    })
}

/// The bars whose percent differs from the previous reading of the same window key, as indices
/// into `next`. A window with no previous reading (the first reading, or a new window) is not
/// changed.
pub(super) fn changed_bars(prev: &[(String, f64)], next: &[(String, f64)]) -> Vec<usize> {
    next.iter()
        .enumerate()
        .filter(|(_, (key, percent))| {
            prev.iter()
                .find(|(old, _)| old == key)
                .is_some_and(|(_, before)| before != percent)
        })
        .map(|(index, _)| index)
        .collect()
}

/// Whether a session in this phase is running a turn, which is what keeps its tab shown.
pub(super) fn tab_busy(phase: SessionPhase) -> bool {
    matches!(
        phase,
        SessionPhase::Running
            | SessionPhase::Reading
            | SessionPhase::Generating
            | SessionPhase::Queued
            | SessionPhase::WaitingOnAsk
            | SessionPhase::AwaitingApproval
    )
}

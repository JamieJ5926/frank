//! `/profile [name]`: opens a picker over the profiles, or switches the chat to a named one
//! without a restart. The switch is the session's own: the chat's setup holds the profile, the
//! config reloads so the new profile's skills, instructions and playbooks are what the next turn
//! reads, and the chat's model repoints to the row the profile names for the root role. Nothing
//! is written to settings.toml unless the command ends in `--save`, which the picker never adds,
//! so picking a profile is a confirmed, reversible switch with a one-line notice. Old Frank's
//! `/profile NAME` (earlier Frank `profile_switch.rs`) is the precedent for
//! the live switch; the folder and `profile.toml` shapes are Frank's own, and the session-only
//! switch follows oh-my-pi's ephemeral `--smol/--slow/--plan` overrides (`main.ts:1948-1954`).
//! The picker's rows and marks are `/model`'s and `/theme`'s (`cmd_model.rs`, `cmd_theme.rs`).

use frank_runtime::profile_table::{self, ProfileRow};
use frank_runtime::runtime::setup::Setup;
use frank_runtime::runtime::{ProfileReport, ProfileSwitch};
use frank_tui_chat::chat::SelectItem;
use frank_fmt::text::fill;

use super::cmd_model::{CURRENT_MARK, NOT_CURRENT_MARK};
use super::commands::reload::changed_summary;
use super::remote::RemoteChat as Chat;
use super::state::{ChatState, Pick, PickRow};

/// `/profile` with no name prints the active profile's role table and opens the profile picker. A
/// name switches this session to it and leaves settings.toml alone; `/profile NAME --save` also
/// writes `activeProfile` for later launches.
pub async fn profile(chat: &Chat, state: &mut ChatState, rest: &str, max_visible: usize) {
    let (name, save) = split_save(rest);
    if name.is_empty() {
        match chat.profile_report().await {
            Ok(report) => {
                let active = report.name.clone();
                state.push_notice(text(&report));
                match Setup::load(chat.trust_override()) {
                    Ok(setup) => {
                        let listed = profile_table::list(&setup.profiles(), &active);
                        let rows = rows(&listed, state.texts());
                        state.open_pick(Pick::Profile, rows, String::new(), active, max_visible);
                    }
                    Err(error) => state.push_error(format!("{error:#}")),
                }
            }
            Err(error) => state.push_error(format!("{error:#}")),
        }
        return;
    }
    switch(chat, state, name, save).await;
}

/// Switches this session to profile `name`, then prints the one-line switch notice.
/// On a busy session the reply names the resolved profile and carries its loader warnings; the
/// warnings print first, then the `savedProfileNotice` notice (`saved_profile_notice`).
pub async fn switch(chat: &Chat, state: &mut ChatState, name: &str, save: bool) {
    match chat.set_profile(name, save).await {
        Ok(reply) if reply.get("applied").and_then(serde_json::Value::as_bool) == Some(false) => {
            let profile_name = reply
                .get("profile")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(name);
            for warning in reply
                .get("warnings")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
            {
                state.push_warning(warning.to_owned());
            }
            let notice = fill(
                &state.texts().saved_profile_notice,
                &[("profile", profile_name)],
            );
            state.push_notice(notice);
            state.set_profile(profile_name.to_owned());
        }
        Ok(reply) => match serde_json::from_value::<ProfileSwitch>(reply) {
            Ok(switched) => {
                state.set_profile(switched.report.name.clone());
                state.push_notice(switch_notice(&switched));
            }
            Err(error) => state.push_error(format!("{error:#}")),
        },
        Err(error) => state.push_error(format!("{error:#}")),
    }
    for warning in chat.take_warnings() {
        state.push_warning(warning);
    }
}

/// The picker's rows: `✓ name · active` on the profile the chat runs, each valued by its name and
/// described by its role-row count.
fn rows(profiles: &[ProfileRow], texts: &frank_theme::chat_theme::Look) -> Vec<PickRow> {
    profiles
        .iter()
        .map(|profile| PickRow {
            item: SelectItem {
                hint: None,
                directory: false,
                value: profile.name.clone(),
                label: format!(
                    "{}{}{}",
                    if profile.active {
                        CURRENT_MARK
                    } else {
                        NOT_CURRENT_MARK
                    },
                    profile.name,
                    if profile.active {
                        texts.profile_active_badge.as_str()
                    } else {
                        ""
                    }
                ),
                description: Some(fill(
                    &texts.profile_roles_format,
                    &[("roles", profile.roles.to_string().as_str())],
                )),
            },
            search: profile.name.clone(),
            default: false,
            current: profile.active,
        })
        .collect()
}

/// The profile name and whether it ends in `--save`.
fn split_save(rest: &str) -> (&str, bool) {
    let rest = rest.trim();
    match rest.strip_suffix("--save") {
        Some(name) => (name.trim(), true),
        None => (rest, false),
    }
}

/// The notice `/profile` prints: the name and the winning model per role, as `frank profile show`
/// prints them, then the profile's playbook rows, then any loader diagnostic.
fn text(report: &ProfileReport) -> String {
    let mut text = profile_table::render(&report.name, &report.roles);
    for row in report
        .rows
        .iter()
        .filter(|row| row.starts_with("playbook "))
    {
        text.push('\n');
        text.push_str(row);
    }
    for diagnostic in &report.diagnostics {
        text.push('\n');
        text.push_str(&format!("warning: {diagnostic}"));
    }
    text
}

/// The one notice a switch prints: the profile (and the model the chat repointed to), then what
/// the reload changed on the same line, then any loader diagnostic. Unchanged subsystems print
/// nothing; `/reload` lists them.
fn switch_notice(switched: &ProfileSwitch) -> String {
    let mut notice = format!("Profile: {}", switched.report.name);
    if let Some(model) = &switched.model {
        notice.push_str(&format!(" (model {model})"));
    }
    if let Some(changed) = changed_summary(&switched.outcome) {
        notice.push_str("; ");
        notice.push_str(&changed);
    }
    for diagnostic in &switched.report.diagnostics {
        notice.push_str(&format!("\nwarning: {diagnostic}"));
    }
    notice
}

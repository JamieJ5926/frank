//! The redesign's tab titles and the eight built-in tabs after Home. `home_tab::with_home` prepends
//! Home, so the built-in head is the nine tabs of `REDESIGN`.

use std::borrow::Cow;
use std::collections::BTreeSet;

use frank_panel_wire::{CredentialInfo, PlanLimit};
use frank_tui::fuzzy_filter;
use frank_tui::utils::{truncate_plain, visible_width};
use frank_tui_chat::chat::PanelLook;
use frank_types::hook::HookOutcome;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::{
    TabDef, TabSource, Title, Tone, agents, devices, inbox, models, sessions, settings, theme,
    tone_colour, usage,
};

/// The Config page under the redesign: one page of five sections, Settings, Extensions and Skills,
/// Hooks, Rules and Providers, in that order. Each section opens with a header line of live counts
/// and a rule; a count the document does not carry prints `-`. The Settings rows are the Settings
/// tab's own rows, and their header prints how many of the keys a filter matched; the other four are
/// built here from the panel document and the configured rules.
///
/// The `/` filter applies to every section: the Settings keys narrow through their own listing, and
/// the other four keep the rows whose painted text matches every token of the same filter. A section
/// the filter leaves no row of is dropped with its header; with no filter every section shows. The
/// word `changed` is about settings alone, so it leaves the other four no row.
fn config_rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let look = source.look;
    let width = usize::from(source.width);
    let document = source.document;
    let filter = source.views.settings.filter.as_str();

    // Built before the header: painting the rows sets the matched count the header prints.
    let setting_rows = (settings::TAB.rows)(source);
    let total = document.settings.as_ref().map(Vec::len);
    let keys = match total {
        Some(total) if !filter.trim().is_empty() => {
            format!("{} of {total}", source.views.settings.matched())
        }
        _ => num(total),
    };
    let mut out = vec![section_header(
        look,
        width,
        "SETTINGS",
        &format!("{keys} keys · / filters · Enter edits · d resets"),
    )];
    out.extend(setting_rows);

    let extensions = document.extensions.as_ref();
    let mut extension_rows = Vec::new();
    if let Some(view) = extensions {
        extension_rows.extend(view.loaded.iter().map(|extension| {
            kv_row(
                look,
                width,
                &extension.name,
                &format!("{} · {}", extension.provides, extension.state),
                extension.state.starts_with("failed"),
            )
        }));
        extension_rows.extend(
            view.skills
                .iter()
                .map(|skill| kv_row(look, width, &skill.name, &skill.description, false)),
        );
    }

    let hooks = document.hooks.as_deref();
    let hook_rows: Vec<Line<'static>> = hooks
        .unwrap_or_default()
        .iter()
        .map(|hook| {
            let mut value = format!(
                "allowed {} · refused {}",
                hook.fired.saturating_sub(hook.refused),
                hook.refused
            );
            match hook.timed_out {
                Some(0) => {}
                Some(count) => value.push_str(&format!(" · {count} timed out")),
                None => {
                    if hook
                        .last
                        .as_ref()
                        .is_some_and(|run| run.outcome == HookOutcome::TimedOut)
                    {
                        value.push_str(" · timed out");
                    }
                }
            }
            kv_row(
                look,
                width,
                &format!("{} {}", hook.event, hook.name),
                &value,
                hook.refused > 0,
            )
        })
        .collect();
    let fired = hooks.map(|hooks| hooks.iter().map(|hook| hook.fired).sum::<u64>());
    let refused = hooks.map(|hooks| hooks.iter().map(|hook| hook.refused).sum::<u64>());

    let rules = source.config_rules;
    let always_apply = rules.iter().filter(|rule| rule.always_apply).count();
    let rule_rows: Vec<Line<'static>> = rules
        .iter()
        .map(|rule| {
            let trigger = if rule.always_apply {
                "always-apply"
            } else {
                "on trigger"
            };
            kv_row(
                look,
                width,
                &rule.name,
                &format!("{} · {trigger}", rule.description),
                false,
            )
        })
        .collect();

    let providers = document.providers.as_deref();
    // The feed has one row per model, and a provider with no model has one row with an empty `id`,
    // so the rows of one provider collapse into one row. A provider is keyed when any of its rows
    // holds a key, and failing when any of its rows has a failing credential. The row's value is,
    // with what must survive the cut first: the accounts at their limit, each distinct reason of
    // the provider's failed requests, each distinct failing credential, the count of account
    // labels the document carries for a keyed or failing provider, then for a provider with no
    // failing credential each distinct credential state of one with no key, else `off` when every
    // row is off, else `ok` with no account at its limit and no failed request (`1 key` when there is
    // a balance and no account label); then the balance.
    let mut groups: Vec<ProviderGroup<'_>> = Vec::new();
    for provider in providers.unwrap_or_default() {
        let mut value = provider.credential.text();
        if provider.off {
            value.push_str(" off");
        }
        let keyed = matches!(
            provider.credential,
            CredentialInfo::Command | CredentialInfo::Env | CredentialInfo::Login
        );
        let failing = matches!(provider.credential, CredentialInfo::Failing { .. });
        let at = groups
            .iter()
            .position(|group| group.name == provider.provider.as_str())
            .unwrap_or_else(|| {
                groups.push(ProviderGroup {
                    name: &provider.provider,
                    values: Vec::new(),
                    failures: Vec::new(),
                    accounts: BTreeSet::new(),
                    keyed: false,
                    off: true,
                });
                groups.len() - 1
            });
        let group = &mut groups[at];
        group.keyed |= keyed;
        group.off &= provider.off;
        group
            .accounts
            .extend(provider.accounts.iter().map(String::as_str));
        if failing && !group.failures.contains(&value) {
            group.failures.push(value.clone());
        }
        if !group.values.contains(&value) {
            group.values.push(value);
        }
    }
    let provider_count = providers.map(|_| groups.len());
    let with_key = providers.map(|_| groups.iter().filter(|group| group.keyed).count());
    let limits = document.plan_limits.as_deref().unwrap_or_default();
    let limit_accounts = limits
        .iter()
        .filter_map(|limit| Some((limit.provider.as_str(), limit.account.as_deref()?)));
    for (provider, account) in limit_accounts {
        if let Some(group) = groups.iter_mut().find(|group| group.name == provider) {
            group.accounts.insert(account);
        }
    }
    let provider_rows: Vec<Line<'static>> = groups
        .iter()
        .map(|group| {
            let at_limit = accounts_at_limit(limits, group.name);
            let failing = !group.failures.is_empty();
            let mut reasons: Vec<&str> = Vec::new();
            for failure in document.request_failures_of(group.name) {
                if !reasons.contains(&failure.reason.as_str()) {
                    reasons.push(&failure.reason);
                }
            }
            let request_failed = !reasons.is_empty();
            let balance = document
                .provider_balances
                .iter()
                .find(|balance| balance.provider == group.name);
            let mut parts: Vec<Cow<'_, str>> = Vec::new();
            if at_limit > 0 {
                parts.push(format!("{at_limit} at its limit").into());
            }
            if request_failed {
                parts.push(reasons.join(", ").into());
            }
            if failing {
                parts.push(group.failures.join(", ").into());
            }
            if group.keyed || failing {
                match group.accounts.len() {
                    0 => {}
                    1 => parts.push("1 account".into()),
                    count => parts.push(format!("{count} accounts").into()),
                }
            }
            if !failing {
                if !group.keyed {
                    parts.push(group.values.join(", ").into());
                } else if group.off {
                    parts.push("off".into());
                } else if at_limit == 0 && !request_failed {
                    let one_key = balance.is_some() && group.accounts.is_empty();
                    parts.push(if one_key { "1 key" } else { "ok" }.into());
                }
            }
            if let Some(balance) = balance {
                parts.push(format!("balance {}", balance.remaining).into());
            }
            kv_row(
                look,
                width,
                group.name,
                &parts.join(" · "),
                failing || request_failed || at_limit > 0,
            )
        })
        .collect();

    let failed = extensions.map(|view| {
        view.loaded
            .iter()
            .filter(|extension| extension.state.starts_with("failed"))
            .count()
    });

    let sections = [
        (
            "EXTENSIONS AND SKILLS",
            match extensions.filter(|view| view.loaded_unknown) {
                Some(view) => format!("extensions load in a chat · {} skills", view.skills.len()),
                None => format!(
                    "{} extensions · {} skills · {} failed to load",
                    num(extensions.map(|view| view.loaded.len())),
                    num(extensions.map(|view| view.skills.len())),
                    num(failed)
                ),
            },
            extension_rows,
        ),
        (
            "HOOKS",
            format!(
                "{} hooks · {} fired · {} refused today",
                num(hooks.map(<[_]>::len)),
                num(fired),
                num(refused)
            ),
            hook_rows,
        ),
        (
            "RULES",
            format!(
                "{} always-apply · {} on trigger",
                always_apply,
                rules.len() - always_apply
            ),
            rule_rows,
        ),
        (
            "PROVIDERS",
            format!(
                "{} in the catalog · {} with a key",
                num(provider_count),
                num(with_key)
            ),
            provider_rows,
        ),
    ];
    for (title, summary, rows) in sections {
        let rows = matched_rows(rows, filter);
        if rows.is_empty() && !filter.trim().is_empty() {
            continue;
        }
        out.push(Line::raw(""));
        out.push(section_header(look, width, title, &summary));
        out.extend(rows);
    }
    out
}

/// One provider's rows in the Config page's Providers section, collapsed into one.
struct ProviderGroup<'a> {
    name: &'a str,
    /// Each distinct credential state, in feed order.
    values: Vec<String>,
    /// The failing states among `values`.
    failures: Vec<String>,
    accounts: BTreeSet<&'a str>,
    keyed: bool,
    /// Whether every row is off.
    off: bool,
}

/// How many of `provider`'s accounts have a plan window fully spent. No account label is one
/// account.
fn accounts_at_limit(limits: &[PlanLimit], provider: &str) -> usize {
    let spent = |limit: &PlanLimit| limit.provider == provider && limit.used_percent >= 100.0;
    limits
        .iter()
        .enumerate()
        .filter(|&(at, limit)| {
            spent(limit)
                && !limits[..at]
                    .iter()
                    .any(|earlier| spent(earlier) && earlier.account == limit.account)
        })
        .count()
}

/// A count as section text, `-` when the document does not carry it.
fn num(count: Option<impl std::fmt::Display>) -> String {
    count.map_or_else(|| "-".to_owned(), |count| count.to_string())
}

/// A section's header line: its title bold in the title colour, two spaces, its live summary in the
/// label colour, one space, then a rule in the border colour filling the row to `width`.
fn section_header(look: &PanelLook, width: usize, title: &str, summary: &str) -> Line<'static> {
    let used = title.chars().count() + summary.chars().count() + 3;
    Line::from(vec![
        Span::styled(
            title.to_owned(),
            Style::default()
                .fg(Color::Indexed(look.theme.panel_title))
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            summary.to_owned(),
            Style::default().fg(Color::Indexed(look.theme.panel_label)),
        ),
        Span::raw(" "),
        Span::styled(
            "─".repeat(width.saturating_sub(used)),
            Style::default().fg(Color::Indexed(look.theme.panel_border)),
        ),
    ])
}

/// One key and value row. The key is fitted to its column, with a blank cell either side, in the
/// value colour; the value is cut to the width the key leaves, in the body colour, or in the fail
/// tone when `bad`. Both cuts are plain text, because a span draws any escape byte as a literal cell.
fn kv_row(look: &PanelLook, width: usize, key: &str, value: &str, bad: bool) -> Line<'static> {
    let (key_cells, value_cells) = if width >= 70 {
        (26, width.saturating_sub(28))
    } else {
        (22, width.saturating_sub(24))
    };
    let value_colour = if bad {
        tone_colour(look, Tone::Fail)
    } else {
        look.theme.panel_body
    };
    let key = truncate_plain(key, key_cells, "…");
    let key_pad = " ".repeat(key_cells.saturating_sub(visible_width(&key)));
    Line::from(vec![
        Span::styled(
            format!(" {key}{key_pad} "),
            Style::default().fg(Color::Indexed(look.theme.panel_value)),
        ),
        Span::styled(
            truncate_plain(value, value_cells, "…"),
            Style::default().fg(Color::Indexed(value_colour)),
        ),
    ])
}

/// `rows` narrowed to the rows whose painted text matches every whitespace- or `/`-separated token
/// of `query`, in the section's own order. An empty query keeps every row, and one with the word
/// `changed` none.
fn matched_rows(rows: Vec<Line<'static>>, query: &str) -> Vec<Line<'static>> {
    if query.trim().is_empty() {
        return rows;
    }
    if settings::without_changed(query).is_some() {
        return Vec::new();
    }
    let texts: Vec<(usize, String)> = rows
        .iter()
        .enumerate()
        .map(|(at, row)| {
            let mut text = String::new();
            for span in &row.spans {
                text.push_str(span.content.as_ref());
            }
            (at, text)
        })
        .collect();
    let mut kept = vec![false; rows.len()];
    for (at, _) in fuzzy_filter(&texts, query, |(_, text)| text.clone()) {
        kept[at] = true;
    }
    rows.into_iter()
        .zip(kept)
        .filter_map(|(row, keep)| keep.then_some(row))
        .collect()
}

fn title_agents(_look: &PanelLook) -> String {
    "Agents".to_owned()
}

fn title_work(_look: &PanelLook) -> String {
    "Work".to_owned()
}

fn title_usage(_look: &PanelLook) -> String {
    "Usage".to_owned()
}

fn title_roles(_look: &PanelLook) -> String {
    "Roles".to_owned()
}

fn title_devices(_look: &PanelLook) -> String {
    "Devices".to_owned()
}

fn title_sessions(_look: &PanelLook) -> String {
    "Sessions".to_owned()
}

fn title_config(_look: &PanelLook) -> String {
    "Config".to_owned()
}

fn title_theme(_look: &PanelLook) -> String {
    "Theme".to_owned()
}

/// The redesign tabs after Home. Each tab keeps its existing rows fn under its redesign label.
pub(crate) const REDESIGN_TABS: [TabDef; 8] = [
    TabDef {
        id: Cow::Borrowed("agents"),
        title: Title::Themed(title_agents),
        rows: agents::TAB.rows,
    },
    TabDef {
        id: Cow::Borrowed("inbox"),
        title: Title::Themed(title_work),
        rows: inbox::TAB.rows,
    },
    TabDef {
        id: Cow::Borrowed("usage"),
        title: Title::Themed(title_usage),
        rows: usage::TAB.rows,
    },
    TabDef {
        id: Cow::Borrowed("models"),
        title: Title::Themed(title_roles),
        rows: models::TAB.rows,
    },
    TabDef {
        id: Cow::Borrowed("devices"),
        title: Title::Themed(title_devices),
        rows: devices::TAB.rows,
    },
    TabDef {
        id: Cow::Borrowed("sessions"),
        title: Title::Themed(title_sessions),
        rows: sessions::TAB.rows,
    },
    TabDef {
        id: Cow::Borrowed("settings"),
        title: Title::Themed(title_config),
        rows: config_rows,
    },
    TabDef {
        id: Cow::Borrowed("theme"),
        title: Title::Themed(title_theme),
        rows: theme::TAB.rows,
    },
];

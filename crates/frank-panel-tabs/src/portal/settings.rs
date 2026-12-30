//! What the settings registry says about one key, for the settings part of the setup page, and
//! putting a key back to its default.

use std::path::Path;

use frank_settings::{Apply, SettingTy, lookup};
use frank_theme::chat_theme::theme_names;

/// How the page lets him change a setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Switch,
    Number,
    Choice,
    Text,
    /// A list or a table: shown, and changed only in the file.
    Fixed,
}

/// One registry key in the page's words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fact {
    /// The key as words: `lanes.maxDepth` is `Lanes: max depth`.
    pub name: String,
    pub group: &'static str,
    /// The first sentence of the registry's own text.
    pub what: String,
    pub control: Control,
    pub choices: Vec<String>,
    /// When a change counts.
    pub when: &'static str,
    /// What to ask before a change that could lock him out or stop Frank.
    pub ask: Option<&'static str>,
    /// The value is a key or a password, so it never leaves this process.
    pub secret: bool,
}

/// The registry's facts about `id`, or `None` when it is not a settings key.
pub fn fact(agent_dir: &Path, id: &str) -> Option<Fact> {
    let meta = lookup(id)?;
    let (control, choices) = match meta.ty {
        SettingTy::Bool => (Control::Switch, Vec::new()),
        SettingTy::Int | SettingTy::Float => (Control::Number, Vec::new()),
        SettingTy::Str | SettingTy::Path => (Control::Text, Vec::new()),
        SettingTy::Enum(values) => (
            Control::Choice,
            values.iter().map(|value| (*value).to_owned()).collect(),
        ),
        SettingTy::Themes => (Control::Choice, theme_names(agent_dir)),
        SettingTy::List(_) | SettingTy::Table(_) => (Control::Fixed, Vec::new()),
    };
    Some(Fact {
        name: name(id),
        group: meta.category.label(),
        what: first_sentence(meta.doc),
        control,
        choices,
        when: match meta.apply {
            Apply::Live => "at once, after /reload in an open chat",
            Apply::NextTurn => "from the next turn, after /reload in an open chat",
            Apply::NewAgent => "for the next chat or agent that starts",
            Apply::NewProcess => "when Frank next starts",
        },
        ask: ask(id),
        secret: secret(id),
    })
}

/// Takes `id` out of the settings file, so its default applies again. The rest of the file stays.
pub fn put_back(file: &Path, id: &str) -> Result<(), String> {
    frank_settings::remove_value(file, id).map_err(|error| format!("{error:#}"))
}

fn ask(id: &str) -> Option<&'static str> {
    match id {
        "panel.phone" => Some(
            "This decides whether your phone can open this page. Turned off, your phone is locked out until you turn it on again on the Mac.",
        ),
        "panel.allowedHosts" => {
            Some("This decides under which names this page opens. A wrong name locks you out.")
        }
        "panel.listen" => Some(
            "This is the address of this page. After Frank next starts, the page is only at the new address, and a wrong one means it does not open.",
        ),
        _ if id.starts_with("daemon.") => Some(
            "This is about the part of Frank that runs every chat and agent. A wrong value can stop Frank from starting.",
        ),
        _ => None,
    }
}

/// Whether the last word of the key names a key or a password: `isolation.ssh.key` does,
/// `login.anthropic.tokenUrl` and `daemon.tokenFile` do not.
fn secret(id: &str) -> bool {
    let last = id.rsplit('.').next().unwrap_or(id);
    words(last).last().is_some_and(|word| {
        matches!(
            word.as_str(),
            "key" | "token" | "secret" | "password" | "credential" | "credentials" | "auth"
        )
    }) || last == "apiKeyCommand"
}

/// The words of a camelCase name, in small letters.
fn words(name: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    for c in name.chars() {
        match words.last_mut() {
            Some(word) if !c.is_ascii_uppercase() => word.push(c),
            _ => words.push(c.to_ascii_lowercase().to_string()),
        }
    }
    words
}

fn name(id: &str) -> String {
    let (place, last) = id.rsplit_once('.').unwrap_or(("", id));
    let mut last = words(last);
    match last.last_mut() {
        Some(unit) if unit == "ms" => "(milliseconds)".clone_into(unit),
        Some(unit) if unit == "secs" => "(seconds)".clone_into(unit),
        _ => {}
    }
    let last = last.join(" ");
    let text = if place.is_empty() {
        last
    } else {
        let place: Vec<String> = place.split('.').flat_map(words).collect();
        format!("{}: {last}", place.join(" "))
    };
    let mut chars = text.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

/// The text up to the first full stop that a new sentence follows, without the code marks.
fn first_sentence(doc: &str) -> String {
    let end = doc
        .match_indices(". ")
        .find(|(at, _)| {
            doc[at + 2..]
                .chars()
                .next()
                .is_some_and(|c| c.is_uppercase() || c == '`')
        })
        .map_or(doc.len(), |(at, _)| at + 1);
    doc[..end].replace('`', "")
}

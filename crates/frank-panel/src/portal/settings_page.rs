//! The settings part of the setup page: every key of Frank's settings registry, and changing one.
//!
//! The checks behind `frank config set` live in the `frank` program, so this runs that program for
//! both the read and the write. The page then shows and refuses exactly what the command does.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, UNIX_EPOCH};

use frank_rpc::panel::wire::{PanelState, redact_url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Ask, Hit, Portal, Refusal, Reply, Say, Tab};
use crate::tabs::portal::settings::{Control, fact, put_back};

const FILE: &str = "settings.toml";

pub const TAB: Tab = Tab {
    name: "settings",
    read: Some(read),
    acts: &[("setSetting", act_set_setting)],
    rows: Some(rows),
    line: None,
    find: Some(find),
    start: None,
};

/// One change at a time, so the look at the old value and the write belong together.
static WRITING: Mutex<()> = Mutex::new(());

const KEPT_FOR_SECS: u64 = 30;
/// How long the settings the search reads stay before the listing is read again. The search types on every
/// pause, so it runs `frank config` once in this time, not once a letter; a change to the settings file ends it sooner.
const KEPT_FOR: Duration = Duration::from_secs(KEPT_FOR_SECS);

/// The settings a search matches, as the listing read them, with the settings file's stamp then.
struct Kept {
    at: Instant,
    stamp: u64,
    /// Each setting with its registry text in lower case.
    settings: Vec<(Setting, String)>,
}

static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

/// The document `frank config schema --json` prints.
#[derive(Deserialize)]
struct Listing {
    settings: Vec<Listed>,
}

#[derive(Deserialize)]
struct Listed {
    id: String,
    value: String,
    source: String,
    #[serde(default)]
    doc: String,
    #[serde(default)]
    default: String,
}

/// One setting as the page gets it.
#[derive(Serialize)]
struct Setting {
    key: String,
    name: String,
    group: &'static str,
    what: String,
    kind: &'static str,
    /// `set` or `not set` for a key or a password.
    value: String,
    default: String,
    changed: bool,
    /// It is set in the settings file and can be taken out again.
    back: bool,
    choices: Vec<String>,
    when: &'static str,
    ask: Option<&'static str>,
    secret: bool,
    /// The file a list or a table is changed in.
    file: Option<String>,
}

/// `GET /api/settings?q=`: the settings that hold every word of `q`; without words, the changed ones.
fn read(portal: &Portal, ask: &Ask<'_>) -> Result<Reply, Refusal> {
    let words: Vec<String> = ask
        .query
        .get("q")
        .map(|q| {
            q.to_lowercase()
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    // Taken first: a change during the listing then shows as a newer stamp.
    let stamp = stamp(portal);
    let mut total = 0;
    let mut groups: Vec<&'static str> = Vec::new();
    let mut found = Vec::new();
    for listed in listing(portal, None)? {
        let doc = listed.doc.to_lowercase();
        let Some(setting) = setting(portal, listed) else {
            continue;
        };
        total += 1;
        if !groups.contains(&setting.group) {
            groups.push(setting.group);
        }
        let wanted = if words.is_empty() {
            setting.changed
        } else {
            holds(&setting, &doc, &words)
        };
        if wanted {
            found.push(setting);
        }
    }
    Ok(Reply::Json(json!({
        "settings": found,
        "total": total,
        "groups": groups,
        "stamp": stamp,
    })))
}

/// Whether the setting holds every word: in its group, name or key, or in what the registry says of it.
fn holds(setting: &Setting, doc: &str, words: &[String]) -> bool {
    let text = format!("{} {} {}", setting.group, setting.name, setting.key).to_lowercase();
    words
        .iter()
        .all(|word| text.contains(word) || doc.contains(word))
}

/// The settings whose group, name, key or description holds every word of `query`, from the kept listing.
/// With no listing yet, or one older than `KEPT_FOR` or than the settings file, it is read again first. A
/// listing that cannot be read leaves no hits.
fn find(portal: &Portal, query: &str) -> Vec<Hit> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut cell = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    let stamp = stamp(portal);
    let fresh = cell
        .as_ref()
        .is_some_and(|kept| kept.stamp == stamp && kept.at.elapsed() < KEPT_FOR);
    if !fresh {
        *cell = read_kept(portal, stamp).ok();
    }
    let Some(kept) = cell.as_ref() else {
        return Vec::new();
    };
    kept.settings
        .iter()
        .filter(|(setting, doc)| holds(setting, doc, &words))
        .map(|(setting, _)| Hit {
            kind: "setting",
            title: setting.name.clone(),
            sub: setting.what.clone(),
            link: format!("#setup/{}", setting.key),
        })
        .collect()
}

/// The listing of every setting, read now, for the search to keep.
fn read_kept(portal: &Portal, stamp: u64) -> Result<Kept, Refusal> {
    let mut settings = Vec::new();
    for listed in listing(portal, None)? {
        let doc = listed.doc.to_lowercase();
        if let Some(setting) = setting(portal, listed) {
            settings.push((setting, doc));
        }
    }
    Ok(Kept {
        at: Instant::now(),
        stamp,
        settings,
    })
}

/// One row with the settings file's time, so an open page sees that the file changed.
fn rows(portal: &Portal, _state: &PanelState) -> Vec<(String, Value)> {
    vec![("settingsFile".to_owned(), json!({ "stamp": stamp(portal) }))]
}

/// `setSetting` {key, value, was}, or {key, back: true, was} to put the default back. `was` is the
/// value the page showed: when the setting has another one by now, nothing is written and the
/// answer carries the newer one with `elsewhere: true`.
fn act_set_setting(portal: &Portal, say: &Say<'_>) -> Result<Value, Refusal> {
    let key = say
        .body
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| Refusal::Bad("The request names no setting.".to_owned()))?;
    let _one = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let now = one(portal, key)?;
    if let Some(file) = &now.file {
        return Err(Refusal::Bad(format!(
            "{} can't be changed here. Change {key} in {file}.",
            now.name
        )));
    }
    if let Some(was) = say.body.get("was").and_then(Value::as_str)
        && was != now.value
    {
        return Ok(json!({ "elsewhere": true, "setting": now }));
    }
    if say.body.get("back").and_then(Value::as_bool) == Some(true) {
        if !now.back {
            return Err(Refusal::Bad(format!(
                "{key} is not set in {}, so there is nothing to put back.",
                settings_file(portal).display()
            )));
        }
        put_back(&settings_file(portal), key).map_err(Refusal::Bad)?;
    } else {
        let value = match say.body.get("value") {
            Some(Value::String(text)) => text.clone(),
            Some(value @ (Value::Bool(_) | Value::Number(_))) => value.to_string(),
            _ => return Err(Refusal::Bad("The request has no value.".to_owned())),
        };
        config(portal, &["set", "--", key, &value])?;
    }
    portal.changes.rows();
    Ok(json!({ "setting": one(portal, key)? }))
}

/// Runs `frank config <args>` for the portal's agent folder and gives what it prints, or its own
/// reason when it refuses. The folder is also the working directory, so no project's settings count.
pub fn config(portal: &Portal, args: &[&str]) -> Result<String, Refusal> {
    let frank = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("frank")))
        .ok_or_else(|| Refusal::Down("Frank's program was not found.".to_owned()))?;
    let output = Command::new(&frank)
        .arg("config")
        .args(args)
        .current_dir(&portal.agent_dir)
        .env("FRANK_CODING_AGENT_DIR", &portal.agent_dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            Refusal::Down(format!(
                "Frank could not start {}: {error}",
                frank.display()
            ))
        })?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(Refusal::Bad(reason(&String::from_utf8_lossy(
        &output.stderr,
    ))))
}

/// Frank's reason without the program's name, and with the settings file in place of the copy the
/// check ran on.
fn reason(stderr: &str) -> String {
    let text = stderr.trim();
    let text = text.strip_prefix("frank: ").unwrap_or(text);
    text.split(' ')
        .map(|word| {
            if word.contains("/frank-config-preview-") {
                word.rsplit('/').next().unwrap_or(word)
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every row of Frank's own listing, or the rows of `key`.
fn listing(portal: &Portal, key: Option<&str>) -> Result<Vec<Listed>, Refusal> {
    let mut args = vec!["schema", "--json"];
    if let Some(key) = key {
        args.extend(["--", key]);
    }
    let text = config(portal, &args)?;
    let listing: Listing = serde_json::from_str(&text).map_err(|error| {
        Refusal::Down(format!(
            "Frank's list of settings could not be read: {error}"
        ))
    })?;
    Ok(listing.settings)
}

fn one(portal: &Portal, key: &str) -> Result<Setting, Refusal> {
    let unknown = || Refusal::Missing(format!("Frank has no setting called {key}."));
    if fact(&portal.agent_dir, key).is_none() {
        return Err(unknown());
    }
    listing(portal, Some(key))?
        .into_iter()
        .find(|listed| listed.id == key)
        .and_then(|listed| setting(portal, listed))
        .ok_or_else(unknown)
}

/// The row for the page, or `None` for a row that is not a settings key.
fn setting(portal: &Portal, listed: Listed) -> Option<Setting> {
    let fact = fact(&portal.agent_dir, &listed.id)?;
    let kind = match fact.control {
        Control::Switch => "switch",
        Control::Number => "number",
        Control::Choice => "choice",
        Control::Text => "text",
        Control::Fixed => "fixed",
    };
    let set_somewhere = !matches!(listed.source.as_str(), "builtin" | "app");
    let same = listed.value == listed.default || (empty(&listed.value) && empty(&listed.default));
    // A list prints its value and its default differently, so only its source says it was changed.
    let changed = set_somewhere && (fact.control == Control::Fixed || !same);
    let secret = fact.secret || carries_login(&listed.value);
    let value = match (secret, empty(&listed.value)) {
        (true, true) => "not set".to_owned(),
        (true, false) => "set".to_owned(),
        (false, true) => String::new(),
        (false, false) => listed.value,
    };
    let fixed = fact.control == Control::Fixed;
    Some(Setting {
        key: listed.id,
        name: fact.name,
        group: fact.group,
        what: fact.what,
        kind,
        value,
        default: if empty(&listed.default) {
            String::new()
        } else {
            listed.default
        },
        changed,
        back: changed && !fixed && listed.source == "global",
        choices: fact.choices,
        when: fact.when,
        ask: fact.ask,
        secret,
        file: fixed.then(|| settings_file(portal).display().to_string()),
    })
}

/// Whether the listing's text means no value: it prints `unset`, or `unset (required)`.
fn empty(text: &str) -> bool {
    matches!(text, "" | "unset" | "unset (required)")
}

/// Whether the value is an address with a name or password in it.
fn carries_login(value: &str) -> bool {
    value.contains("://")
        && value.contains('@')
        && value
            .split(['?', '#'])
            .next()
            .is_some_and(|bare| redact_url(value) != bare)
}

fn settings_file(portal: &Portal) -> PathBuf {
    portal.agent_dir.join(FILE)
}

/// The settings file's change time in milliseconds; 0 when there is no file.
fn stamp(portal: &Portal) -> u64 {
    modified(&settings_file(portal)).unwrap_or_default()
}

fn modified(file: &Path) -> Option<u64> {
    let at = std::fs::metadata(file).ok()?.modified().ok()?;
    u64::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
}

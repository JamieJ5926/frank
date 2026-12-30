//! The settings change log: `<agent dir>/data/settings-changes.tsv`, one row per changed key, the
//! format docs/settings.md ("Change log") describes. The writers in `writeback` append to it, and
//! the readers here parse it back.
//!
//! A row has 14 tab-separated fields, no header and no quoting. The fields are, in order: time,
//! id, kind, key, old, new, file, before, after, why, metric, evidence, history, who.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::fs::TryLockError;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};

use crate::writeback::{LOCK_WAIT, open_lock};

/// The maker of a row whose writer was not a settings writer: a hand edit found by a later check.
pub const WHO_HAND: &str = "edited by hand, maker unknown";

/// The key of the one row that records no settings file: a chat's own model switch.
pub const CHAT_MODEL_KEY: &str = "chat-model";

const LOG_FILE: &str = "settings-changes.tsv";
const LOCK_FILE: &str = "settings-changes.tsv.lock";
const FIELDS: usize = 14;
const DEFAULT_LIMIT: usize = 20;
/// How recent a log row must be for the change it records to count as logged already. Short, so a
/// hand edit made a few seconds after a logged write still gets its own row.
const LOGGED_WINDOW_MS: i64 = 15_000;
/// How close in time two rows must be to read as one change by one person.
const GROUP_MS: i64 = 60_000;
/// How many milliseconds a writer sleeps between tries of the change log's lock.
const LOCK_POLL_MS: u64 = 10;

/// The keys whose changes the user is told about, each a dotted-key root with its trailing dot: the
/// key itself and every key under it.
const NOTICED: &[&str] = &[
    "modelRoles.",
    "thinkingLevelsByRole.",
    "thinkingLevels.",
    "accounts.",
    "agents.",
    "chat.",
    "theme.",
    "panel.",
    "lanes.",
    "seats.",
    "modelSets.",
    "task.",
    "defaultModel.",
    "defaultProvider.",
];

/// One row of the change log, every field as written.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ChangeRow {
    pub time: String,
    pub id: String,
    pub kind: String,
    pub key: String,
    pub old: String,
    pub new: String,
    pub file: String,
    pub before: String,
    pub after: String,
    pub why: String,
    pub metric: String,
    pub evidence: String,
    pub history: String,
    pub who: String,
}

/// A sentence telling the user about a change they made, and the same sentence with the instruction
/// not to undo it.
pub struct Notice {
    pub line: String,
    /// The model-only sentence: it was the user's own choice, not to change back.
    pub model_note: String,
    /// The chat only that this notice goes to (`chat:<id>` in the row's maker), for a chat's own
    /// model switch. `None` for a setting that concerns every chat.
    pub chat: Option<String>,
}

/// The log file under `agent_dir`.
pub fn record_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("data").join(LOG_FILE)
}

/// The newest `limit` rows (20 when 0), newest first, whose key is `key` when given. A line that is
/// not 14 fields is skipped. A missing log is no rows.
pub fn read_changes(agent_dir: &Path, limit: usize, key: Option<&str>) -> Result<Vec<ChangeRow>> {
    let limit = if limit == 0 { DEFAULT_LIMIT } else { limit };
    Ok(read_rows(agent_dir)?
        .into_iter()
        .rev()
        .filter(|row| key.is_none_or(|key| row.key == key))
        .take(limit)
        .collect())
}

/// Logs each `(key, file)` that no row dated within the last 15 seconds already records: one `setting`
/// row with the hand-edit maker and no old or new value. Returns how many rows were appended.
pub fn record_unlogged(agent_dir: &Path, changed: &[(String, String)]) -> Result<usize> {
    let rows = read_rows(agent_dir)?;
    let now = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let span = frank_types::since_epoch(SystemTime::now()).unwrap_or_default();
    let time = frank_types::now_iso8601();
    let mut text = String::new();
    let mut count = 0;
    for (index, (key, file)) in changed.iter().enumerate() {
        let logged = rows.iter().any(|row| {
            covers(row, key, file)
                && epoch_millis(&row.time).is_some_and(|at| now - at <= LOGGED_WINDOW_MS)
        });
        if logged {
            continue;
        }
        let id = format!("{:x}", span.as_nanos() + index as u128);
        let key = one_field(key);
        let file = one_field(file);
        let fields: [&str; FIELDS] = [
            time.as_str(),
            id.as_str(),
            "setting",
            key.as_str(),
            "",
            "",
            file.as_str(),
            "",
            file.as_str(),
            "",
            "",
            "",
            "",
            WHO_HAND,
        ];
        text.push_str(&format_row(&fields));
        count += 1;
    }
    if count > 0 {
        append_locked(agent_dir, &text)?;
    }
    Ok(count)
}

/// Records a chat's own model switch in the change log: one `chat-model` row with `old` and `new`
/// as TOML inline strings and `who` the chat's maker (for example `user chat-model chat:<id>`).
/// No settings file is written. A switch to the same model logs nothing and returns `Ok(())`.
pub fn record_chat_model(agent_dir: &Path, old: &str, new: &str, who: &str) -> Result<()> {
    if old == new {
        return Ok(());
    }
    let span = frank_types::since_epoch(SystemTime::now()).unwrap_or_default();
    let time = frank_types::now_iso8601();
    let id = format!("{:x}", span.as_nanos());
    let old = serde_json::Value::from(old).to_string();
    let new = serde_json::Value::from(new).to_string();
    let who = one_field(who);
    let fields: [&str; FIELDS] = [
        time.as_str(),
        id.as_str(),
        "setting",
        CHAT_MODEL_KEY,
        old.as_str(),
        new.as_str(),
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        who.as_str(),
    ];
    append_locked(agent_dir, &format_row(&fields))
}

/// Whether the log row `row` records a change to `key` in `file`: its key is `key` or a dotted prefix
/// of it (a row for `modelSets.x` covers `modelSets.x.y`), and its file is `file` or a backup of it.
fn covers(row: &ChangeRow, key: &str, file: &str) -> bool {
    let key_covered = key == row.key
        || key
            .strip_prefix(row.key.as_str())
            .is_some_and(|rest| rest.starts_with('.'));
    let file_covered = row.file == file
        || row
            .file
            .strip_prefix(file)
            .is_some_and(|rest| rest.starts_with(".bak-"));
    key_covered && file_covered
}

/// Whether `key` is one of the keys whose changes the user is told about.
pub fn is_noticed_key(key: &str) -> bool {
    NOTICED.iter().any(|root| {
        key.strip_prefix(*root).is_some()
            || root.strip_suffix('.').is_some_and(|root| key == root)
    })
}

/// One sentence per run of the user's own changes to noticed keys: rows with the same place and
/// chat, each within 60 seconds of the run's first row. `rows` are in time order. The time in each
/// sentence is on the machine's local clock when `local`, else in UTC.
pub fn notices(rows: &[ChangeRow], local: bool) -> Vec<Notice> {
    let mut groups: Vec<Group<'_>> = Vec::new();
    for row in rows
        .iter()
        .filter(|row| is_noticed_key(&row.key) || row.key == CHAT_MODEL_KEY)
    {
        let Some((place, chat)) = parse_who(&row.who) else {
            continue;
        };
        if row.key == CHAT_MODEL_KEY {
            // A chat's own model switch is a notice of its own: no start, so no later row joins it.
            groups.push(Group {
                place,
                chat,
                start: None,
                first: row,
                rows: vec![row],
            });
            continue;
        }
        let at = epoch_millis(&row.time);
        let joins = groups.last().is_some_and(|group| {
            group.place == place
                && group.chat == chat
                && matches!((group.start, at), (Some(start), Some(at)) if (at - start).abs() <= GROUP_MS)
        });
        match groups.last_mut() {
            Some(group) if joins => group.rows.push(row),
            _ => groups.push(Group {
                place,
                chat,
                start: at,
                first: row,
                rows: vec![row],
            }),
        }
    }
    groups.iter().map(|group| notice(group, local)).collect()
}

/// A run of rows that one notice covers.
struct Group<'a> {
    place: &'a str,
    chat: Option<&'a str>,
    start: Option<i64>,
    first: &'a ChangeRow,
    rows: Vec<&'a ChangeRow>,
}

fn notice(group: &Group<'_>, local: bool) -> Notice {
    let model_note = "This was the user's own choice: do not change it back.".to_owned();
    let at = frank_types::hm_in_zone(&group.first.time, local).unwrap_or_default();
    if group.first.key == CHAT_MODEL_KEY {
        return Notice {
            line: format!(
                "You changed this chat's model from {} to {} at {at}.",
                unset_or(&group.first.old),
                unset_or(&group.first.new),
            ),
            model_note,
            chat: group.chat.map(str::to_owned),
        };
    }
    let place = if group.place.is_empty() {
        String::new()
    } else {
        format!(" in {}", place_display(group.place))
    };
    let line = match group.rows.as_slice() {
        [row] => format!(
            "You changed {} from {} to {}{place} at {at}.",
            label(&row.key),
            unset_or(&row.old),
            unset_or(&row.new),
        ),
        rows => {
            let labels: Vec<&str> = rows.iter().map(|row| label(&row.key)).collect();
            format!(
                "You changed {} settings ({}){place} at {at}.",
                rows.len(),
                labels.join(", ")
            )
        }
    };
    Notice {
        line,
        model_note,
        chat: None,
    }
}

/// The place and the chat id of a `user <place> chat:<id>` maker. A bare `user` has no place and no
/// chat, and an `inbox answer <item id>` maker is the place `inbox` with no chat. `None` for any other
/// maker.
fn parse_who(who: &str) -> Option<(&str, Option<&str>)> {
    if who.starts_with("inbox answer ") {
        return Some(("inbox", None));
    }
    let rest = match who {
        "user" => "",
        _ => who.strip_prefix("user ")?,
    };
    if let Some(chat) = rest.strip_prefix("chat:") {
        return Some(("", Some(chat)));
    }
    Some(match rest.split_once(" chat:") {
        Some((place, chat)) => (place, Some(chat)),
        None => (rest, None),
    })
}

fn place_display(place: &str) -> &str {
    match place {
        "roles-tab" => "the Roles tab",
        "config-tab" => "the Config tab",
        "chat-model" => concat!("/", "model"),
        "chat-settings" => concat!("/", "settings"),
        "terminal" => "a terminal",
        "portal" => "the portal",
        "inbox" => "the inbox",
        other => other,
    }
}

/// The key with a leading `modelRoles.` or `thinkingLevelsByRole.` taken off.
fn label(key: &str) -> &str {
    ["modelRoles.", "thinkingLevelsByRole."]
        .iter()
        .find_map(|prefix| key.strip_prefix(*prefix))
        .unwrap_or(key)
}

fn unset_or(text: &str) -> &str {
    if text.is_empty() { "unset" } else { text }
}

/// One row as log text, with its newline.
pub(crate) fn format_row(fields: &[&str; FIELDS]) -> String {
    let mut row = fields.join("\t");
    row.push('\n');
    row
}

/// `text` with the characters that would break a row replaced by spaces.
pub(crate) fn one_field(text: &str) -> String {
    text.replace(['\t', '\n', '\r'], " ")
}

/// Every row of the log in file order. A missing log is no rows; a line that is not 14 fields is
/// skipped.
fn read_rows(agent_dir: &Path) -> Result<Vec<ChangeRow>> {
    let path = record_path(agent_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    Ok(text.lines().filter_map(parse_row).collect())
}

fn parse_row(line: &str) -> Option<ChangeRow> {
    let fields = <[&str; FIELDS]>::try_from(line.split('\t').collect::<Vec<_>>()).ok()?;
    let [time, id, kind, key, old, new, file, before, after, why, metric, evidence, history, who] =
        fields;
    Some(ChangeRow {
        time: time.to_owned(),
        id: id.to_owned(),
        kind: kind.to_owned(),
        key: key.to_owned(),
        old: old.to_owned(),
        new: new.to_owned(),
        file: file.to_owned(),
        before: before.to_owned(),
        after: after.to_owned(),
        why: why.to_owned(),
        metric: metric.to_owned(),
        evidence: evidence.to_owned(),
        history: history.to_owned(),
        who: who.to_owned(),
    })
}

/// Appends `rows` to the log under `agent_dir`, holding the log's sidecar lock so concurrent writers
/// each land whole rows. The lock waits at most [`LOCK_WAIT`].
pub(crate) fn append_locked(agent_dir: &Path, rows: &str) -> Result<()> {
    let lock_path = agent_dir.join("data").join(LOCK_FILE);
    let lock = open_lock(&lock_path)?;
    let started = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if started.elapsed() < LOCK_WAIT => {
                std::thread::sleep(Duration::from_millis(LOCK_POLL_MS));
            }
            Err(TryLockError::WouldBlock) => bail!(
                "another writer kept {} locked for {} seconds",
                lock_path.display(),
                LOCK_WAIT.as_secs()
            ),
            Err(TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("locking {}", lock_path.display()));
            }
        }
    }
    let log_path = record_path(agent_dir);
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .and_then(|mut log| log.write_all(rows.as_bytes()))
        .with_context(|| format!("appending to {}", log_path.display()))
}

/// The milliseconds since the Unix epoch of an RFC 3339 UTC time such as `2026-10-30T09:41:07.412Z`
/// (the fraction is optional). `None` for any other text.
fn epoch_millis(text: &str) -> Option<i64> {
    let text = text.strip_suffix('Z')?;
    let (date, clock) = text.split_once('T')?;
    let mut date = date.split('-');
    let year: i64 = date.next()?.parse().ok()?;
    let month: i64 = date.next()?.parse().ok()?;
    let day: i64 = date.next()?.parse().ok()?;
    let (clock, fraction) = clock.split_once('.').unwrap_or((clock, ""));
    let mut clock = clock.split(':');
    let hour: i64 = clock.next()?.parse().ok()?;
    let minute: i64 = clock.next()?.parse().ok()?;
    let second: i64 = clock.next()?.parse().ok()?;
    let millis: i64 = if fraction.is_empty() {
        0
    } else {
        let digits: String = fraction.chars().take(3).collect();
        format!("{digits:0<3}").parse().ok()?
    };
    let days = days_from_civil(year, month, day);
    Some(((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000 + millis)
}

/// Days from 1970-01-01 to the given proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

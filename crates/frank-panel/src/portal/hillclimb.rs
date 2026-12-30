//! The hill-climb tab: the keep-or-revert ledger a hill-climb run writes beside its project, one row per attempt, and
//! the run open now. Nothing here writes the ledger or starts a run; the page reads its rows and the last 4 KB of the
//! open run's log.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::shape::{self, Project};
use super::tries::within;
use super::{Ask, Portal, Refusal, Reply, Tab, words};

pub const TAB: Tab = Tab {
    name: "hillclimb",
    read: Some(read),
    acts: &[],
    rows: None,
    line: Some(line),
    find: None,
    start: None,
};

const LEDGER: &str = "decision.tsv";
const REQUIRED: [&str; 7] = [
    "id",
    "hypothesis",
    "change",
    "before",
    "after",
    "delta",
    "verdict",
];
/// How long a project's ledger folder stays as the search found it.
const HELD_SECS: u64 = 30;
const HELD_FOR: Duration = Duration::from_secs(HELD_SECS);
/// The last bytes of a run's log that the page reads.
const TAIL_BYTES: u64 = 4096;

type Stamp = (SystemTime, u64);

/// The parsed ledgers by folder, each good until its file's time or length changes.
static LEDGERS: Mutex<BTreeMap<PathBuf, (Stamp, Option<Arc<Ledger>>)>> =
    Mutex::new(BTreeMap::new());
/// Each project's ledger folder as the search last found it, with when it was found.
static FOUND: Mutex<BTreeMap<String, (Instant, Option<PathBuf>)>> = Mutex::new(BTreeMap::new());

/// One attempt, as the page shows it.
struct Row {
    id: String,
    what: String,
    before: Option<f64>,
    after: String,
    value: Option<f64>,
    verdict: &'static str,
}

/// The run open now: the last row, started and without a verdict.
struct Run {
    id: String,
    what: String,
    started_at: String,
    log: String,
}

/// A ledger parsed from its text.
struct Ledger {
    folder: String,
    dir: PathBuf,
    /// The ledger file's mtime in milliseconds.
    at: u64,
    metric: Option<String>,
    target: Option<f64>,
    /// Index into `rows` of the best kept row, in the direction from the baseline towards `target`. The baseline is
    /// the first kept row's `before`, or the first value when that row has none.
    best: Option<usize>,
    rows: Vec<Row>,
    run: Option<Run>,
}

/// One data line's cells by the header's names; a missing cell is empty.
struct Cells {
    id: String,
    hypothesis: String,
    before: String,
    after: String,
    verdict: String,
    started_at: String,
    log: String,
    metric: String,
    target: String,
}

/// The last lines of a run's log: the last non-blank line, its number and the log's mtime in milliseconds.
struct Tail {
    line: String,
    value: Option<f64>,
    at: u64,
}

/// `?project=<key>` gives the project's ledger: its rows, its best kept row and the run open now. `{"ledger":null}`
/// when the project has no ledger or its ledger file has no header naming the required columns.
fn read(portal: &Portal, ask: &Ask<'_>) -> Result<Reply, Refusal> {
    let key = ask
        .project
        .ok_or_else(|| Refusal::Bad("Pick a project.".to_owned()))?;
    let project = shape::projects(portal)
        .into_iter()
        .find(|project| project.key == key)
        .ok_or_else(|| Refusal::Missing("Frank has no such project.".to_owned()))?;
    let ledger = match found(&project) {
        Some(dir) => ledger_at(&dir)?,
        None => None,
    };
    Ok(Reply::Json(match ledger {
        Some(ledger) => answer(&ledger, &project),
        None => json!({ "ledger": null }),
    }))
}

/// The short answer beside the tab's name: the ledger's result count, and `· running` while a run is open. Empty when
/// the project has no ledger; an unreadable ledger answers its refusal's text, as `read` does.
fn line(_portal: &Portal, project: &Project) -> String {
    let Some(dir) = found(project) else {
        return String::new();
    };
    match ledger_at(&dir) {
        Ok(Some(ledger)) => {
            let count = ledger.rows.iter().filter(|row| row.value.is_some()).count();
            let noun = if count == 1 { "result" } else { "results" };
            if ledger.run.is_some() {
                format!("{count} {noun} · running")
            } else {
                format!("{count} {noun}")
            }
        }
        Ok(None) => String::new(),
        Err(Refusal::Bad(text) | Refusal::Missing(text) | Refusal::Down(text)) => text,
    }
}

/// The folder whose ledger was written last, among the project's folders and the notes folder's two levels of
/// folders. Held for `HELD_FOR`, so the disk is searched once in that time.
fn found(project: &Project) -> Option<PathBuf> {
    let held = FOUND
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&project.key)
        .cloned();
    if let Some((at, dir)) = held
        && at.elapsed() < HELD_FOR
    {
        return dir;
    }
    let dir = newest(ledger_dirs(project));
    FOUND
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(project.key.clone(), (Instant::now(), dir.clone()));
    dir
}

/// The folders a ledger may be in: each of the project's folders, then `<notes>/<folder>/<folder>`.
fn ledger_dirs(project: &Project) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = project.folders.iter().map(PathBuf::from).collect();
    if let Some(notes) = &project.notes {
        for first in subfolders(Path::new(notes)) {
            dirs.extend(subfolders(&first));
        }
    }
    dirs
}

/// The folders directly in `dir` whose names start with neither `.` nor `_`. A folder that cannot be listed has none.
fn subfolders(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| !name.starts_with(['.', '_']))
        })
        .collect()
}

/// The folder among `dirs` whose ledger file has the newest mtime; the first one wins a tie.
fn newest(dirs: Vec<PathBuf>) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for dir in dirs {
        let Some(at) = fs::metadata(dir.join(LEDGER))
            .ok()
            .filter(fs::Metadata::is_file)
            .and_then(|meta| meta.modified().ok())
        else {
            continue;
        };
        if best.as_ref().is_none_or(|(held, _)| at > *held) {
            best = Some((at, dir));
        }
    }
    best.map(|(_, dir)| dir)
}

/// The parsed ledger in `dir`, read again only when its mtime or length changed. `None` when the file is gone or
/// its header lacks a required column.
fn ledger_at(dir: &Path) -> Result<Option<Arc<Ledger>>, Refusal> {
    let path = dir.join(LEDGER);
    let meta = match fs::metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unread(error)),
    };
    let stamp: Stamp = (meta.modified().map_err(unread)?, meta.len());
    let held = LEDGERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(dir)
        .cloned();
    if let Some((seen, ledger)) = held
        && seen == stamp
    {
        return Ok(ledger);
    }
    let text = fs::read_to_string(&path).map_err(unread)?;
    let ledger = parse(&text, dir, ms(stamp.0)).map(Arc::new);
    LEDGERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(dir.to_path_buf(), (stamp, ledger.clone()));
    Ok(ledger)
}

/// The ledger in `text`, which is in `dir` and was written at `at` milliseconds. `None` when the text has no header
/// line or the header lacks a required column. A header with no data rows is a ledger with no rows.
fn parse(text: &str, dir: &Path, at: u64) -> Option<Ledger> {
    let split: Vec<&str> = text.split('\n').collect();
    let last = split.len() - 1;
    let ends_newline = text.ends_with('\n');
    let mut lines: Vec<Vec<String>> = Vec::new();
    for (n, raw) in split.iter().enumerate() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let cells: Vec<String> = line
            .split('\t')
            .map(|cell| cell.trim().to_owned())
            .collect();
        // A last line with no newline is still being written: it counts only when it has every column.
        if n == last
            && !ends_newline
            && lines
                .first()
                .is_some_and(|header| cells.len() < header.len())
        {
            continue;
        }
        lines.push(cells);
    }
    let (header, body) = lines.split_first()?;
    if !REQUIRED
        .iter()
        .all(|name| header.iter().any(|column| column.as_str() == *name))
    {
        return None;
    }
    let raws: Vec<Cells> = body.iter().map(|row| cells_of(header, row)).collect();
    let metric = raws
        .iter()
        .rev()
        .find(|raw| !raw.metric.is_empty())
        .map(|raw| raw.metric.clone());
    let label = metric
        .clone()
        .or_else(|| raws.iter().find_map(|raw| label_of(&raw.after)));
    let target = raws
        .iter()
        .rev()
        .find(|raw| !raw.target.is_empty())
        .and_then(|raw| number_of(&raw.target, label.as_deref()));
    // One attempt is one result: when an id repeats (a start row, then its finished row), only the later row counts.
    // A row with no id cannot be matched, so it always counts.
    let last_row: BTreeMap<&str, usize> = raws
        .iter()
        .enumerate()
        .map(|(n, raw)| (raw.id.as_str(), n))
        .collect();
    let rows: Vec<Row> = raws
        .iter()
        .enumerate()
        .filter(|(n, raw)| raw.id.is_empty() || last_row.get(raw.id.as_str()) == Some(n))
        .map(|(_, raw)| Row {
            id: raw.id.clone(),
            what: words::summary(&raw.hypothesis, words::TITLE),
            before: number_of(&raw.before, label.as_deref()),
            after: words::summary(&raw.after, words::ROW),
            value: number_of(&raw.after, label.as_deref()),
            verdict: verdict_of(&raw.verdict),
        })
        .collect();
    let first = rows.iter().find_map(|row| row.value);
    let baseline = rows
        .iter()
        .find(|row| row.verdict == "kept")
        .and_then(|row| row.before)
        .or(first);
    let best = match (target, baseline) {
        (Some(target), Some(baseline)) if target != baseline => {
            let higher = target > baseline;
            rows.iter()
                .enumerate()
                .filter(|(_, row)| row.verdict == "kept")
                .filter_map(|(n, row)| row.value.map(|value| (n, value)))
                .filter(|(_, value)| {
                    if higher {
                        *value > baseline
                    } else {
                        *value < baseline
                    }
                })
                .reduce(|held, now| {
                    if (higher && now.1 > held.1) || (!higher && now.1 < held.1) {
                        now
                    } else {
                        held
                    }
                })
                .map(|(n, _)| n)
        }
        _ => None,
    };
    let run = raws
        .last()
        .filter(|raw| !raw.started_at.is_empty() && raw.verdict.is_empty())
        .map(|raw| Run {
            id: raw.id.clone(),
            what: words::summary(&raw.hypothesis, words::TITLE),
            started_at: raw.started_at.clone(),
            log: raw.log.clone(),
        });
    Some(Ledger {
        folder: folder_name(dir),
        dir: dir.to_path_buf(),
        at,
        metric,
        target,
        best,
        rows,
        run,
    })
}

/// One data line's cells, each read by the header's name for its column.
fn cells_of(header: &[String], row: &[String]) -> Cells {
    let cell = |name: &str| {
        header
            .iter()
            .position(|column| column.as_str() == name)
            .and_then(|at| row.get(at))
            .cloned()
            .unwrap_or_default()
    };
    Cells {
        id: cell("id"),
        hypothesis: cell("hypothesis"),
        before: cell("before"),
        after: cell("after"),
        verdict: cell("verdict"),
        started_at: cell("started_at"),
        log: cell("log"),
        metric: cell("metric"),
        target: cell("target"),
    }
}

/// `kept` or `reverted`, read without case; any other verdict is `other`.
fn verdict_of(verdict: &str) -> &'static str {
    match verdict.to_ascii_lowercase().as_str() {
        "kept" => "kept",
        "reverted" => "reverted",
        _ => "other",
    }
}

/// The metric label of a ledger with no metric cell: the first word of the first `after` that reads `<word> <number>`.
fn label_of(after: &str) -> Option<String> {
    let (word, rest) = after.trim().split_once(char::is_whitespace)?;
    opening_number(rest.trim_start())
        .is_some()
        .then(|| word.to_owned())
}

/// A cell's number: the number after the metric label when the cell holds the label, else a number opening the cell.
fn number_of(cell: &str, label: Option<&str>) -> Option<f64> {
    label
        .and_then(|label| {
            cell.find(label)
                .and_then(|at| first_number(&cell[at + label.len()..]))
                .map(|(value, _)| value)
        })
        .or_else(|| opening_number(cell))
}

/// The number that opens `text`, if there is one.
fn opening_number(text: &str) -> Option<f64> {
    first_number(text)
        .filter(|(_, at)| *at == 0)
        .map(|(value, _)| value)
}

/// The first number in `text`, with where it starts: an optional minus sign, digits, an optional fraction and an
/// optional exponent, not part of a word. The whole token is the number.
fn first_number(text: &str) -> Option<(f64, usize)> {
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let signed = bytes[at] == b'-' && bytes.get(at + 1).is_some_and(u8::is_ascii_digit);
        if !signed && !bytes[at].is_ascii_digit() {
            at += 1;
            continue;
        }
        let mut end = if signed { at + 1 } else { at };
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if bytes.get(end) == Some(&b'.') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit) {
            end += 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
        }
        if matches!(bytes.get(end), Some(&(b'e' | b'E'))) {
            let digits = end + 1 + usize::from(matches!(bytes.get(end + 1), Some(&(b'+' | b'-'))));
            if bytes.get(digits).is_some_and(u8::is_ascii_digit) {
                end = digits;
                while end < bytes.len() && bytes[end].is_ascii_digit() {
                    end += 1;
                }
            }
        }
        let joined = at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'.');
        if !joined {
            return text[at..end]
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
                .map(|value| (value, at));
        }
        at = end;
    }
    None
}

/// The answer for a parsed ledger: its folder, its mtime, the metric and target, the best kept row, the rows, and the
/// open run with its log's last line.
fn answer(ledger: &Ledger, project: &Project) -> Value {
    let rows: Vec<Value> = ledger.rows.iter().map(row_json).collect();
    let mut body = json!({
        "ledger": ledger.folder,
        "at": ledger.at,
        "rows": rows,
    });
    if let Some(metric) = &ledger.metric {
        body["metric"] = json!(metric);
    }
    if let Some(target) = ledger.target {
        body["target"] = json!(target);
    }
    if let Some(best) = ledger.best {
        body["best"] = json!(best);
    }
    if let Some(run) = &ledger.run {
        body["run"] = run_json(run, ledger, project);
    }
    body
}

fn row_json(row: &Row) -> Value {
    json!({
        "id": row.id,
        "what": row.what,
        "after": row.after,
        "value": row.value,
        "verdict": row.verdict,
    })
}

/// The open run, with the last line of its log when the log is readable.
fn run_json(run: &Run, ledger: &Ledger, project: &Project) -> Value {
    let mut body = json!({
        "id": run.id,
        "what": run.what,
        "startedAt": run.started_at,
    });
    if let Some(tail) = read_tail(project, &ledger.dir, &run.log, ledger.metric.as_deref()) {
        body["line"] = json!(tail.line);
        body["value"] = json!(tail.value);
        body["lineAt"] = json!(tail.at);
    }
    body
}

/// The last non-blank line of the log at `log`, resolved from the ledger's folder `dir`, read from its last
/// `TAIL_BYTES`. `None` when the log is not a file inside one of the project's folders or cannot be read.
fn read_tail(project: &Project, dir: &Path, log: &str, label: Option<&str>) -> Option<Tail> {
    let file = fs::canonicalize(dir.join(log)).ok()?;
    let inside = project
        .folders
        .iter()
        .any(|folder| fs::canonicalize(folder).is_ok_and(|root| within(&root, &file).is_some()));
    if !inside {
        return None;
    }
    let mut handle = File::open(&file).ok()?;
    let meta = handle.metadata().ok()?;
    handle
        .seek(SeekFrom::Start(meta.len().saturating_sub(TAIL_BYTES)))
        .ok()?;
    let mut bytes = Vec::new();
    handle.take(TAIL_BYTES).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let line = text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_owned();
    let value = number_of(&line, label);
    Some(Tail {
        line,
        value,
        at: ms(meta.modified().ok()?),
    })
}

fn folder_name(dir: &Path) -> String {
    dir.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

fn ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

fn unread(error: impl std::fmt::Display) -> Refusal {
    Refusal::Down(format!(
        "Frank could not read the hill-climb ledger: {error}"
    ))
}

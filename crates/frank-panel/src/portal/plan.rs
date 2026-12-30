//! The Plan tab: a project's finish plan, read from its own notes.
//!
//! The notes files are the only copy of a plan. This module reads them, keeps the parsed form until a file
//! changes, and never writes them: only the project's agents tick a step.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use serde_json::{Value, json};

use super::shape::{self, Comment, CommentState, Project, Step, StepState, Thread};
use super::{Ask, Hit, Portal, Refusal, Reply, Say, Tab, chat, thread};

pub const TAB: Tab = Tab {
    name: "plan",
    read: Some(read),
    acts: &[("step", answer)],
    rows: None,
    line: Some(line),
    find: Some(find),
    start: Some(watch),
};

/// How often the notes are looked at for a change while no page asks, in milliseconds.
const LOOK_MS: u64 = 1000;

/// What a row or a box says about its step.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Done,
    Doing,
    Open,
    /// Written down as not wanted: not a step any more, only counted.
    Dropped,
}

/// The words a table's state column uses, besides the ones that just mean "not yet".
const STATE_WORDS: &[(&str, Mark)] = &[
    ("works and shown", Mark::Done),
    ("done", Mark::Done),
    ("finished", Mark::Done),
    ("complete", Mark::Done),
    ("completed", Mark::Done),
    ("shipped", Mark::Done),
    ("bought", Mark::Done),
    ("x", Mark::Done),
    ("[x]", Mark::Done),
    ("✓", Mark::Done),
    ("✅", Mark::Done),
    ("doing", Mark::Doing),
    ("in progress", Mark::Doing),
    ("being done", Mark::Doing),
    ("not wanted", Mark::Dropped),
    ("dropped", Mark::Dropped),
    ("cancelled", Mark::Dropped),
];

/// Cells that say there is nothing to say.
const EMPTY_CELLS: &[&str] = &["", "-", "–", "—", "none", "nothing", "n/a"];

/// Phrases that say a step waits for the reader.
const NEEDS_YOU: &[&str] = &[
    "needs you",
    "need you",
    "needs your",
    "need your",
    "waits for you",
    "waiting for you",
    "waits on you",
    "waiting on you",
    "up to you",
    "your yes",
    "for your answer",
    "your decision",
    "your call",
    "your choice",
    "your review",
    "your legal review",
    "you decide",
    "you pick",
    "you approve",
    "you answer",
];

/// The same, for notes that call the reader by name. `{}` is the name.
const NEEDS_NAME: &[&str] = &[
    "needs {}",
    "need {}",
    "waits for {}",
    "waiting for {}",
    "waits on {}",
    "waiting on {}",
    "up to {}",
    "{} decides",
    "{} chooses",
    "{} picks",
    "{} approves",
    "{}'s yes",
    "{}'s answer",
    "{}'s decision",
    "{}'s call",
    "{}'s choice",
];

/// One step as its file has it, before the project's agents or a parked project change how it reads.
struct Row {
    slug: String,
    group: String,
    number: Option<String>,
    title: String,
    detail: String,
    mark: Mark,
    his: bool,
    line: u64,
    proof: Option<String>,
    /// The cell of the table's `who` or `owner` column, when it has one.
    who: Option<String>,
    /// The table's other columns, as (heading, cell).
    more: Vec<(String, String)>,
}

/// A table of numbers to beat: no `state` or `status` column, and a `goal` or `measure` column. Its rows count in no total.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Numbers {
    file: String,
    /// The heading the table has in its file, or empty when it has none.
    heading: String,
    head: NumbersHead,
    rows: Vec<NumbersRow>,
}

/// The column names of a numbers table: the `#`, the measure and `met` when it has them, and the figures a row shows.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct NumbersHead {
    number: Option<String>,
    measure: String,
    met: Option<String>,
    shown: Vec<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct NumbersRow {
    /// A bold measure with no number: it heads the rows under it.
    group: bool,
    number: Option<String>,
    measure: String,
    /// `met`, `not-met`, `neutral` or `none`: what the met cell says, by its words.
    met_kind: &'static str,
    /// The met cell as it shows: `Met` for a met one, otherwise the cell as written.
    met_text: String,
    /// The figures the row shows, in the order of the table's head.
    shown: Vec<String>,
    /// The columns after the shown ones, as (heading, cell), the empty ones left out.
    more: Vec<(String, String)>,
}

/// One notes file, parsed.
struct Sheet {
    file: String,
    rows: Vec<Row>,
    numbers: Vec<Numbers>,
    /// The file's own text, kept only when no step or numbers table was found in it.
    text: Option<String>,
}

type Stamp = (SystemTime, u64);

/// The parsed files, each good until its file's time or size changes.
static SHEETS: Mutex<BTreeMap<PathBuf, (Stamp, Arc<Sheet>)>> = Mutex::new(BTreeMap::new());

/// A step as the page gets it: the shared shape plus what only this tab shows.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Shown {
    #[serde(flatten)]
    step: Step,
    group: String,
    number: Option<String>,
    /// The cell of the table's `who` or `owner` column, when it has one.
    who: Option<String>,
    more: Vec<(String, String)>,
    said: Vec<Comment>,
    /// `startChat` while an answer waits on the step for a chat to be started.
    offer: Option<&'static str>,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileShown {
    file: String,
    done: usize,
    open: usize,
    dropped: usize,
    text: Option<String>,
    error: Option<String>,
}

#[derive(Default)]
struct Plan {
    files: Vec<FileShown>,
    steps: Vec<Shown>,
    numbers: Vec<Numbers>,
}

fn read(portal: &Portal, ask: &Ask) -> Result<Reply, Refusal> {
    let key = ask
        .project
        .ok_or_else(|| Refusal::Bad("Say which project's plan to show.".to_owned()))?;
    let project = project(portal, key)?;
    let mut plan = plan(portal, &project);
    let prefix = format!("s:{}:", project.step_key());
    let candidates: Vec<Vec<String>> = plan
        .steps
        .iter()
        .map(|shown| {
            let slug = shown.step.id.strip_prefix(&prefix).unwrap_or(&shown.step.id);
            project
                .step_keys()
                .into_iter()
                .map(|key| format!("s:{key}:{slug}"))
                .collect()
        })
        .collect();
    let all_ids: Vec<&str> = candidates
        .iter()
        .flat_map(|ids| ids.iter().map(String::as_str))
        .collect();
    let answered = thread::counts(portal, &all_ids);
    for (shown, ids) in plan.steps.iter_mut().zip(&candidates) {
        if ids.iter().any(|id| answered.get(id).is_some_and(|count| *count > 0)) {
            let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
            shown.said = thread::list_many(portal, &refs);
        }
        shown.offer = shown
            .said
            .iter()
            .any(|c| c.who == "you" && c.state == CommentState::Held)
            .then_some("startChat");
    }
    let sum = |part: fn(&FileShown) -> usize| plan.files.iter().map(part).sum::<usize>();
    Ok(Reply::Json(json!({
        "project": project.key,
        "hasNotes": project.notes.is_some(),
        "parked": project.parked,
        "undoMs": portal.settings.undo_secs * 1000,
        "looksFor": portal.settings.plan_files,
        "done": sum(|file| file.done),
        "open": sum(|file| file.open),
        "dropped": sum(|file| file.dropped),
        "files": plan.files,
        "steps": plan.steps,
        "numbers": plan.numbers,
    })))
}

/// Sends his answer about one step to the project's chat. The step itself is not touched.
fn answer(portal: &Portal, say: &Say) -> Result<Value, Refusal> {
    let field = |name: &str| {
        say.body
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let (Some(key), Some(id)) = (field("project"), field("step")) else {
        return Err(Refusal::Bad(
            "That answer does not say which step it is for.".to_owned(),
        ));
    };
    let text = field("text").ok_or_else(|| Refusal::Bad("Write an answer first.".to_owned()))?;
    let project = project(portal, key)?;
    let step = plan(portal, &project)
        .steps
        .into_iter()
        .map(|shown| shown.step)
        .find(|step| step.id == id)
        .ok_or_else(|| Refusal::Missing("That step is not in the plan any more.".to_owned()))?;
    let message = answer_line(&step, text);
    let back = Thread {
        post: step.id.clone(),
        parent: None,
        part: None,
    };
    match chat::ask(portal, &project.key, &message, back) {
        Ok(()) => {}
        Err(Refusal::Missing(why)) if chat::offer(&why).is_some() => {
            // Kept on the step so leaving or reloading the page does not lose the answer.
            let already = thread::list(portal, &step.id)
                .iter()
                .any(|c| c.who == "you" && c.state == CommentState::Held && c.text == text);
            if !already {
                thread::hold(portal, &step.id, text)?;
            }
            portal.changes.touch("plan");
            return Ok(json!({"sent": false, "why": why, "offer": "startChat"}));
        }
        Err(refusal) => return Err(refusal),
    }
    thread::add(portal, &step.id, None, None, "you", text)?;
    portal.changes.touch("plan");
    Ok(json!({ "ok": true }))
}

/// Sends the answers held on a project's steps once its chat exists, and marks each sent.
pub fn send_held(portal: &Portal, key: &str) {
    let Ok(project) = project(portal, key) else {
        return;
    };
    let steps = plan(portal, &project).steps;
    let ids: Vec<&str> = steps.iter().map(|shown| shown.step.id.as_str()).collect();
    let comments = thread::list_many(portal, &ids);
    let mut sent = false;
    for shown in &steps {
        let back = Thread {
            post: shown.step.id.clone(),
            parent: None,
            part: None,
        };
        for comment in comments.iter().filter(|c| {
            c.post == shown.step.id && c.who == "you" && c.state == CommentState::Held
        }) {
            let message = answer_line(&shown.step, &comment.text);
            if chat::ask(portal, &project.key, &message, back.clone()).is_ok()
                && thread::release(portal, &shown.step.id, &comment.id).is_ok()
            {
                sent = true;
            }
        }
    }
    if sent {
        portal.changes.touch("plan");
    }
}

fn answer_line(step: &Step, text: &str) -> String {
    let place = match (&step.file, step.line) {
        (Some(file), Some(line)) => format!(" in {file} (line {line})"),
        _ => String::new(),
    };
    format!("About the step \"{}\"{place}: {text}", step.title)
}

/// The short answer beside the tab's name.
fn line(portal: &Portal, project: &Project) -> String {
    let plan = plan(portal, project);
    let done: usize = plan.files.iter().map(|file| file.done).sum();
    let open: usize = plan.files.iter().map(|file| file.open).sum();
    match (done + open, plan.files.is_empty()) {
        (0, true) => "none yet".to_owned(),
        (0, false) => "to read".to_owned(),
        (all, _) => format!("{done} of {all} done"),
    }
}

/// What comes next in a project, for its line on Home: the first step nobody is on that does not wait for him.
pub fn next(portal: &Portal, project: &Project) -> Option<String> {
    let steps = plan(portal, project).steps;
    let first = |state: StepState| steps.iter().find(|shown| shown.step.state == state);
    first(StepState::Todo)
        .or_else(|| first(StepState::Yours))
        .map(|shown| super::words::summary(&plain(&shown.step.title), super::words::TITLE))
}

/// One open decision of a plan: a step that waits for him and has no answer yet.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Decision {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<String>,
}

/// The open decisions of a project's plan, in plan order. A parked project has none, and a step already
/// done or answered is not one.
pub fn decisions(portal: &Portal, project: &Project) -> Vec<Decision> {
    if project.parked {
        return Vec::new();
    }
    let mut steps = plan(portal, project).steps;
    steps.retain(|shown| shown.step.state == StepState::Yours);
    let ids: Vec<&str> = steps.iter().map(|shown| shown.step.id.as_str()).collect();
    let answered = thread::counts(portal, &ids);
    steps
        .into_iter()
        .filter(|shown| answered.get(&shown.step.id).is_none_or(|count| *count == 0))
        .map(|shown| Decision {
            id: shown.step.id,
            title: shown.step.title,
            number: shown.number,
        })
        .collect()
}

fn find(portal: &Portal, query: &str) -> Vec<Hit> {
    let query = query.to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for project in shape::projects(portal) {
        for shown in plan(portal, &project).steps {
            let title = shown.step.title.to_lowercase();
            if words.iter().all(|word| title.contains(word)) {
                hits.push(Hit {
                    kind: "Plan",
                    title: super::words::summary(&plain(&shown.step.title), super::words::TITLE),
                    sub: format!("{} · {}", project.name, shown.group),
                    link: format!("#project/{}/plan", project.key),
                });
            }
        }
    }
    hits
}

/// Tells open pages when a notes file, or whether a project has an agent at work, changed.
fn watch(portal: &Arc<Portal>) {
    let portal = Arc::clone(portal);
    std::thread::spawn(move || {
        let mut before = look(&portal);
        loop {
            std::thread::sleep(Duration::from_millis(LOOK_MS));
            let now = look(&portal);
            if now != before {
                portal.changes.touch("plan");
                before = now;
            }
        }
    });
}

fn look(portal: &Portal) -> Vec<(String, bool, Vec<Option<Stamp>>)> {
    shape::projects(portal)
        .into_iter()
        .map(|project| {
            let stamps = paths(portal, &project)
                .iter()
                .map(|(_, path)| stamp(path).ok())
                .collect();
            (project.key, project.running > 0, stamps)
        })
        .collect()
}

fn project(portal: &Portal, key: &str) -> Result<Project, Refusal> {
    shape::projects(portal)
        .into_iter()
        .find(|project| project.key == key)
        .ok_or_else(|| Refusal::Missing("There is no project with that name.".to_owned()))
}

/// The plan files of a project, as (name, path). Empty when it has no notes folder.
fn paths(portal: &Portal, project: &Project) -> Vec<(String, PathBuf)> {
    let Some(notes) = &project.notes else {
        return Vec::new();
    };
    crate::tabs::project::plan_files_in(Path::new(notes), &portal.settings.plan_files)
        .into_iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_string_lossy().into_owned();
            Some((name, path))
        })
        .collect()
}

fn plan(portal: &Portal, project: &Project) -> Plan {
    let mut plan = Plan::default();
    let mut sheets = Vec::new();
    for (file, path) in paths(portal, project) {
        match sheet(&file, &path) {
            Ok(sheet) => sheets.push(sheet),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => plan.files.push(FileShown {
                file,
                error: Some(format!("This file could not be read: {error}")),
                ..FileShown::default()
            }),
        }
    }
    let says_doing = sheets
        .iter()
        .flat_map(|sheet| &sheet.rows)
        .any(|row| row.mark == Mark::Doing);
    // The files do not say which step an agent is on, so the first open one that is not his stands for it.
    let mut give_now = project.running > 0 && !says_doing;
    for sheet in sheets {
        let count = |mark: Mark| sheet.rows.iter().filter(|row| row.mark == mark).count();
        plan.files.push(FileShown {
            file: sheet.file.clone(),
            done: count(Mark::Done),
            open: count(Mark::Open) + count(Mark::Doing),
            dropped: count(Mark::Dropped),
            text: sheet.text.clone(),
            error: None,
        });
        plan.numbers.extend(sheet.numbers.iter().map(shown_numbers));
        for row in &sheet.rows {
            let state = match row.mark {
                Mark::Dropped => continue,
                Mark::Done => StepState::Done,
                Mark::Doing => StepState::Now,
                // A parked project asks him nothing.
                Mark::Open if row.his && !project.parked => StepState::Yours,
                Mark::Open if give_now && !row.his => {
                    give_now = false;
                    StepState::Now
                }
                Mark::Open => StepState::Todo,
            };
            plan.steps.push(Shown {
                step: Step {
                    id: format!("s:{}:{}", project.step_key(), row.slug),
                    title: super::words::summary(&row.title, super::words::TITLE),
                    detail: super::words::summary(&row.detail, super::words::BODY),
                    state,
                    file: Some(sheet.file.clone()),
                    line: Some(row.line),
                    proof: row.proof.clone(),
                },
                group: super::words::summary(&row.group, super::words::TITLE),
                number: row.number.clone(),
                who: row
                    .who
                    .as_deref()
                    .map(|who| super::words::summary(who, super::words::TITLE)),
                more: row.more.clone(),
                said: Vec::new(),
                offer: None,
            });
        }
    }
    plan
}

/// A numbers table as the page shows it: the words made plain, the extra cells under More as written.
fn shown_numbers(table: &Numbers) -> Numbers {
    Numbers {
        file: table.file.clone(),
        heading: super::words::summary(&table.heading, super::words::TITLE),
        head: NumbersHead {
            number: table
                .head
                .number
                .as_deref()
                .map(|number| super::words::summary(number, super::words::TITLE)),
            measure: super::words::summary(&table.head.measure, super::words::TITLE),
            met: table
                .head
                .met
                .as_deref()
                .map(|met| super::words::summary(met, super::words::TITLE)),
            shown: table
                .head
                .shown
                .iter()
                .map(|name| super::words::summary(name, super::words::TITLE))
                .collect(),
        },
        rows: table
            .rows
            .iter()
            .map(|row| NumbersRow {
                group: row.group,
                number: row.number.clone(),
                measure: super::words::summary(&row.measure, super::words::BODY),
                met_kind: row.met_kind,
                met_text: super::words::summary(&row.met_text, super::words::TITLE),
                shown: row
                    .shown
                    .iter()
                    .map(|value| super::words::summary(value, super::words::BODY))
                    .collect(),
                more: row.more.clone(),
            })
            .collect(),
    }
}

fn stamp(path: &Path) -> std::io::Result<Stamp> {
    let meta = std::fs::metadata(path)?;
    Ok((meta.modified()?, meta.len()))
}

fn sheet(file: &str, path: &Path) -> std::io::Result<Arc<Sheet>> {
    // Taken before the read: a write in between leaves an old stamp, so the next look reads again.
    let stamp = stamp(path)?;
    let mut sheets = SHEETS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, sheet)) = sheets.get(path).filter(|(seen, _)| *seen == stamp) {
        return Ok(Arc::clone(sheet));
    }
    let bytes = std::fs::read(path)?;
    let sheet = Arc::new(parse(
        file,
        &String::from_utf8_lossy(&bytes),
        &reader_name(),
    ));
    sheets.insert(path.to_path_buf(), (stamp, Arc::clone(&sheet)));
    Ok(sheet)
}

/// The name notes may call the reader by: his login name on this machine, in small letters.
fn reader_name() -> String {
    std::env::var("USER").unwrap_or_default().to_lowercase()
}

/// Which column of a table holds what.
struct Columns {
    heads: Vec<String>,
    number: Option<usize>,
    title: usize,
    state: usize,
    left: Option<usize>,
    who: Option<usize>,
    proof: Option<usize>,
}

impl Columns {
    /// `None` when the table does not list steps: it has no state column after a title column.
    fn of(heads: Vec<String>) -> Option<Self> {
        let low: Vec<String> = heads
            .iter()
            .map(|head| plain(head).to_lowercase())
            .collect();
        let at = |test: fn(&str) -> bool| low.iter().position(|head| test(head));
        let is_number = |head: &str| matches!(head, "#" | "no" | "nr" | "number");
        let title = low.iter().position(|head| !is_number(head))?;
        let state = at(|head| matches!(head, "state" | "status"))?;
        if state <= title {
            return None;
        }
        Some(Self {
            number: low.iter().position(|head| is_number(head)),
            title,
            state,
            left: at(|head| head.contains("left") || head.starts_with("next")),
            who: at(|head| head.starts_with("who") || head == "owner"),
            proof: at(|head| head == "proof"),
            heads,
        })
    }
}

/// A box line and the indented lines under it, before it becomes a row.
struct Tick {
    line: u64,
    mark: Mark,
    text: String,
}

struct Reader<'a> {
    file: String,
    name: &'a str,
    /// The letter a table may use for the reader, when the file itself says so ("J = the user").
    initial: Option<char>,
    group: String,
    slugs: BTreeSet<String>,
    rows: Vec<Row>,
    numbers: Vec<Numbers>,
}

fn parse(file: &str, text: &str, name: &str) -> Sheet {
    let low = text.to_lowercase();
    let initial = name
        .chars()
        .next()
        .filter(|letter| low.contains(&format!("{letter} = {name}")));
    let mut reader = Reader {
        file: slug(file),
        name,
        initial,
        group: String::new(),
        slugs: BTreeSet::new(),
        rows: Vec::new(),
        numbers: Vec::new(),
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut tick: Option<Tick> = None;
    let mut fenced = false;
    let mut at = 0;
    while let Some(line) = lines.get(at) {
        let number = at as u64 + 1;
        at += 1;
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        if let Some((mark, text)) = tick_line(line) {
            if let Some(tick) = tick.replace(Tick {
                line: number,
                mark,
                text: text.to_owned(),
            }) {
                reader.tick(&tick);
            }
            continue;
        }
        let indented = !trimmed.is_empty() && line.starts_with([' ', '\t']);
        if let Some(tick) = tick.as_mut().filter(|_| indented) {
            tick.text.push(' ');
            tick.text
                .push_str(trimmed.trim_start_matches(['-', '*', '+']).trim_start());
            continue;
        }
        if let Some(tick) = tick.take() {
            reader.tick(&tick);
        }
        if let Some(title) = heading(trimmed) {
            reader.group = plain(title);
        } else if trimmed.starts_with('|') && lines.get(at).is_some_and(|next| is_rule(next)) {
            at += 1;
            let first = at;
            while lines
                .get(at)
                .is_some_and(|next| next.trim_start().starts_with('|'))
            {
                at += 1;
            }
            let heads = cells(trimmed);
            if let Some(columns) = NumberColumns::of(&heads) {
                reader.numbers.push(Numbers {
                    file: file.to_owned(),
                    heading: reader.group.clone(),
                    head: columns.head(&heads),
                    rows: lines[first..at]
                        .iter()
                        .filter_map(|row| numbers_row(&columns, &heads, &cells(row)))
                        .collect(),
                });
            } else if let Some(columns) = Columns::of(heads) {
                for (offset, row) in lines[first..at].iter().enumerate() {
                    reader.table_row(&columns, cells(row), (first + offset + 1) as u64);
                }
            }
        }
    }
    if let Some(tick) = tick {
        reader.tick(&tick);
    }
    let text = (reader.rows.is_empty() && reader.numbers.is_empty()).then(|| text.to_owned());
    Sheet {
        file: file.to_owned(),
        rows: reader.rows,
        numbers: reader.numbers,
        text,
    }
}

impl Reader<'_> {
    fn tick(&mut self, tick: &Tick) {
        let (title, rest) = first_sentence(&tick.text);
        let (detail, proof) = match (tick.mark, rest.split_once("Proof:")) {
            (Mark::Done, Some((detail, proof))) => (detail.trim(), Some(proof.trim().to_owned())),
            (Mark::Done, None) if !rest.is_empty() => ("", Some(rest.to_owned())),
            _ => (rest, None),
        };
        let row = Row {
            slug: self.slug(title),
            group: self.group.clone(),
            number: None,
            title: title.to_owned(),
            detail: detail.to_owned(),
            mark: tick.mark,
            his: says_his(&tick.text, self.name),
            line: tick.line,
            proof,
            who: None,
            more: Vec::new(),
        };
        self.rows.push(row);
    }

    fn table_row(&mut self, columns: &Columns, cells: Vec<String>, line: u64) {
        let cell = |at: usize| cells.get(at).map_or("", String::as_str);
        let filled = |at: Option<usize>| {
            at.map(cell)
                .filter(|text| !EMPTY_CELLS.contains(&plain(text).to_lowercase().as_str()))
        };
        let full_title = cell(columns.title);
        if full_title.is_empty() {
            return;
        }
        let state = plain(cell(columns.state));
        if state.is_empty() {
            // A row with only a name heads the rows under it.
            self.group = plain(full_title);
            return;
        }
        let (number, title) = match columns.number {
            Some(at) => (
                Some(cell(at).to_owned()).filter(|text| !text.is_empty()),
                full_title,
            ),
            None => leading_number(full_title),
        };
        let word = state
            .split('(')
            .next()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let mark = STATE_WORDS
            .iter()
            .find(|(name, _)| *name == word)
            .map_or(Mark::Open, |(_, mark)| *mark);
        let left = filled(columns.left);
        let detail = match (mark, left) {
            (Mark::Done, left) => left.unwrap_or_default().to_owned(),
            (_, Some(left)) => format!("{state}: {left}"),
            (_, None) => state,
        };
        let who = filled(columns.who);
        let his = match who {
            Some(who) => self.starts_with_him(who),
            None => left.is_some_and(|left| says_his(left, self.name)),
        };
        let own = [
            columns.number,
            Some(columns.title),
            Some(columns.state),
            columns.left,
            columns.proof,
            columns.who,
        ];
        let more = (0..columns.heads.len())
            .filter(|at| !own.contains(&Some(*at)))
            .filter_map(|at| {
                filled(Some(at)).map(|text| (plain(&columns.heads[at]), text.to_owned()))
            })
            .collect();
        let row = Row {
            slug: self.slug(title),
            group: self.group.clone(),
            number,
            title: title.to_owned(),
            detail,
            mark,
            his,
            line,
            proof: filled(columns.proof).map(str::to_owned),
            who: who.map(str::to_owned),
            more,
        };
        self.rows.push(row);
    }

    /// Whoever a "who" cell names first has to move first: "the user, agent" waits for the user, "Agent, the user" does not yet.
    fn starts_with_him(&self, who: &str) -> bool {
        let words: Vec<String> = who
            .split(|letter: char| !letter.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect();
        let Some(first) = words.first() else {
            return false;
        };
        if first == "you" || (!self.name.is_empty() && first == self.name) {
            return true;
        }
        let letters_only = words.iter().all(|word| word.chars().count() == 1);
        letters_only
            && self
                .initial
                .is_some_and(|initial| first.starts_with(initial))
    }

    /// The part of a step's id that stays the same when its line moves or its state changes.
    fn slug(&mut self, title: &str) -> String {
        let base = format!("{}:{}", self.file, slug(title));
        let mut name = base.clone();
        let mut copy = 1;
        while !self.slugs.insert(name.clone()) {
            copy += 1;
            name = format!("{base}-{copy}");
        }
        name
    }
}

fn slug(text: &str) -> String {
    let low = text.to_lowercase();
    let words: Vec<&str> = low
        .split(|letter: char| !letter.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    words.join("-")
}

/// Text without the marks that make it bold, code or a link to another note.
fn plain(text: &str) -> String {
    text.replace("**", "")
        .replace('`', "")
        .replace("[[", "")
        .replace("]]", "")
        .trim()
        .to_owned()
}

fn heading(line: &str) -> Option<&str> {
    let title = line.trim_start_matches('#');
    (title.len() < line.len())
        .then(|| title.strip_prefix(' '))
        .flatten()
        .map(str::trim)
}

/// `- [ ] text`, `* [x] text` or `1. [ ] text`.
fn tick_line(line: &str) -> Option<(Mark, &str)> {
    let line = line.trim_start();
    let after = match line.strip_prefix(['-', '*', '+']) {
        Some(after) => after,
        None => {
            let after = line.trim_start_matches(|letter: char| letter.is_ascii_digit());
            if after.len() == line.len() {
                return None;
            }
            after.strip_prefix(['.', ')'])?
        }
    };
    let mut letters = after
        .strip_prefix(' ')?
        .trim_start()
        .strip_prefix('[')?
        .chars();
    let mark = match letters.next()? {
        'x' | 'X' => Mark::Done,
        '/' => Mark::Doing,
        '-' => Mark::Dropped,
        ' ' => Mark::Open,
        _ => return None,
    };
    let text = letters.as_str().strip_prefix("] ")?.trim();
    (!text.is_empty()).then_some((mark, text))
}

/// The line under a table's head: `|---|:--|`.
fn is_rule(line: &str) -> bool {
    let line = line.trim();
    line.starts_with('|')
        && line.contains('-')
        && line
            .chars()
            .all(|letter| matches!(letter, '|' | '-' | ':' | ' ' | '\t'))
}

fn cells(line: &str) -> Vec<String> {
    let line = line.trim();
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut letters = line.strip_prefix('|').unwrap_or(line).chars().peekable();
    while let Some(letter) = letters.next() {
        match letter {
            '\\' if letters.peek() == Some(&'|') => {
                letters.next();
                cell.push('|');
            }
            '|' => cells.push(std::mem::take(&mut cell).trim().to_owned()),
            _ => cell.push(letter),
        }
    }
    if !cell.trim().is_empty() {
        cells.push(cell.trim().to_owned());
    }
    cells
}

/// The columns of a table of numbers: no `state` or `status` column, and a `goal` or `measure` column.
struct NumberColumns {
    number: Option<usize>,
    measure: usize,
    met: Option<usize>,
    /// The figure columns a row shows, in order: the first three.
    shown: Vec<usize>,
    /// The figure columns after those, which show behind a click on the row.
    more: Vec<usize>,
}

impl NumberColumns {
    fn of(heads: &[String]) -> Option<Self> {
        let low: Vec<String> = heads
            .iter()
            .map(|head| plain(head).to_lowercase())
            .collect();
        let at = |name: &str| low.iter().position(|head| head == name);
        if low
            .iter()
            .any(|head| matches!(head.as_str(), "state" | "status"))
        {
            return None;
        }
        let measure = at("goal").or_else(|| at("measure"))?;
        let number = at("#");
        let met = at("met");
        let target = at("target");
        let mut figures: Vec<usize> = (0..low.len())
            .filter(|&col| {
                col != measure && Some(col) != number && Some(col) != met && Some(col) != target
            })
            .collect();
        if let Some(target) = target {
            // The target comes right after the first figure, so it shows in the row.
            let after_first = figures.len().min(1);
            figures.insert(after_first, target);
        }
        let more = figures.split_off(figures.len().min(3));
        Some(Self {
            number,
            measure,
            met,
            shown: figures,
            more,
        })
    }

    fn head(&self, heads: &[String]) -> NumbersHead {
        NumbersHead {
            number: self.number.map(|at| plain(&heads[at])),
            measure: plain(&heads[self.measure]),
            met: self.met.map(|at| plain(&heads[at])),
            shown: self.shown.iter().map(|&at| plain(&heads[at])).collect(),
        }
    }
}

/// One row of a numbers table. `None` for a row with no measure.
fn numbers_row(columns: &NumberColumns, heads: &[String], cells: &[String]) -> Option<NumbersRow> {
    let cell = |at: usize| cells.get(at).map_or("", String::as_str);
    let raw = cell(columns.measure);
    if plain(raw).is_empty() {
        return None;
    }
    let number = columns
        .number
        .map(|at| plain(cell(at)))
        .filter(|text| !text.is_empty());
    let group = number.is_none() && raw.trim().starts_with("**");
    let (met_kind, met_text) = match columns.met {
        Some(at) => met_cell(cell(at)),
        None => ("none", String::new()),
    };
    let shown = columns.shown.iter().map(|&at| plain(cell(at))).collect();
    let more = columns
        .more
        .iter()
        .filter(|&&at| !EMPTY_CELLS.contains(&plain(cell(at)).to_lowercase().as_str()))
        .map(|&at| (plain(&heads[at]), plain(cell(at))))
        .collect();
    Some(NumbersRow {
        group,
        number,
        measure: plain(raw),
        met_kind,
        met_text,
        shown,
        more,
    })
}

/// What a numbers table's met cell says, read by its words: `met` for yes or done, `not-met` for no, not done or
/// a value that begins with behind, `neutral` for anything else, `none` for an empty cell. Returns the kind and the text to show.
fn met_cell(cell: &str) -> (&'static str, String) {
    let text = plain(cell);
    let low = text.to_lowercase();
    let kind = match low.as_str() {
        "" => "none",
        "yes" | "done" => "met",
        "no" | "not done" => "not-met",
        _ if low.starts_with("behind") => "not-met",
        _ => "neutral",
    };
    let shown = if kind == "met" {
        "Met".to_owned()
    } else {
        text
    };
    (kind, shown)
}

/// `7 Opens an app by name` as its number and its name.
fn leading_number(title: &str) -> (Option<String>, &str) {
    match title.split_once(' ') {
        Some((number, rest)) if number.chars().all(|letter| letter.is_ascii_digit()) => {
            (Some(number.to_owned()), rest.trim())
        }
        _ => (None, title),
    }
}

/// Splits a step's text after its first sentence. A stop inside code, a link or brackets, or before a small
/// letter, does not end one.
fn first_sentence(text: &str) -> (&str, &str) {
    let mut depth = 0_usize;
    let mut code = false;
    for (at, letter) in text.char_indices() {
        match letter {
            '`' => code = !code,
            '(' | '[' if !code => depth += 1,
            ')' | ']' if !code => depth = depth.saturating_sub(1),
            '.' if !code && depth == 0 => {
                let after = &text[at + 1..];
                let rest = after.trim_start();
                let new_sentence =
                    rest.len() < after.len() && !rest.starts_with(char::is_lowercase);
                if rest.is_empty() || new_sentence {
                    return (&text[..at], rest);
                }
            }
            _ => {}
        }
    }
    (text, "")
}

/// Whether a line says in words that it waits for the reader.
fn says_his(text: &str, name: &str) -> bool {
    // Join compounds like "needs-review" but keep punctuation in "needs you--please" as a boundary.
    let text = text.to_lowercase().replace('’', "'");
    let mut low = String::with_capacity(text.len());
    for (at, letter) in text.char_indices() {
        if letter == '-'
            && text[..at].ends_with(char::is_alphanumeric)
            && text[at + 1..].starts_with(char::is_alphanumeric)
        {
            continue;
        }
        low.push(letter);
    }
    let words: Vec<&str> = low
        .split(|letter: char| !letter.is_alphanumeric() && letter != '\'')
        .filter(|word| !word.is_empty())
        .collect();
    let line = format!(" {} ", words.join(" "));
    let has = |phrase: &str| line.contains(&format!(" {phrase} "));
    NEEDS_YOU.iter().any(|phrase| has(phrase))
        || (!name.is_empty()
            && NEEDS_NAME
                .iter()
                .any(|phrase| has(&phrase.replace("{}", name))))
}

//! What the portal's Posts tab reads of past work: the agents that were started for their own sake,
//! from the session archive, and the plain title and text a finished one gets from its own report.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use frank_archive::session_archive;
use frank_fmt::headline::{clip_words, headline};
use frank_settings::session_search::SessionSearchSettings;

/// The shipped roles that check or carry another agent's work. What they do is a step of that work.
const STEP_ROLES: [&str; 8] = [
    "reviewer",
    "verifier",
    "docs-keeper",
    "mechanical",
    "rebaser",
    "lander",
    "watcher",
    "babysitter",
];
/// Runs to each name past which a role works to a timer: it comes back under the same few names all day, where an
/// agent somebody starts for a piece of work gets a name of its own.
const TIMER_RUNS: usize = 10;
/// Characters of a post's title and of its text.
const TITLE: usize = 140;
const BODY: usize = 420;
/// Bytes of a report's opening a title may come from: past it a sentence no longer says what the work was.
const OPENING: usize = 1500;
/// The words a report opens the line with that offers something to try.
const TRY: &str = "Try this:";
/// Rows whose reports are read in one statement.
const CHUNK: usize = 200;
/// What a sentence about the work's paperwork opens with.
const PAPERWORK: [&str; 21] = [
    "Acceptance",
    "Branch",
    "Changed",
    "Command",
    "Commit",
    "Data considered",
    "Decisions",
    "Exit",
    "Files",
    "Head",
    "I ran",
    "Merge",
    "Path",
    "PR ",
    "Pull request",
    "Read ",
    "Report",
    "Saved",
    "The full report",
    "Worktree",
    "Written",
];

/// What a sentence that leans on the one before it opens with. It is no title.
const LEANING: [&str; 11] = [
    "Everything else",
    "It ",
    "Its ",
    "No ",
    "None ",
    "Nothing ",
    "Of these",
    "That ",
    "These ",
    "They ",
    "This ",
];

/// Whether an agent of this role does a step of somebody else's work.
pub fn is_step(role: &str) -> bool {
    // A role made from a shipped one keeps its first word: `verifier-vision`.
    STEP_ROLES.iter().any(|step| {
        role.strip_prefix(step)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
    })
}

/// Whether an agent of this role checks, looks things up or plans for somebody else's work rather than making a piece
/// of it: a step, or a researcher, explorer, diagnosis or planner.
pub fn is_helper(role: &str) -> bool {
    is_step(role)
        || ["researcher", "explorer", "diagnose", "planner"]
            .iter()
            .any(|helper| {
                role.strip_prefix(helper)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
            })
}

/// How an agent ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// It ended with a result.
    Done,
    /// It says it cannot go on.
    Blocked,
    Failed,
    /// It ran out of the time or the money it was given.
    Spent,
}

/// The end an agent's state and report say, or `None` for one that makes no post: still running, stopped by
/// hand, without a report, or a routine step by its own first word.
pub fn end(state: &str, report: Option<&str>) -> Option<End> {
    let first = report
        .unwrap_or_default()
        .split(|c: char| !c.is_alphanumeric())
        .find(|word| !word.is_empty());
    match (state, first) {
        (_, Some("ROUTINE" | "SUPERSEDED")) => None,
        ("completed", Some("BLOCKED")) => Some(End::Blocked),
        ("completed", Some(_)) => Some(End::Done),
        ("failed", _) => Some(End::Failed),
        ("budget", _) => Some(End::Spent),
        _ => None,
    }
}

/// One agent's run: what a post is made from.
#[derive(Debug, Clone)]
pub struct Run {
    /// The agent's number, `lane-…`.
    pub lane: String,
    /// The name it was started under.
    pub name: Option<String>,
    pub end: End,
    /// When it ended, in milliseconds since the epoch.
    pub at: u64,
    pub report: String,
    pub error: Option<String>,
    /// The lane's session file, where its goal is in its first order.
    pub transcript: Option<String>,
    /// The folder the agent ran in, as the archive names it (`folder_name` writes the same form), when it has one.
    pub workspace: Option<String>,
}

/// One post an agent's run makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub id: String,
    /// `try`, `done` or `problem`.
    pub kind: &'static str,
    pub title: String,
    pub body: String,
    /// What to open or run: an address, a file or a command.
    pub link: Option<String>,
}

/// The work itself and each thing a finished job offers to try. An offer alone still gives the job a post.
pub fn pieces(run: &Run) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let Told { title: first, rest } = told(&run.report);
    if run.end == End::Done {
        let offers = offers(&run.report);
        if !offers.is_empty() {
            let many = offers.len() > 1;
            let body = clip(first.as_deref().unwrap_or(&rest.join(" ")), BODY);
            for (at, (title, link)) in offers.into_iter().enumerate() {
                pieces.push(Piece {
                    id: if many {
                        format!("t:{}.{}", run.lane, at + 1)
                    } else {
                        format!("t:{}", run.lane)
                    },
                    kind: "try",
                    title: clip(&title, TITLE),
                    body: body.clone(),
                    link,
                });
            }
        }
    }
    let (kind, title, body) = match run.end {
        End::Done => ("done", first, rest),
        End::Blocked | End::Spent => ("problem", first, rest),
        End::Failed => {
            let why = run
                .error
                .as_deref()
                .and_then(|error| told(error).title)
                .map_or(rest, |why| vec![why]);
            ("problem", first, why)
        }
    };
    let (title, body) = lead(title, body);
    if !title.is_empty() || !body.is_empty() || !pieces.is_empty() {
        pieces.push(Piece {
            id: format!("l:{}", run.lane),
            kind,
            title: clip(title.trim_end_matches('.'), TITLE),
            body: clip(&body, BODY),
            link: pull_request(&run.report),
        });
    }
    pieces
}

/// A post's title and text. A post with no sentence standing alone as its title takes its first text sentence as the
/// title, so a title is never empty while there is text.
fn lead(title: Option<String>, mut body: Vec<String>) -> (String, String) {
    let title = match title {
        Some(title) => title,
        None if body.is_empty() => String::new(),
        None => body.remove(0),
    };
    (title, body.join(" "))
}

/// An agent's name as words: `PhoneStepTimes-2` reads `Phone step times`.
pub fn spoken(name: &str) -> String {
    let name = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '-');
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len() + 8);
    for (at, &c) in chars.iter().enumerate() {
        if matches!(c, '-' | '_' | ' ') {
            out.push(' ');
            continue;
        }
        let before = at.checked_sub(1).map(|before| chars[before]);
        let next_small = chars.get(at + 1).is_some_and(|next| next.is_lowercase());
        let opens = c.is_uppercase()
            && before.is_some_and(|b| b.is_lowercase() || b.is_uppercase() && next_small);
        if opens {
            out.push(' ');
        }
        // A run of capitals is an abbreviation and stays one.
        let shout = c.is_uppercase() && chars.get(at + 1).is_some_and(|next| next.is_uppercase())
            || c.is_uppercase() && before.is_some_and(char::is_uppercase) && !next_small;
        match c {
            c if out.is_empty() => out.extend(c.to_uppercase()),
            c if shout => out.push(c),
            c => out.extend(c.to_lowercase()),
        }
    }
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if out.is_empty() {
        "An agent".to_owned()
    } else {
        out
    }
}

fn clip(text: &str, width: usize) -> String {
    clip_words(text, width, "…", |text| text.chars().count())
}

/// The plain sentences of a report's opening.
#[derive(Default)]
struct Told {
    /// The one that says what was done: the first or the second sentence, when a person can read it on its own.
    title: Option<String>,
    /// Up to two more.
    rest: Vec<String>,
}

fn told(report: &str) -> Told {
    let mut end = report.len().min(OPENING);
    while !report.is_char_boundary(end) {
        end -= 1;
    }
    let opening = report[..end].replace("**", "");
    let mut found = Told::default();
    // A page that opens with a title of its own has said what it is.
    let page = without_verdict(&opening).trim_start();
    if let Some(title) = page.strip_prefix("# ").and_then(|rest| rest.lines().next()) {
        found.title = plain(title.trim());
    }
    let mut seen: Vec<String> = Vec::new();
    let mut starts = vec![0];
    starts.extend(opening.match_indices(['\n', '.']).filter_map(|(at, mark)| {
        (mark == "\n" || opening[at + 1..].starts_with(' ')).then_some(at + 1)
    }));
    for start in starts {
        let rest = without_verdict(&opening[start..]);
        let Some(sentence) = headline(rest, usize::MAX, "", |text| text.chars().count()) else {
            break;
        };
        // The next mark opens the same sentence again when it stands inside this one.
        if seen.iter().any(|told| told.contains(&sentence)) {
            continue;
        }
        if let Some(plain) = plain(&sentence) {
            // `Scope: …` is a line of a form, not a sentence.
            let form = plain
                .split_whitespace()
                .take(3)
                .any(|word| word.ends_with(':'));
            let alone = !form && !LEANING.iter().any(|open| plain.starts_with(open));
            if found.title.is_none() && seen.len() < 2 && alone {
                found.title = Some(plain);
            } else {
                found.rest.push(plain);
            }
        }
        seen.push(sentence);
        if found.rest.len() == 2 {
            break;
        }
    }
    found
}

/// `text` without the verdict its first line opens with: `Summary: PASS (research). ` and its kind.
fn without_verdict(text: &str) -> &str {
    let mut rest = text.trim_start_matches([' ', '*']);
    loop {
        let word = rest.split([' ', '\n']).next().unwrap_or_default();
        let bare = word.trim_matches(|c: char| !c.is_alphanumeric());
        let label =
            matches!(bare, "Status" | "Summary" | "Verdict" | "Result") && word.ends_with(':');
        let verdict = matches!(
            bare,
            "PASS"
                | "FAIL"
                | "OK"
                | "READY"
                | "ISSUES"
                | "ISSUE"
                | "BLOCKED"
                | "DIAGNOSED"
                | "VERDICT"
                | "DONE"
        );
        let aside = word.starts_with('(')
            && rest
                .find(')')
                .is_some_and(|end| !rest[..end].contains('\n'));
        let mark = !word.is_empty() && bare.is_empty();
        let next = if aside && rest.len() != text.len() {
            rest.find(')').map_or(rest, |end| &rest[end + 1..])
        } else if label || verdict || mark && rest.len() != text.len() {
            &rest[word.len()..]
        } else {
            return rest;
        };
        // The verdict ends with its line: the next line is read on its own.
        rest = next.trim_start_matches([' ', '.', ',', ':', ';', '|']);
        if rest.is_empty() || rest.starts_with('\n') {
            return rest;
        }
    }
}

/// `sentence` when a person would say it: at least four words, opened like a sentence, with no path, commit,
/// agent number, address or code in it, and not about the paperwork.
fn plain(sentence: &str) -> Option<String> {
    let opens = sentence.starts_with(|c: char| c.is_uppercase() || c.is_ascii_digit());
    let long = sentence.split_whitespace().count() >= 4;
    let paperwork = PAPERWORK.iter().any(|open| sentence.starts_with(open));
    let machine = sentence.split_whitespace().any(is_machine_word);
    let verdict = without_verdict(sentence).len() != sentence.len();
    (opens && long && !paperwork && !machine && !verdict && !sentence.ends_with(':'))
        .then(|| sentence.to_owned())
}

fn is_machine_word(word: &str) -> bool {
    let word =
        word.trim_matches(|c: char| !c.is_alphanumeric() && c != '/' && c != '~' && c != '-');
    let hex = word.len() >= 7
        && word.bytes().all(|b| b.is_ascii_hexdigit())
        && word.bytes().any(|b| b.is_ascii_digit())
        && word.bytes().any(|b| b.is_ascii_alphabetic());
    let numbered = word
        .strip_prefix("lane-")
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    let file = word.rsplit_once('.').is_some_and(|(stem, end)| {
        stem.ends_with(|c: char| c.is_ascii_alphabetic())
            && (2..=6).contains(&end.len())
            && end != "md"
            && end.bytes().all(|b| b.is_ascii_lowercase())
    });
    let flag = word.starts_with("--");
    hex || numbered
        || file
        || flag
        || word.contains(['/', '_', '@', '=', '{', '<', '|', '~'])
        || word.contains("::")
}

/// What the report offers to try: each `Try this: <what it is> | <address, file or command>` line.
fn offers(report: &str) -> Vec<(String, Option<String>)> {
    report
        .lines()
        .filter_map(|line| {
            let line = line.replace("**", "");
            let line = line.trim_start_matches([' ', '-', '*', '#', '>']);
            let offer = line.strip_prefix(TRY)?.trim();
            let (what, how) = offer.split_once(" | ").unwrap_or((offer, ""));
            let how = how.trim().trim_matches('`').trim();
            let how = if how.is_empty() {
                address(what)
            } else {
                Some(how.to_owned())
            };
            let what = what.replace('`', "");
            (!what.trim().is_empty()).then(|| (what.trim().to_owned(), how))
        })
        .collect()
}

fn address(text: &str) -> Option<String> {
    text.split_whitespace()
        .map(|word| word.trim_matches(|c: char| "`<>()[],.*".contains(c)))
        .find(|word| word.starts_with("https://") || word.starts_with("http://"))
        .map(str::to_owned)
}

/// The pull request the report names, so that `Open` shows the change.
fn pull_request(report: &str) -> Option<String> {
    report
        .split_whitespace()
        .filter_map(address)
        .find(|address| {
            address
                .rsplit_once("/pull/")
                .is_some_and(|(_, number)| number.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// One agent the archive lists, before its report is read.
#[derive(Debug, Clone)]
pub struct Listed {
    pub lane: String,
    pub name: Option<String>,
    /// The project's folder when the archive names one.
    pub folder: Option<String>,
    /// The archive's folder name for the directory the agent ran in, as [`folder_name`] writes it.
    pub workspace: String,
    pub started: u64,
    /// It ended with something to read.
    pub ended: bool,
}

/// The archive's name for a folder. The archive's own copy is `frank_session`'s `default_session_dir`, a crate this
/// layer may not use.
pub fn folder_name(folder: &str) -> String {
    let encoded = folder
        .strip_prefix('/')
        .unwrap_or(folder)
        .replace(['/', '\\', ':'], "-");
    format!("--{encoded}--")
}

/// The whole report the lane whose transcript is at `path` delivered, read the way the archive fills
/// `lane_runs.report` (`session_archive::transcript_report`). The live lane row holds the report's first line only
/// (`report_clip`), so a `Try this:` line under it is in this text. `None` when the transcript cannot be read or
/// holds no report.
pub fn full_report(path: &Path) -> Option<String> {
    session_archive::transcript_report(path)
}

/// Reads the archive's agents that no agent started and that do no step of other work, newest first. `scheduled` is
/// the names of the jobs that run to a timer now. `want` sees each agent and says whether its report is needed; `take`
/// gets those runs in lots, so the newest show before the oldest are read. The answer is the roles that work to a
/// timer. No archive yet is no past. The list reads no report, so it stays quick on a large archive.
pub fn past(
    agent_dir: &Path,
    scheduled: &BTreeSet<String>,
    mut want: impl FnMut(&Listed) -> bool,
    mut take: impl FnMut(Vec<(Listed, Run)>),
) -> anyhow::Result<BTreeSet<String>> {
    let Some(conn) = open_archive(agent_dir)? else {
        return Ok(BTreeSet::new());
    };
    let listed = session_archive::query_readonly(
        &conn,
        "SELECT lane, label, target_repo, workspace, started_ms, seat, \
         state IN ('failed', 'budget') OR state = 'completed' AND report IS NOT NULL \
         FROM lane_runs WHERE lane GLOB 'lane-[0-9]*' AND COALESCE(parent, '') = '' AND COALESCE(depth, 0) = 0 \
         AND report_routine = 0 AND COALESCE(outcome, '') <> 'verdict' ORDER BY rowid DESC",
    )?;
    let mut names: BTreeMap<&str, (usize, BTreeSet<&str>)> = BTreeMap::new();
    for row in &listed.rows {
        if let (Some(role), Some(name)) = (row[5].as_str(), row[1].as_str()) {
            let (runs, names) = names.entry(role).or_default();
            *runs += 1;
            names.insert(name);
        }
    }
    let timers: BTreeSet<String> = names
        .into_iter()
        .filter(|(_, (runs, names))| *runs > names.len() * TIMER_RUNS)
        .map(|(role, _)| role.to_owned())
        .collect();
    let mut wanted: Vec<Listed> = Vec::new();
    for row in &listed.rows {
        let text = |at: usize| {
            row[at]
                .as_str()
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        let Some(lane) = text(0) else { continue };
        if text(5).is_some_and(|role| is_helper(&role) || timers.contains(&role))
            || text(1).is_some_and(|name| scheduled.contains(&name))
        {
            continue;
        }
        let one = Listed {
            lane,
            name: text(1),
            folder: text(2),
            workspace: text(3).unwrap_or_default(),
            started: row[4].as_u64().unwrap_or(0),
            ended: row[6].as_i64() == Some(1),
        };
        if want(&one) && one.ended {
            wanted.push(one);
        }
    }
    for lot in wanted.chunks(CHUNK) {
        let lanes: Vec<String> = lot.iter().map(|one| literal(&one.lane)).collect();
        let read = session_archive::query_readonly(
            &conn,
            &run_select(&format!("lane IN ({})", lanes.join(", ")), false),
        )?;
        let mut runs = Vec::with_capacity(read.rows.len());
        for row in 0..read.rows.len() {
            let Some(run) = run_from(&read, row) else {
                continue;
            };
            let Some(one) = lot.iter().find(|one| one.lane == run.lane) else {
                continue;
            };
            runs.push((one.clone(), run));
        }
        // A page or picture the job made can be named past the opening read for the list: read those reports whole
        // and keep the name check in SQL so the full text is only sent for a row that names an artifact at all.
        let blind: Vec<String> = runs
            .iter()
            .filter(|(_, run)| !names_artifact(&run.report))
            .map(|(one, _)| literal(&one.lane))
            .collect();
        if !blind.is_empty()
            && let Ok(whole) = session_archive::query_readonly(
                &conn,
                &run_select(
                    &format!(
                        "lane IN ({}) AND ({} )",
                        blind.join(", "),
                        ARTIFACT_EXTENSIONS
                            .iter()
                            .map(|ext| format!("instr(lower(report), '{ext}') > 0"))
                            .collect::<Vec<_>>()
                            .join(" OR ")
                    ),
                    true,
                ),
            )
        {
            for row in 0..whole.rows.len() {
                let (Some(lane), Some(report)) =
                    (whole.rows[row][0].as_str(), whole.rows[row][2].as_str())
                else {
                    continue;
                };
                if let Some((_, run)) = runs.iter_mut().find(|(one, _)| one.lane == lane) {
                    run.report = report.to_owned();
                }
            }
        }
        take(runs);
    }
    Ok(timers)
}

/// The extensions of the files a finished post shows as its page or picture.
const ARTIFACT_EXTENSIONS: [&str; 6] = [".html", ".png", ".jpg", ".jpeg", ".webp", ".gif"];

/// Whether `report` names a page or a picture by its extension.
fn names_artifact(report: &str) -> bool {
    let lower = report.to_ascii_lowercase();
    ARTIFACT_EXTENSIONS.iter().any(|ext| lower.contains(ext))
}

/// The archive under `agent_dir`, opened read-only; `None` when there is no archive yet.
fn open_archive(agent_dir: &Path) -> anyhow::Result<Option<session_archive::Connection>> {
    let file = agent_dir.join(frank_settings::FILE);
    let settings = frank_settings::load(&file, &file, false)?.settings;
    let search = settings.get::<SessionSearchSettings>();
    let path = session_archive::archive_path(agent_dir, search.archive_path.as_deref())?;
    if !path.exists() {
        return Ok(None);
    }
    let conn = session_archive::open_read_only_at(&path, search.archive_read_busy_timeout_ms)?;
    Ok(Some(conn))
}

/// The archive's messages of the session file `session_file`, in order, for a transcript the disk no longer holds;
/// empty when the archive holds none or is absent. Read-only.
pub fn archived_rows(agent_dir: &Path, session_file: &str) -> anyhow::Result<Vec<session_archive::SessionRow>> {
    let Some(conn) = open_archive(agent_dir)? else {
        return Ok(Vec::new());
    };
    let rows = session_archive::session_rows(&conn, session_file)?;
    // A transcript the archive first indexed while compressed is filed under its `.zst` name.
    if rows.is_empty() && !session_file.ends_with(".zst") {
        return Ok(session_archive::session_rows(&conn, &format!("{session_file}.zst"))?);
    }
    Ok(rows)
}

/// `text` as a SQL string literal.
fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The statement that reads the `lane_runs` rows `filter` picks, in the columns `run_from` maps. A report is read
/// only as its opening, except where `whole` asks for all of it: a file the report names can sit anywhere in it.
fn run_select(filter: &str, whole: bool) -> String {
    let report = if whole {
        "report".to_owned()
    } else {
        format!("CASE WHEN instr(report, '{TRY}') > 0 THEN report ELSE substr(report, 1, {OPENING}) END")
    };
    format!(
        "SELECT lane, state, {report}, \
         error, CASE WHEN wall_ms > 0 THEN started_ms + wall_ms ELSE updated_at_ms END, transcript, \
         label, started_ms, workspace FROM lane_runs WHERE {filter}"
    )
}

/// The run row `row` of a `run_select` read makes, or `None` when its agent has not ended with a report.
fn run_from(read: &session_archive::QueryOutput, row: usize) -> Option<Run> {
    let row = &read.rows[row];
    let text = |at: usize| {
        row[at]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let report = row[2].as_str().unwrap_or_default().to_owned();
    let end = end(row[1].as_str().unwrap_or_default(), Some(&report))?;
    Some(Run {
        lane: row[0].as_str()?.to_owned(),
        name: text(6),
        end,
        at: row[4].as_u64().unwrap_or(row[7].as_u64().unwrap_or(0)),
        report,
        error: row[3].as_str().map(str::to_owned),
        transcript: row[5].as_str().map(str::to_owned),
        workspace: text(8),
    })
}

/// The run of the lane `lane` in the archive, read as `past` reads one: its newest row, when that agent has ended
/// with a report. `None` when there is none, or when the archive cannot be read.
pub fn one_run(agent_dir: &Path, lane: &str) -> Option<Run> {
    let conn = open_archive(agent_dir).ok()??;
    let read = session_archive::query_readonly(
        &conn,
        &format!(
            "{} ORDER BY started_ms DESC LIMIT 1",
            run_select(&format!("lane = {}", literal(lane)), true)
        ),
    )
    .ok()?;
    (0..read.rows.len()).find_map(|row| run_from(&read, row))
}

/// The folder the lane `lane` last ran in, as the archive names it, when it has one. `None` when the archive has no
/// such lane or cannot be read.
pub fn workspace_for_lane(agent_dir: &Path, lane: &str) -> Option<String> {
    let conn = open_archive(agent_dir).ok()??;
    let read = session_archive::query_readonly(
        &conn,
        &format!(
            "SELECT workspace FROM lane_runs WHERE lane = {} ORDER BY started_ms DESC LIMIT 1",
            literal(lane)
        ),
    )
    .ok()?;
    read.rows
        .first()?
        .first()?
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Every lane's transcript by the sha its ready or landed commit names, as [`transcript_in`] reads it: a key is the sha
/// in lower case, and keeps the newest lane that names it with that lane's place in the read (0 is the newest).
pub type ShaTranscripts = BTreeMap<String, (usize, String)>;

/// The transcripts of every lane whose ready or landed commit is named, read in one query. No archive, or one that
/// cannot be read, names none.
pub fn sha_transcripts(agent_dir: &Path) -> ShaTranscripts {
    let Ok(Some(conn)) = open_archive(agent_dir) else {
        return ShaTranscripts::new();
    };
    let Ok(read) = session_archive::query_readonly(
        &conn,
        "SELECT ready_sha, landed_sha, transcript FROM lane_runs \
         WHERE transcript IS NOT NULL AND (ready_sha IS NOT NULL OR landed_sha IS NOT NULL) \
         ORDER BY started_ms DESC, rowid",
    ) else {
        return ShaTranscripts::new();
    };
    let mut found = ShaTranscripts::new();
    for (place, row) in read.rows.iter().enumerate() {
        let Some(text) = row[2].as_str() else {
            continue;
        };
        for sha in [row[0].as_str(), row[1].as_str()].into_iter().flatten() {
            found
                .entry(sha.to_ascii_lowercase())
                .or_insert((place, text.to_owned()));
        }
    }
    found
}

/// The transcript of the newest lane whose ready or landed commit is `sha`, or the commit with the prefix `sha`, from
/// the map `sha_transcripts` reads. Only a hex `sha` of at least seven digits is looked up, so the prefix cannot match
/// more than the commit named. `None` when no such lane has a transcript.
pub fn transcript_in(transcripts: &ShaTranscripts, sha: &str) -> Option<String> {
    let sha = sha.trim().to_ascii_lowercase();
    if sha.len() < 7 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    transcripts
        .range::<str, _>((
            std::ops::Bound::Included(sha.as_str()),
            std::ops::Bound::Unbounded,
        ))
        .take_while(|(key, _)| key.starts_with(sha.as_str()))
        .min_by_key(|(_, (place, _))| *place)
        .map(|(_, (_, text))| text.clone())
        .filter(|text| !text.is_empty())
}

//! The tags of the archived lanes: the seat, playbook, model family, repo and outcome of each agent run, and
//! whether it was a bake-off run, so runs can be grouped with one query over `tag`.
//!
//! A tag is a slug with its kind in front (`seat-bug-fixer`, `outcome-landed`), and its `why` names the
//! `lane_runs` column it came from. The archive pass copies `lane_facts` onto `lane_runs` before it gets here,
//! so that one table holds every input.
//!
//! `lane_runs` is keyed by text and its implicit rowid may change on `VACUUM`, so a tag's `owner_id` is the
//! lane's `lane_tagged.id` instead, a declared `INTEGER PRIMARY KEY`, and its `owner_table` is `lane_tagged`.
//! This is the only writer of lane tags: a second one would lose its rows each time a lane is written again.
//!
//! A root chat has tags too, under `owner_table` `root_tagged`: its project, the days it was at work, and what
//! the lanes it started were for, taken from the tags of those lanes.

use super::bakeoff::BAKEOFF_TAG;
use super::search::one_line;
use super::*;

use chrono::NaiveDate;

/// The `lane_tagged` table: the integer id a lane's tags are stored under, and the tags last derived for it
/// (one `<tag>\t<why>` line each), which say whether they must be written again. `root_tagged` is the same
/// for the root chats, by session id.
pub(super) const DDL: &str = "
CREATE TABLE IF NOT EXISTS lane_tagged (id INTEGER PRIMARY KEY, lane TEXT NOT NULL UNIQUE, tags TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS root_tagged (id INTEGER PRIMARY KEY, session TEXT NOT NULL UNIQUE, tags TEXT NOT NULL);
";

/// Rows after which a transaction takes no further owner, so the first pass over a large archive never holds
/// the write lock for all of it. A lane has a handful of tags, a root chat one or more for each of its lanes.
const TAG_BATCH: usize = 1000;

/// One kind of owner: the table its ids are in, which is also the `owner_table` of its tags, and the column
/// of that table that names the owner.
struct Owners {
    table: &'static str,
    key: &'static str,
}

const LANES: Owners = Owners {
    table: "lane_tagged",
    key: "lane",
};
/// Sorts after `lane_tagged`, so `frank sessions tags --tag` lists the lanes with a tag before the chats.
const ROOTS: Owners = Owners {
    table: "root_tagged",
    key: "session",
};

/// The `lane_runs` columns the tags of one lane come from, and the tags stored for it.
struct Lane {
    lane: String,
    seat: Option<String>,
    playbook: Option<String>,
    model: Option<String>,
    target_repo: Option<String>,
    workspace: String,
    outcome: Option<String>,
    /// The label of a bake-off run, `None` for any other lane.
    bake_label: Option<String>,
    unit: Option<String>,
    started_ms: Option<i64>,
    transcript: String,
    stored: Option<String>,
}

/// Replaces the tags of every lane and root chat whose derived tags differ from the ones stored, and drops
/// those of an owner that is gone. A pass with no such owner only reads.
///
/// The columns are read before the write lock is taken. A lane that changes in between gets the older
/// tags together with their `lane_tagged.tags`, so the next pass sees the difference and corrects it.
pub(super) fn refresh(conn: &Connection) -> anyhow::Result<()> {
    let lanes: Vec<Lane> = conn
        .prepare(
            "SELECT l.lane, l.seat, l.playbook, l.model, l.target_repo, l.workspace, l.outcome, \
             CASE WHEN l.label LIKE ?1 THEN l.label END, l.unit, l.started_ms, l.transcript, t.tags \
             FROM lane_runs l LEFT JOIN lane_tagged t ON t.lane = l.lane ORDER BY l.lane",
        )?
        .query_map([BAKE_LABEL_PATTERN], |row| {
            Ok(Lane {
                lane: row.get(0)?,
                seat: row.get(1)?,
                playbook: row.get(2)?,
                model: row.get(3)?,
                target_repo: row.get(4)?,
                workspace: row.get(5)?,
                outcome: row.get(6)?,
                bake_label: row.get(7)?,
                unit: row.get(8)?,
                started_ms: row.get(9)?,
                transcript: row.get(10)?,
                stored: row.get(11)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut repos: HashMap<String, String> = HashMap::new();
    for path in lanes.iter().filter_map(|lane| lane.target_repo.as_deref()) {
        if let Some(name) = repo_name(path) {
            repos.entry(slug(path)).or_insert(name);
        }
    }
    let tagged: Vec<(&Lane, String)> = lanes
        .iter()
        .map(|lane| (lane, tags_of(lane, &repos)))
        .collect();
    let pending: Vec<(&str, &str)> = tagged
        .iter()
        .filter(|(lane, tags)| lane.stored.as_deref() != Some(tags.as_str()))
        .map(|(lane, tags)| (lane.lane.as_str(), tags.as_str()))
        .collect();
    write_tags(conn, &LANES, &pending)?;
    drop_gone(conn)?;
    drop_rowid_tags(conn)?;
    refresh_roots(conn, &tagged, &repos)
}

/// Replaces the tags of each of `pending`: an owner's name, and its tags as one `<tag>\t<why>` line each.
fn write_tags(conn: &Connection, owners: &Owners, pending: &[(&str, &str)]) -> anyhow::Result<()> {
    let Owners { table, key } = owners;
    let mark = format!(
        "INSERT INTO {table} ({key}, tags) VALUES (?1, ?2) \
         ON CONFLICT({key}) DO UPDATE SET tags = excluded.tags RETURNING id"
    );
    let clear = format!("DELETE FROM tag WHERE owner_table = '{table}' AND owner_id = ?1");
    let insert =
        format!("INSERT INTO tag (owner_table, owner_id, tag, why) VALUES ('{table}', ?1, ?2, ?3)");
    let mut pending = pending.iter().peekable();
    while pending.peek().is_some() {
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let locked = Instant::now();
        {
            let mut mark = tx.prepare_cached(&mark)?;
            let mut clear = tx.prepare_cached(&clear)?;
            let mut insert = tx.prepare_cached(&insert)?;
            let mut written = 0;
            while written < TAG_BATCH
                && let Some((name, tags)) = pending.next()
            {
                let id: i64 = mark.query_row(params![name, tags], |row| row.get(0))?;
                clear.execute([id])?;
                written += 1;
                for (tag, why) in tags.lines().filter_map(|line| line.split_once('\t')) {
                    written += insert.execute(params![id, tag, why])?;
                }
            }
        }
        commit_then_leave_gap(tx, locked)?;
    }
    Ok(())
}

/// Tags every root chat: a transcript no lane ran, directly in its workspace's folder, which is what
/// `frank sessions search` takes for one. `lanes` are all lanes with their tags.
///
/// A `task` call saves its lane in the folder named after the calling session's transcript, so that folder
/// says which chat started a lane. A lane saved elsewhere, such as one of `frank lane spawn`, names no chat.
fn refresh_roots(
    conn: &Connection,
    lanes: &[(&Lane, String)],
    repos: &HashMap<String, String>,
) -> anyhow::Result<()> {
    let lane_files: HashSet<PathBuf> = lanes
        .iter()
        .map(|(lane, _)| plain_path(Path::new(&lane.transcript)))
        .collect();
    // Each chat's tags with their `why`, by session id, and the session id by transcript name.
    let mut chats: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut sessions: HashMap<String, String> = HashMap::new();
    let mut statement = conn.prepare(
        "SELECT path, workspace, session_id FROM archived_file WHERE COALESCE(lane, 0) = 0 ORDER BY path",
    )?;
    let mut files = statement.query([])?;
    while let Some(row) = files.next()? {
        let path = plain_path(Path::new(row.get_ref(0)?.as_str()?));
        let workspace = row.get_ref(1)?.as_str()?;
        let in_workspace = path.parent().and_then(Path::file_name) == Some(OsStr::new(workspace));
        if !in_workspace || lane_files.contains(&path) {
            continue;
        }
        let Some(name) = path.file_stem().and_then(OsStr::to_str) else {
            continue;
        };
        let session: String = row.get(2)?;
        let tags = chats.entry(session.clone()).or_default();
        let (kind, project) = match repos.get(&slug(workspace)) {
            Some(repo) => ("repo", repo.as_str()),
            None => ("workspace", workspace),
        };
        add_tag(tags, kind, project, "archived_file.workspace");
        // Frank starts a transcript's name with the time its session began, in UTC.
        if let Some(day) = name.get(..10)
            && NaiveDate::parse_from_str(day, "%Y-%m-%d").is_ok()
        {
            add_tag(tags, "date", day, "archived_file.path");
        }
        sessions.insert(name.to_owned(), session);
    }
    for (lane, lane_tags) in lanes {
        let folder = Path::new(&lane.transcript)
            .parent()
            .and_then(Path::file_name)
            .and_then(OsStr::to_str);
        let Some(session) = folder.and_then(|name| sessions.get(name)) else {
            continue;
        };
        let tags = chats.entry(session.clone()).or_default();
        let from = |column: &str| format!("{}: {column}", lane.lane);
        // A reviewer's or verifier's unit is the one it judged, so its own label gives no subject.
        if let Some(unit) = &lane.unit {
            add_tag(tags, "subject", unit, &from("lane_runs.unit"));
        }
        if let Some(started) = lane.started_ms.and_then(DateTime::from_timestamp_millis) {
            let day = started.format("%Y-%m-%d").to_string();
            add_tag(tags, "date", &day, &from("lane_runs.started_ms"));
        }
        for (tag, why) in lane_tags.lines().filter_map(|line| line.split_once('\t')) {
            // On a chat these two would read as its own model and its own project.
            if !matches!(why, "lane_runs.model" | "lane_runs.workspace") {
                tags.entry(tag.to_owned()).or_insert_with(|| from(why));
            }
        }
    }
    let mut stored: HashMap<String, String> = conn
        .prepare("SELECT session, tags FROM root_tagged")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut changed: Vec<(String, String)> = Vec::new();
    for (session, tags) in chats {
        let lines: Vec<String> = tags
            .into_iter()
            .map(|(tag, why)| format!("{tag}\t{why}"))
            .collect();
        let tags = lines.join("\n");
        if stored.remove(&session).as_ref() != Some(&tags) {
            changed.push((session, tags));
        }
    }
    let pending: Vec<(&str, &str)> = changed
        .iter()
        .map(|(session, tags)| (session.as_str(), tags.as_str()))
        .collect();
    write_tags(conn, &ROOTS, &pending)?;
    if stored.is_empty() {
        return Ok(());
    }
    // What is left is no root chat any more, such as a file a lane's record named later.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for session in stored.keys() {
        tx.execute(
            "DELETE FROM tag WHERE owner_table = 'root_tagged' \
             AND owner_id = (SELECT id FROM root_tagged WHERE session = ?1)",
            [session],
        )?;
        tx.execute("DELETE FROM root_tagged WHERE session = ?1", [session])?;
    }
    tx.commit()?;
    Ok(())
}

/// Adds the tag `<kind>-<value>`, unless the value is empty or the tag is there already.
fn add_tag(tags: &mut BTreeMap<String, String>, kind: &str, value: &str, why: &str) {
    let value = slug(value);
    if !value.is_empty() {
        tags.entry(format!("{kind}-{value}"))
            .or_insert_with(|| why.to_owned());
    }
}

/// Drops the bake-off tags an older build stored under a `lane_runs` rowid, which may by now be another
/// lane's. Runs after the lanes have their own; once the rows are gone it only reads.
fn drop_rowid_tags(conn: &Connection) -> anyhow::Result<()> {
    let any: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tag WHERE owner_table = 'lane_runs')",
        [],
        |row| row.get(0),
    )?;
    if any {
        conn.execute("DELETE FROM tag WHERE owner_table = 'lane_runs'", [])?;
    }
    Ok(())
}

/// Drops the tags and the id of each lane `lane_runs` no longer holds, such as a `session:` fallback row
/// that was replaced once a record named its lane.
fn drop_gone(conn: &Connection) -> anyhow::Result<()> {
    const GONE: &str = "NOT EXISTS (SELECT 1 FROM lane_runs l WHERE l.lane = lane_tagged.lane)";
    let any: bool = conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM lane_tagged WHERE {GONE})"),
        [],
        |row| row.get(0),
    )?;
    if !any {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute(
        &format!(
            "DELETE FROM tag WHERE owner_table = 'lane_tagged' \
             AND owner_id IN (SELECT id FROM lane_tagged WHERE {GONE})"
        ),
        [],
    )?;
    tx.execute(&format!("DELETE FROM lane_tagged WHERE {GONE}"), [])?;
    tx.commit()?;
    Ok(())
}

/// The tags of `lane`, one `<tag>\t<why>` line each. A column with no value gives no tag. `repos` maps the
/// slug of each known repo path to the repo's name.
fn tags_of(lane: &Lane, repos: &HashMap<String, String>) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut add = |kind: &str, value: &str, column: &str| {
        let value = slug(value);
        if !value.is_empty() {
            lines.push(format!("{kind}-{value}\tlane_runs.{column}"));
        }
    };
    add("seat", lane.seat.as_deref().unwrap_or_default(), "seat");
    add(
        "playbook",
        lane.playbook.as_deref().unwrap_or_default(),
        "playbook",
    );
    add(
        "model",
        &model_family(lane.model.as_deref().unwrap_or_default()),
        "model",
    );
    // A workspace is a path with `/` written as `-`, so where its last folder starts is not known. It gives
    // the repo's name when some lane targets that path, and else its whole slug.
    if let Some(repo) = lane.target_repo.as_deref().and_then(repo_name) {
        add("repo", &repo, "target_repo");
    } else if let Some(repo) = repos.get(&slug(&lane.workspace)) {
        add("repo", repo, "workspace");
    } else {
        add("workspace", &lane.workspace, "workspace");
    }
    let outcome = match lane.outcome.as_deref().unwrap_or_default() {
        "cancelled" | "budget" => "stopped",
        other => other,
    };
    add("outcome", outcome, "outcome");
    if let Some(label) = &lane.bake_label {
        // On one line, because each line of the result is one tag.
        let label = one_line(label);
        for tag in [BAKEOFF_TAG, "bake-off"] {
            lines.push(format!("{tag}\tlane_runs.label starts with Bake: {label}"));
        }
    }
    lines.join("\n")
}

/// The folder name of the repo at `path`. A lane's own worktree (`<lanes root>/<lane>/wt`) names no repo.
pub(super) fn repo_name(path: &str) -> Option<String> {
    let path = Path::new(path);
    let name = path.file_name()?.to_str()?;
    let in_lanes = path
        .ancestors()
        .nth(2)
        .and_then(Path::file_name)
        .is_some_and(|root| root == "lanes");
    (name != "wt" || !in_lanes).then(|| name.to_owned())
}

/// The model's name with no provider, version or date: `claude-haiku` for `claude-haiku-5-5`,
/// `deepseek-flash` for `deepseek/deepseek-v4.1-flash-1017`.
fn model_family(model: &str) -> String {
    let name = model.rsplit('/').next().unwrap_or(model);
    let is_version = |part: &str| {
        let digits = part.strip_prefix('v').unwrap_or(part);
        !digits.is_empty()
            && digits
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
    };
    name.split('-')
        .filter(|part| !is_version(part))
        .collect::<Vec<_>>()
        .join("-")
}

/// `text` in the form of the document tags: lower case, with one `-` between its words.
pub(super) fn slug(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase()
}

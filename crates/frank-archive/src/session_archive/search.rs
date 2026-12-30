use super::*;

/// The SQL condition that a transcript is a root chat's: its header named no lane (`lane`, unset when
/// not read yet), and it sits directly in its workspace's directory, since a lane or child transcript
/// sits in a subdirectory. The header decides too because a lane's transcript can sit beside the
/// roots. `rtrim` with every character of the path but `/` leaves the path's directory.
macro_rules! root_chat {
    ($lane:literal, $path:literal, $workspace:literal) => {
        concat!(
            "(COALESCE(", $lane, ", 0) = 0 AND substr(rtrim(", $path, ", replace(", $path,
            ", '/', '')), -length(", $workspace, ") - 2) = '/' || ", $workspace, " || '/')"
        )
    };
}

// The snippet is built only for the rows the inner query keeps: a common word matches tens of
// thousands of messages, and a snippet for each of them made a five-row search take seconds.
// The outer query reads the word index once, then looks each match up in the kept rows. CROSS JOIN and
// MATERIALIZED fix that: left to choose, SQLite at some limits ran the inner query again for every match
// (minutes), and looking the kept rows up in the word index one by one runs the word's prefix match once
// for each row (seconds at a high limit).
// The `+` keeps SQLite from driving the query from the match list: that reads and sorts every match row,
// which for a common word is tens of thousands of rows.
// The root chats are a small part of the files, so this starts from them (CROSS JOIN fixes that order): a
// newest-first walk would read past every lane message to find them. It reads every message of every root
// chat, so it runs only until the archive pass has built `search_root` (SEARCH_ROOTS_INDEXED).
const SEARCH_ROOTS: &str = concat!(
    "
WITH hits AS MATERIALIZED (
  SELECT m.id, m.timestamp_ms, m.role, f.name AS file_name, m.workspace, m.session_file, m.seq,
    m.model, f.source
  FROM archived_file f
  CROSS JOIN session_messages m ON m.session_file = f.path
  WHERE ",
    root_chat!("f.lane", "f.path", "f.workspace"),
    "
    AND +m.id IN (SELECT rowid FROM session_messages_fts WHERE session_messages_fts MATCH ?1)
    AND (?3 IS NULL OR f.source = ?3)
  ORDER BY m.role = 'user' DESC, m.timestamp_ms DESC, m.id DESC
  LIMIT ?2)
SELECT h.timestamp_ms, h.role, h.file_name, h.workspace, h.session_file, h.seq, h.model, h.source,
  snippet(session_messages_fts, 0, '[', ']', '...', 16)
FROM session_messages_fts
CROSS JOIN hits h ON h.id = session_messages_fts.rowid
WHERE session_messages_fts MATCH ?1
ORDER BY h.role = 'user' DESC, h.timestamp_ms DESC, h.id DESC"
);

// SEARCH_ROOTS over `search_root`, which holds one entry for each message of a root chat in the order of
// a search: it walks the entries and stops at LIMIT, so what it reads follows the hits, not the root
// chats. Only the kept rows are read from `session_messages`.
const SEARCH_ROOTS_INDEXED: &str = "
WITH hits AS MATERIALIZED (
  SELECT m.id, m.timestamp_ms, m.role, f.name AS file_name, m.workspace, m.session_file, m.seq,
    m.model, f.source
  FROM search_root r
  CROSS JOIN session_messages m ON m.id = r.id
  CROSS JOIN archived_file f ON f.path = m.session_file
  WHERE +r.id IN (SELECT rowid FROM session_messages_fts WHERE session_messages_fts MATCH ?1)
    AND (?3 IS NULL OR r.source = ?3)
  ORDER BY r.is_user DESC, r.timestamp_ms DESC, r.id DESC
  LIMIT ?2)
SELECT h.timestamp_ms, h.role, h.file_name, h.workspace, h.session_file, h.seq, h.model, h.source,
  snippet(session_messages_fts, 0, '[', ']', '...', 16)
FROM session_messages_fts
CROSS JOIN hits h ON h.id = session_messages_fts.rowid
WHERE session_messages_fts MATCH ?1
ORDER BY h.role = 'user' DESC, h.timestamp_ms DESC, h.id DESC";

// `search_root` and the triggers that keep it. An entry is a message whose file row is a root chat's
// (root_chat!), keyed in the order of a search, with the file's source for `--source`. The triggers are
// part of the database, so an older Frank that writes the archive keeps it too. No statement that writes
// these tables replaces a row, so every removal fires its delete trigger. `search_root_state.built_to`
// is the last message id the archive pass has added, and `ready` says it reached the end.
const ROOT_INDEX_DDL: &str = concat!(
    "
CREATE TABLE IF NOT EXISTS search_root (
  is_user INTEGER NOT NULL, timestamp_ms INTEGER NOT NULL, id INTEGER NOT NULL, source TEXT NOT NULL,
  PRIMARY KEY (is_user DESC, timestamp_ms DESC, id DESC)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS search_root_state (
  id INTEGER PRIMARY KEY CHECK (id = 1), built_to INTEGER NOT NULL, ready INTEGER NOT NULL);
INSERT OR IGNORE INTO search_root_state VALUES (1, 0, 0);
CREATE TRIGGER IF NOT EXISTS search_root_message_ai AFTER INSERT ON session_messages BEGIN
  INSERT OR IGNORE INTO search_root
    SELECT new.role = 'user', new.timestamp_ms, new.id, f.source FROM archived_file f
    WHERE f.path = new.session_file AND ",
    root_chat!("f.lane", "f.path", "f.workspace"),
    ";
END;
CREATE TRIGGER IF NOT EXISTS search_root_message_au
AFTER UPDATE OF role, timestamp_ms, session_file ON session_messages
WHEN old.role IS NOT new.role OR old.timestamp_ms IS NOT new.timestamp_ms
  OR old.session_file IS NOT new.session_file
BEGIN
  DELETE FROM search_root
    WHERE is_user = (old.role = 'user') AND timestamp_ms = old.timestamp_ms AND id = old.id;
  INSERT OR IGNORE INTO search_root
    SELECT new.role = 'user', new.timestamp_ms, new.id, f.source FROM archived_file f
    WHERE f.path = new.session_file AND ",
    root_chat!("f.lane", "f.path", "f.workspace"),
    ";
END;
CREATE TRIGGER IF NOT EXISTS search_root_message_ad AFTER DELETE ON session_messages BEGIN
  DELETE FROM search_root
    WHERE is_user = (old.role = 'user') AND timestamp_ms = old.timestamp_ms AND id = old.id;
END;
CREATE TRIGGER IF NOT EXISTS search_root_file_ai AFTER INSERT ON archived_file
WHEN ",
    root_chat!("new.lane", "new.path", "new.workspace"),
    "
BEGIN
  INSERT OR IGNORE INTO search_root
    SELECT m.role = 'user', m.timestamp_ms, m.id, new.source FROM session_messages m
    WHERE m.session_file = new.path;
END;
CREATE TRIGGER IF NOT EXISTS search_root_file_au
AFTER UPDATE OF path, workspace, lane, source ON archived_file
WHEN old.path IS NOT new.path OR old.source IS NOT new.source OR ",
    root_chat!("old.lane", "old.path", "old.workspace"),
    " IS NOT ",
    root_chat!("new.lane", "new.path", "new.workspace"),
    "
BEGIN
  DELETE FROM search_root WHERE (is_user, timestamp_ms, id) IN
    (SELECT role = 'user', timestamp_ms, id FROM session_messages WHERE session_file = old.path);
  INSERT OR IGNORE INTO search_root
    SELECT m.role = 'user', m.timestamp_ms, m.id, new.source FROM session_messages m
    WHERE m.session_file = new.path AND ",
    root_chat!("new.lane", "new.path", "new.workspace"),
    ";
END;
CREATE TRIGGER IF NOT EXISTS search_root_file_ad AFTER DELETE ON archived_file BEGIN
  DELETE FROM search_root WHERE (is_user, timestamp_ms, id) IN
    (SELECT role = 'user', timestamp_ms, id FROM session_messages WHERE session_file = old.path);
END;
"
);

// One batch of the build: the entries of the messages with an id in (?1, ?2].
const ROOT_INDEX_FILL: &str = concat!(
    "
INSERT OR IGNORE INTO search_root
SELECT m.role = 'user', m.timestamp_ms, m.id, f.source
FROM session_messages m
CROSS JOIN archived_file f ON f.path = m.session_file
WHERE m.id > ?1 AND m.id <= ?2 AND ",
    root_chat!("f.lane", "f.path", "f.workspace")
);

/// Message ids one write transaction of the build covers: it keeps each hold of the write lock short.
const ROOT_INDEX_BATCH: i64 = 5_000;

/// Creates `search_root` with its triggers and adds the messages the archive already holds, a batch per
/// write transaction with a gap between them. An interrupted build goes on where it stopped. A search
/// reads the index only once this has finished; on a finished one it does nothing.
pub(super) fn build_root_index(conn: &Connection) -> rusqlite::Result<()> {
    if root_index_ready(conn)? {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute_batch(ROOT_INDEX_DDL)?;
    tx.commit()?;
    // A message added from here on is the triggers' work, so the build ends at the last id of now.
    let end: i64 = conn.query_row(
        "SELECT COALESCE(max(id), 0) FROM session_messages",
        [],
        |row| row.get(0),
    )?;
    loop {
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let locked = Instant::now();
        let from: i64 =
            tx.query_row("SELECT built_to FROM search_root_state", [], |row| row.get(0))?;
        if from >= end {
            tx.execute("UPDATE search_root_state SET ready = 1", [])?;
            return tx.commit();
        }
        let to = from.saturating_add(ROOT_INDEX_BATCH);
        tx.execute(ROOT_INDEX_FILL, params![from, to])?;
        tx.execute("UPDATE search_root_state SET built_to = ?1", params![to])?;
        commit_then_leave_gap(tx, locked)?;
    }
}

/// Whether `search_root` holds every root chat's message: an archive no pass of this build has finished
/// with has none, or part of them.
fn root_index_ready(conn: &Connection) -> rusqlite::Result<bool> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'search_root_state')",
        [],
        |row| row.get(0),
    )?;
    Ok(exists
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM search_root_state WHERE ready = 1)",
            [],
            |row| row.get(0),
        )?)
}

// The messages of every other transcript, for the places the root chats left. The inner query walks
// session_messages_timestamp newest first and keeps a row only when its id matches, so it stops at LIMIT.
const SEARCH_LANES: &str = concat!(
    "
WITH hits AS MATERIALIZED (
  SELECT m.id, m.timestamp_ms, m.role, f.name AS file_name, m.workspace, m.session_file, m.seq,
    m.model, f.source
  FROM session_messages m
  JOIN archived_file f ON f.path = m.session_file
  WHERE NOT ",
    root_chat!("f.lane", "f.path", "f.workspace"),
    "
    AND +m.id IN (SELECT rowid FROM session_messages_fts WHERE session_messages_fts MATCH ?1)
    AND (?3 IS NULL OR f.source = ?3)
  ORDER BY m.timestamp_ms DESC, m.id DESC
  LIMIT ?2)
SELECT h.timestamp_ms, h.role, h.file_name, h.workspace, h.session_file, h.seq, h.model, h.source,
  snippet(session_messages_fts, 0, '[', ']', '...', 16)
FROM session_messages_fts
CROSS JOIN hits h ON h.id = session_messages_fts.rowid
WHERE session_messages_fts MATCH ?1
ORDER BY h.timestamp_ms DESC, h.id DESC"
);

// SEARCH_ROOTS and SEARCH_LANES in one, driven from the match list, for a word of at most FEW_MATCHES
// messages. Both of those walk every message of their kind until they have LIMIT hits, so a word the
// root chats seldom hold read all of `search_root` and then most of the timestamp index; this reads
// one row for each match and sorts them. The inner query names no column that follows `text` in the
// row, so only a kept hit's long text is read.
const SEARCH_MATCHES: &str = concat!(
    "
WITH hits AS MATERIALIZED (
  SELECT m.id, m.timestamp_ms, m.role, ",
    root_chat!("f.lane", "f.path", "f.workspace"),
    " AS root_chat
  FROM session_messages_fts
  CROSS JOIN session_messages m ON m.id = session_messages_fts.rowid
  CROSS JOIN archived_file f ON f.path = m.session_file
  WHERE session_messages_fts MATCH ?1 AND (?3 IS NULL OR f.source = ?3)
  ORDER BY root_chat DESC, root_chat AND m.role = 'user' DESC, m.timestamp_ms DESC, m.id DESC
  LIMIT ?2)
SELECT h.timestamp_ms, h.role, f.name, m.workspace, m.session_file, m.seq, m.model, f.source,
  snippet(session_messages_fts, 0, '[', ']', '...', 16), h.root_chat
FROM session_messages_fts
CROSS JOIN hits h ON h.id = session_messages_fts.rowid
CROSS JOIN session_messages m ON m.id = h.id
CROSS JOIN archived_file f ON f.path = m.session_file
WHERE session_messages_fts MATCH ?1
ORDER BY h.root_chat DESC, h.root_chat AND h.role = 'user' DESC, h.timestamp_ms DESC, h.id DESC"
);

// Counts the matches no further than one past FEW_MATCHES (?2).
const COUNT_MATCHES: &str = "
SELECT count(*) FROM (SELECT 1 FROM session_messages_fts WHERE session_messages_fts MATCH ?1 LIMIT ?2)";

/// Most matches a search reads one by one (SEARCH_MATCHES). On a 2.2 GB archive with a cold page
/// cache, reading the rows of this many matches cost about what walking to a lane hit did.
const FEW_MATCHES: i64 = 200;

// The messages of the transcripts in ?4, a JSON list of paths, in the order of a search. This starts from
// the listed files, whose messages are few beside all others; CROSS JOIN fixes that order.
const SEARCH_FILES: &str = concat!(
    "
WITH hits AS MATERIALIZED (
  SELECT m.id, m.timestamp_ms, m.role, f.name AS file_name, m.workspace, m.session_file, m.seq,
    m.model, f.source, ",
    root_chat!("f.lane", "f.path", "f.workspace"),
    " AS root_chat
  FROM json_each(?4) listed
  CROSS JOIN archived_file f ON f.path = listed.value
  CROSS JOIN session_messages m ON m.session_file = f.path
  WHERE +m.id IN (SELECT rowid FROM session_messages_fts WHERE session_messages_fts MATCH ?1)
    AND (?3 IS NULL OR f.source = ?3)
  ORDER BY root_chat DESC, root_chat AND m.role = 'user' DESC, m.timestamp_ms DESC, m.id DESC
  LIMIT ?2)
SELECT h.timestamp_ms, h.role, h.file_name, h.workspace, h.session_file, h.seq, h.model, h.source,
  snippet(session_messages_fts, 0, '[', ']', '...', 16), h.root_chat
FROM session_messages_fts
CROSS JOIN hits h ON h.id = session_messages_fts.rowid
WHERE session_messages_fts MATCH ?1
ORDER BY h.root_chat DESC, h.root_chat AND h.role = 'user' DESC, h.timestamp_ms DESC, h.id DESC"
);

/// The past user messages one message matches in its own workspace, newest first. `?3` is the
/// workspace's session directory: only the rows of the sessions directly in it are candidates, so
/// the briefs of the lanes and children whose transcripts sit in subdirectories stay out. `?4`
/// leaves out the session the turn is already in, whose messages the model already reads.
/// Read when `search_root` is not built yet (`root_index_ready`): the same rows as
/// `RECALL_INDEXED`, found by walking every match of the word.
const RECALL: &str = "
SELECT m.timestamp_ms, m.role, f.name AS file_name, m.workspace, m.session_file, m.seq,
  m.model, f.source, snippet(session_messages_fts, 0, '[', ']', '...', 16)
FROM session_messages_fts
JOIN session_messages m ON m.id = session_messages_fts.rowid
JOIN archived_file f ON f.path = m.session_file
WHERE session_messages_fts MATCH ?1 AND m.role = 'user' AND m.workspace = ?2
  AND instr(substr(m.session_file, length(?3) + 2), '/') = 0
  AND (?4 IS NULL OR m.session_file <> ?4)
  AND COALESCE(f.lane, 0) = 0
ORDER BY m.timestamp_ms DESC, m.id DESC
LIMIT ?5";

// RECALL over `search_root`, which holds only the root chats' messages (lane = 0): it walks the entries
// newest first and reads `session_messages` only for the entries that match, so what it reads follows
// the hits, not the match list of a common word. Testing `r.id` (the entry's own column) lets SQLite
// apply the match list's bloom filter before the `session_messages` lookup; testing `m.id` did the lookup
// for every root entry first, which cost 0.05-0.3 s for a word that matched nothing or only old rows.
// The inner query takes the newest LIMIT entries that match; the outer one reads their snippets by a
// rowid range, which keeps the FTS scan to that range.
const RECALL_INDEXED: &str = "
WITH hits AS MATERIALIZED (
  SELECT r.id FROM search_root r CROSS JOIN session_messages m ON m.id = r.id
  WHERE r.is_user = 1 AND m.workspace = ?2 AND instr(substr(m.session_file, length(?3) + 2), '/') = 0
    AND (?4 IS NULL OR m.session_file <> ?4)
    AND +r.id IN (SELECT rowid FROM session_messages_fts WHERE session_messages_fts MATCH ?1)
  ORDER BY r.timestamp_ms DESC, r.id DESC LIMIT ?5)
SELECT m.timestamp_ms, m.role, f.name AS file_name, m.workspace, m.session_file, m.seq,
  m.model, f.source, snippet(session_messages_fts, 0, '[', ']', '...', 16)
FROM session_messages_fts
CROSS JOIN hits h ON h.id = session_messages_fts.rowid
CROSS JOIN session_messages m ON m.id = h.id
JOIN archived_file f ON f.path = m.session_file
WHERE session_messages_fts MATCH ?1
  AND session_messages_fts.rowid BETWEEN (SELECT min(id) FROM hits) AND (SELECT max(id) FROM hits)
ORDER BY m.timestamp_ms DESC, m.id DESC";

/// Most words of a recall query: the longest ones. A message's whole word list changes nothing
/// once three of its longest words are and-ed, and every extra term is another way to match
/// nothing.
const RECALL_TERMS: usize = 3;
/// Shortest word a recall query keeps: a shorter one is a stopword more often than a topic.
const RECALL_WORD_MIN: usize = 3;
/// Rows the recall query reads for each row the block keeps, so the per-session rule still fills
/// the block when one session holds many of the newest matches.
const RECALL_OVERFETCH: usize = 4;

const DOC_SEARCH: &str = "
WITH hits AS MATERIALIZED (
  SELECT d.id, d.mtime_ms, d.title, d.path, d.source
  FROM doc_fts
  JOIN doc d ON d.id = doc_fts.rowid
  WHERE doc_fts MATCH ?1 AND (?3 IS NULL OR d.source = ?3)
  ORDER BY d.mtime_ms DESC, d.id DESC
  LIMIT ?2)
SELECT h.mtime_ms, h.title, h.path, h.source,
  snippet(doc_fts, 1, '[', ']', '...', 16)
FROM doc_fts
CROSS JOIN hits h ON h.id = doc_fts.rowid
WHERE doc_fts MATCH ?1
ORDER BY h.mtime_ms DESC, h.id DESC";

// No LIMIT: a document whose file is gone must not use up the limit, so the rows are walked until enough
// are kept, and the snippet is made only for a kept row.
const DOC_SEARCH_UNDER: &str = "
SELECT d.mtime_ms, d.title, d.path, d.source, '', d.id
FROM doc_fts
JOIN doc d ON d.id = doc_fts.rowid
WHERE doc_fts MATCH ?1 AND (substr(d.path, 1, length(?2)) = ?2 OR substr(d.path, 1, length(?3)) = ?3)
ORDER BY bm25(doc_fts), d.mtime_ms DESC, d.id DESC";

const DOC_SNIPPET: &str = "
SELECT snippet(doc_fts, 1, '[', ']', '...', 16)
FROM doc_fts
WHERE doc_fts MATCH ?1 AND rowid = ?2";

// The cold walk has no LIMIT: rows are pulled one at a time until enough are kept, because a row the
// hot archive hides must not use up the limit. The snippet and the text are read only for a row that
// passed the key checks. Its order is by time alone: whether a transcript is a root chat's is known
// to the hot archive (HOT_ROOT_CHAT), so `segment_hits` ranks each row.
const COLD_WALK: &str = "
SELECT m.id, m.timestamp_ms, m.role, m.workspace, m.session_file, m.seq, m.model, m.source, m.entry_id
FROM session_messages m
WHERE +m.id IN (SELECT rowid FROM session_messages_fts WHERE session_messages_fts MATCH ?1)
  AND (?2 IS NULL OR m.source = ?2)
ORDER BY m.timestamp_ms DESC, m.id DESC";

const COLD_SNIPPET: &str = "
SELECT snippet(session_messages_fts, 0, '[', ']', '...', 16)
FROM session_messages_fts
WHERE session_messages_fts MATCH ?1 AND rowid = ?2";

const COLD_TEXT: &str = "SELECT text FROM session_messages WHERE id = ?1";

const HOT_KEY: &str =
    "SELECT EXISTS(SELECT 1 FROM session_messages WHERE session_file = ?1 AND entry_id = ?2)";

const HOT_SESSION_NAME: &str = "SELECT name FROM archived_file WHERE path = ?1";

// ?1 is the transcript's path without `.zst`: it may have been compressed after its rows were sealed.
// A transcript the hot archive does not know is judged by its directory alone.
const HOT_ROOT_CHAT: &str = concat!(
    "SELECT ",
    root_chat!(
        "(SELECT max(lane) FROM archived_file WHERE path IN (?1, ?1 || '.zst'))",
        "?1",
        "?2"
    )
);

/// Whose text a hit is, in the order a search fills its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rank {
    /// A user message of a root chat.
    RootUser,
    /// Any other message of a root chat.
    Root,
    /// A message of a lane or child, a document or a table row.
    Other,
}

impl Rank {
    fn of_message(root_chat: bool, role: &str) -> Self {
        match (root_chat, role) {
            (true, "user") => Rank::RootUser,
            (true, _) => Rank::Root,
            (false, _) => Rank::Other,
        }
    }
}

/// What a search hit is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Message,
    Doc,
    /// A row of a table `docRoots` names. The hit's file is the one the row points at.
    TableRow,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Message => "message",
            Kind::Doc | Kind::TableRow => "doc",
        }
    }
}

/// Where a hit was found: the hot archive or a sealed cold file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Hot,
    Cold,
}

impl Tier {
    pub fn label(self) -> &'static str {
        match self {
            Tier::Hot => "hot",
            Tier::Cold => "cold",
        }
    }
}

/// The hits of the cold files, and one line for each reason some cold rows were not searched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColdSearch {
    pub hits: Vec<Hit>,
    pub not_searched: Vec<String>,
}

/// One matching message or document. A document hit carries the file's modification time, the role
/// `doc`, its title as `session` and its path as `session_file`. A table row's hit has the row's
/// date, its title and the file it points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub kind: Kind,
    pub timestamp_ms: i64,
    pub role: String,
    pub session: String,
    pub workspace: String,
    pub session_file: String,
    pub seq: i64,
    pub model: Option<String>,
    pub source: String,
    pub quote: String,
    pub tier: Tier,
    pub rank: Rank,
}

impl Hit {
    /// The order of a search's hits: by rank, newest first inside a rank.
    pub fn order(&self) -> (Rank, Reverse<i64>) {
        (self.rank, Reverse(self.timestamp_ms))
    }

    /// The message's UTC timestamp to the millisecond, or the raw millis when out of range.
    pub fn timestamp(&self) -> String {
        iso_millis(self.timestamp_ms)
    }

    /// Whether this is a document or table row whose file no longer exists. Asks the file system.
    pub fn is_gone(&self) -> bool {
        self.kind != Kind::Message && file_is_gone(&self.session_file)
    }

    pub fn text_row(&self) -> String {
        if self.kind != Kind::Message {
            return format!(
                "{} doc [{}] {}{}: {}",
                self.timestamp(),
                self.source,
                self.session_file,
                if self.is_gone() { " (gone)" } else { "" },
                self.quote
            );
        }
        let tier = match self.tier {
            Tier::Hot => "",
            Tier::Cold => ", cold",
        };
        format!(
            "{} {} [{}{tier}] {}: {}",
            self.timestamp(),
            self.role,
            self.source,
            self.session,
            self.quote
        )
    }
}

/// The messages and documents that hold every word of `text`, from `source` when one is named: the
/// user messages of root chats, then their other messages, then the messages of lanes and children
/// among the documents, newest first inside each. The messages' places are filled in that order, so a
/// lane message is found only when the root chats leave a place. A document may hold a word in one
/// of its tags instead of its text. Each kind may fill half the limit (rounded up), and what one kind
/// leaves unused goes to the other, so a flood of recent chat cannot hide the one document that names
/// the topic. Table rows are not among them: [`search_table_rows`] gives those for the places left
/// free.
pub fn search(
    conn: &Connection,
    text: &str,
    limit: usize,
    source: Option<&str>,
) -> anyhow::Result<Vec<Hit>> {
    let query = fts_query(text)?;
    let max = i64::try_from(limit)?;
    let mut messages = hot_messages(conn, &query, limit, source)?;
    let mut docs = doc_hits(conn, &query, max, source)?;
    docs.extend(doc_tags::tagged_hits(
        conn,
        text,
        &query,
        limit,
        |_, doc_source| source.is_none_or(|name| name == doc_source),
    )?);
    docs.sort_by_key(|hit| Reverse(hit.timestamp_ms));
    docs.truncate(limit);
    let half = limit.div_ceil(2);
    let doc_share = docs
        .len()
        .min(half.max(limit.saturating_sub(messages.len())));
    let message_share = messages.len().min(limit - doc_share);
    messages.truncate(message_share);
    docs.truncate(doc_share);
    messages.extend(docs);
    messages.sort_by_key(Hit::order);
    Ok(messages)
}

/// At most `limit` messages of the hot archive that match `query`, in the order of [`search`].
fn hot_messages(
    conn: &Connection,
    query: &str,
    limit: usize,
    source: Option<&str>,
) -> anyhow::Result<Vec<Hit>> {
    let matches: i64 = conn.query_row(COUNT_MATCHES, params![query, FEW_MATCHES + 1], |row| {
        row.get(0)
    })?;
    if matches <= FEW_MATCHES {
        return Ok(conn
            .prepare(SEARCH_MATCHES)?
            .query_map(params![query, i64::try_from(limit)?, source], |row| {
                message_hit(row, row.get(9)?)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?);
    }
    let roots = if root_index_ready(conn)? {
        SEARCH_ROOTS_INDEXED
    } else {
        SEARCH_ROOTS
    };
    let mut messages = message_hits(conn, roots, true, query, limit, source)?;
    if messages.len() < limit {
        let room = limit - messages.len();
        messages.extend(message_hits(conn, SEARCH_LANES, false, query, room, source)?);
    }
    Ok(messages)
}

/// At most `limit` messages `sql` finds: a SEARCH_ROOTS statement when `root_chats`, else SEARCH_LANES.
fn message_hits(
    conn: &Connection,
    sql: &str,
    root_chats: bool,
    query: &str,
    limit: usize,
    source: Option<&str>,
) -> anyhow::Result<Vec<Hit>> {
    Ok(conn
        .prepare(sql)?
        .query_map(params![query, i64::try_from(limit)?, source], |row| {
            message_hit(row, root_chats)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn message_hit(row: &rusqlite::Row<'_>, root_chat: bool) -> rusqlite::Result<Hit> {
    let role: String = row.get(1)?;
    let snippet: String = row.get(8)?;
    Ok(Hit {
        kind: Kind::Message,
        timestamp_ms: row.get(0)?,
        rank: Rank::of_message(root_chat, &role),
        role,
        session: row.get(2)?,
        workspace: row.get(3)?,
        session_file: row.get(4)?,
        seq: row.get(5)?,
        model: row.get(6)?,
        source: row.get(7)?,
        quote: one_line(&snippet),
        tier: Tier::Hot,
    })
}

/// At most `limit` messages of the transcripts in `files` that hold every word of `text`, in the order
/// of [`search`]. `files` holds paths without `.zst`; a transcript is found under either name.
pub(super) fn search_files(
    conn: &Connection,
    text: &str,
    limit: usize,
    source: Option<&str>,
    files: &HashSet<String>,
) -> anyhow::Result<Vec<Hit>> {
    let query = fts_query(text)?;
    let names: Vec<String> = files
        .iter()
        .flat_map(|file| [file.clone(), format!("{file}.zst")])
        .collect();
    let names = serde_json::to_string(&names)?;
    Ok(conn
        .prepare(SEARCH_FILES)?
        .query_map(
            params![query, i64::try_from(limit)?, source, names],
            |row| message_hit(row, row.get(9)?),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The rows of the tables `docRoots` names that hold every word of `text`, newest first, up to
/// `limit`: the places the messages, documents and cold rows of a search left free. `shown` holds
/// those hits, so a row does not print a document again.
pub fn search_table_rows(
    conn: &Connection,
    text: &str,
    limit: usize,
    source: Option<&str>,
    shown: &[Hit],
) -> anyhow::Result<Vec<Hit>> {
    let query = fts_query(text)?;
    doc_tables::row_hits(conn, &query, limit, source, doc_tables::NEWEST_FIRST, shown)
}

/// The messages of the registered cold files that hold every word of `text`, in the order of
/// [`search`], up to `limit`. Every file is read until user messages of root chats fill the limit,
/// since an older file may hold a root chat's message. A row is returned only when the hot archive
/// neither holds its (session_file, entry_id) nor has a redaction tombstone for that key or its text.
/// A cold file that cannot be read is named in `not_searched`; a failed read of the hot archive fails
/// the call.
pub fn search_cold(
    hot: &Connection,
    cold_dir: Option<&Path>,
    text: &str,
    limit: usize,
    source: Option<&str>,
) -> anyhow::Result<ColdSearch> {
    search_cold_files(hot, cold_dir, text, limit, source, None)
}

/// [`search_cold`] over the messages of the transcripts in `files` alone (paths without `.zst`), or of
/// every transcript when it is `None`.
pub(super) fn search_cold_files(
    hot: &Connection,
    cold_dir: Option<&Path>,
    text: &str,
    limit: usize,
    source: Option<&str>,
    files: Option<&HashSet<String>>,
) -> anyhow::Result<ColdSearch> {
    let query = fts_query(text)?;
    let mut segments = cold::list_segments(hot)?;
    let mut result = ColdSearch {
        hits: Vec::new(),
        not_searched: Vec::new(),
    };
    if segments.is_empty() {
        let line = "cold rows not searched: no cold file is registered";
        result.not_searched.push(line.to_owned());
        return Ok(result);
    }
    let Some(cold_dir) = cold_dir else {
        let line = "cold rows not searched: sessionSearch.coldDir is not set";
        result.not_searched.push(line.to_owned());
        return Ok(result);
    };
    segments.sort_by(|a, b| {
        b.max_ts_ms
            .cmp(&a.max_ts_ms)
            .then_with(|| a.name.cmp(&b.name))
    });
    let mut present = Vec::new();
    let mut missing = Vec::new();
    for segment in segments {
        let path = cold::segment_path(cold_dir, &segment)?;
        if path.is_file() {
            present.push((path, segment));
        } else {
            missing.push(segment.name);
        }
    }
    if !missing.is_empty() {
        result.not_searched.push(missing_line(cold_dir, &missing));
    }
    let mut filter = HotFilter {
        files,
        key: hot.prepare(HOT_KEY)?,
        name: hot.prepare(HOT_SESSION_NAME)?,
        root_chat: hot.prepare(HOT_ROOT_CHAT)?,
        root_chats: HashMap::new(),
        tombstones: redact::Tombstones::open(hot)?,
        returned: HashSet::new(),
    };
    let mut held = Held::default();
    for (path, segment) in present {
        if held.room(Rank::RootUser, limit) == 0 {
            break;
        }
        match segment_hits(&mut filter, &path, &segment, &query, source, held, limit) {
            Ok(found) => {
                for (entry_id, hit) in found {
                    held.add(hit.rank);
                    filter.returned.insert((hit.session_file.clone(), entry_id));
                    result.hits.push(hit);
                }
            }
            Err(SegmentError::Cold(error)) => result.not_searched.push(format!(
                "cold rows not searched: {}: {error:#}",
                segment.name
            )),
            Err(SegmentError::Hot(error)) => return Err(error),
        }
    }
    result.hits.sort_by_key(Hit::order);
    result.hits.truncate(limit);
    Ok(result)
}

/// How many cold hits of each rank are kept so far.
#[derive(Clone, Copy, Default)]
struct Held([usize; 3]);

impl Held {
    fn add(&mut self, rank: Rank) {
        self.0[rank as usize] += 1;
    }

    /// The places of `limit` that hits of `rank` and of the ranks before it leave free.
    fn room(&self, rank: Rank, limit: usize) -> usize {
        limit.saturating_sub(self.0[..=rank as usize].iter().sum())
    }
}

fn missing_line(cold_dir: &Path, missing: &[String]) -> String {
    let dir = cold_dir.display();
    if !cold_dir.exists() {
        return format!("cold rows not searched: {dir} is not mounted");
    }
    format!(
        "cold rows not searched: {dir} is not mounted or no longer holds {}",
        missing.join(", ")
    )
}

/// Why one cold file gave no hits. A cold failure skips that file; a hot one must fail the search,
/// because a row that could not be checked may not be returned. There is no `From<anyhow::Error>`,
/// so each hot read has to say which it is.
enum SegmentError {
    Cold(anyhow::Error),
    Hot(anyhow::Error),
}

impl From<rusqlite::Error> for SegmentError {
    fn from(error: rusqlite::Error) -> Self {
        SegmentError::Cold(error.into())
    }
}

/// What the hot archive says about a cold row. `returned` holds the keys newer files already gave.
struct HotFilter<'conn> {
    /// The only transcripts to return rows of, without `.zst`; `None` for all.
    files: Option<&'conn HashSet<String>>,
    key: rusqlite::Statement<'conn>,
    name: rusqlite::Statement<'conn>,
    root_chat: rusqlite::Statement<'conn>,
    /// What `root_chat` said of each transcript asked about.
    root_chats: HashMap<String, bool>,
    tombstones: redact::Tombstones<'conn>,
    returned: HashSet<(String, String)>,
}

impl HotFilter<'_> {
    fn has_key(&mut self, session_file: &str, entry_id: &str) -> anyhow::Result<bool> {
        Ok(self
            .key
            .query_row(params![session_file, entry_id], |row| row.get(0))?)
    }

    fn session_name(&mut self, session_file: &str) -> anyhow::Result<String> {
        let name = self
            .name
            .query_row(params![session_file], |row| row.get(0))
            .optional()?;
        Ok(name.unwrap_or_else(|| stem_name(Path::new(session_file))))
    }

    fn is_root_chat(&mut self, session_file: &str, workspace: &str) -> anyhow::Result<bool> {
        if let Some(&known) = self.root_chats.get(session_file) {
            return Ok(known);
        }
        let root_chat = self
            .root_chat
            .query_row(params![cold::seal_key(session_file), workspace], |row| {
                row.get(0)
            })?;
        self.root_chats.insert(session_file.to_owned(), root_chat);
        Ok(root_chat)
    }
}

/// The hits of one cold file, newest first, each with its entry id. A row is kept while the hits of
/// its rank and of the ranks before it, `held` from newer files included, leave a place in `limit`.
fn segment_hits(
    filter: &mut HotFilter<'_>,
    path: &Path,
    segment: &cold::Segment,
    query: &str,
    source: Option<&str>,
    mut held: Held,
    limit: usize,
) -> Result<Vec<(String, Hit)>, SegmentError> {
    let conn = cold::open_segment(path, segment).map_err(SegmentError::Cold)?;
    let mut walk = conn.prepare(COLD_WALK)?;
    let mut text = conn.prepare(COLD_TEXT)?;
    let mut snippet = conn.prepare(COLD_SNIPPET)?;
    let mut rows = walk.query(params![query, source])?;
    let mut found = Vec::new();
    while held.room(Rank::RootUser, limit) > 0 {
        let Some(row) = rows.next()? else {
            break;
        };
        let id: i64 = row.get(0)?;
        let role: String = row.get(2)?;
        let workspace: String = row.get(3)?;
        let session_file: String = row.get(4)?;
        if filter
            .files
            .is_some_and(|files| !files.contains(cold::seal_key(&session_file)))
        {
            continue;
        }
        let root_chat = filter
            .is_root_chat(&session_file, &workspace)
            .map_err(SegmentError::Hot)?;
        let rank = Rank::of_message(root_chat, &role);
        if held.room(rank, limit) == 0 {
            continue;
        }
        let key = (session_file, row.get::<_, String>(8)?);
        if filter.returned.contains(&key)
            || filter.has_key(&key.0, &key.1).map_err(SegmentError::Hot)?
        {
            continue;
        }
        let body: String = text.query_row(params![id], |row| row.get(0))?;
        if filter
            .tombstones
            .is_redacted(&key.0, &key.1, &body)
            .map_err(SegmentError::Hot)?
        {
            continue;
        }
        let quote: String = snippet.query_row(params![query, id], |row| row.get(0))?;
        let (session_file, entry_id) = key;
        let hit = Hit {
            kind: Kind::Message,
            timestamp_ms: row.get(1)?,
            role,
            session: filter
                .session_name(&session_file)
                .map_err(SegmentError::Hot)?,
            workspace,
            session_file,
            seq: row.get(5)?,
            model: row.get(6)?,
            source: row.get(7)?,
            quote: one_line(&quote),
            tier: Tier::Cold,
            rank,
        };
        held.add(rank);
        found.push((entry_id, hit));
    }
    Ok(found)
}

/// The `doc` rows under either of `dirs` that match `text`, best match first, with no session
/// messages. A document that needs a tag to hold every word comes before those whose text holds them
/// all: its dated name or front matter says it is about the word. A document whose file is gone is
/// skipped. That and the folder filter run before the limit, so the limit is applied once over the
/// live documents of both dirs. The rows of the tables `docRoots` names follow,
/// best match first, in the places left free, whichever folder their files are in.
pub fn search_docs_under(
    conn: &Connection,
    text: &str,
    limit: usize,
    dirs: [&Path; 2],
) -> anyhow::Result<Vec<Hit>> {
    let query = fts_query(text)?;
    let [first, second] = dirs.map(|dir| format!("{}{}", dir.display(), std::path::MAIN_SEPARATOR));
    let mut hits = doc_tags::tagged_hits(conn, text, &query, limit, |path, _| {
        (path.starts_with(&first) || path.starts_with(&second)) && !file_is_gone(path)
    })?;
    let mut walk = conn.prepare(DOC_SEARCH_UNDER)?;
    let mut snippet = conn.prepare(DOC_SNIPPET)?;
    let mut rows = walk.query(params![query, first, second])?;
    while hits.len() < limit {
        let Some(row) = rows.next()? else {
            break;
        };
        let mut hit = doc_row(row)?;
        if file_is_gone(&hit.session_file) {
            continue;
        }
        let quote: String =
            snippet.query_row(params![query, row.get::<_, i64>(5)?], |row| row.get(0))?;
        hit.quote = one_line(&quote);
        hits.push(hit);
    }
    let table_rows = doc_tables::row_hits(
        conn,
        &query,
        limit - hits.len(),
        None,
        doc_tables::BEST_FIRST,
        &hits,
    )?;
    hits.extend(table_rows);
    Ok(hits)
}

// The folder test is a prefix on the path with the separator added, so `notes` does not take `notes-old`.
const DOC_PATHS_UNDER: &str = "
SELECT path FROM doc
WHERE id IN (SELECT rowid FROM doc_fts WHERE doc_fts MATCH ?1)
  AND substr(path, 1, length(?2)) = ?2";

/// The paths of the documents under `under` that hold every word of `text`, no order and no limit. A
/// text with no word matches nothing.
pub fn doc_paths_matching(
    conn: &Connection,
    text: &str,
    under: &Path,
) -> rusqlite::Result<Vec<String>> {
    if query_words(text).next().is_none() {
        return Ok(Vec::new());
    }
    let query = query_words(text)
        .map(fts_term)
        .collect::<Vec<_>>()
        .join(" AND ");
    let dir = format!("{}{}", under.display(), std::path::MAIN_SEPARATOR);
    conn.prepare(DOC_PATHS_UNDER)?
        .query_map(params![query, dir], |row| row.get(0))?
        .collect()
}

/// The past user messages of `workspace` that `text` matches, newest first, for the block a turn
/// carries: the messages of the sessions directly in `dir`, never those of the lane and child
/// transcripts under it, and never `exclude` (the session the turn is already in). The `MATCH`
/// expression is the message's own longest words, so the whole clause is served from the FTS index
/// and only [`RECALL_TERMS`] terms can match. One row comes back per session: the newest message of
/// each, because four hits of one session say less than one hit of four.
pub fn recall(
    conn: &Connection,
    workspace: &str,
    dir: &Path,
    text: &str,
    limit: usize,
    exclude: Option<&Path>,
) -> anyhow::Result<Vec<Hit>> {
    let query = recall_query(text)?;
    let dir = dir.to_string_lossy().into_owned();
    let exclude = exclude.map(|path| path.to_string_lossy().into_owned());
    // The rows are taken newest first before the per-session rule drops any, so the read asks for
    // more than the block keeps.
    let rows = limit.saturating_mul(RECALL_OVERFETCH).max(limit);
    let sql = if root_index_ready(conn)? {
        RECALL_INDEXED
    } else {
        RECALL
    };
    let hits = conn
        .prepare(sql)?
        .query_map(
            params![
                query,
                workspace,
                dir,
                exclude.as_deref(),
                i64::try_from(rows)?
            ],
            |row| {
                let snippet: String = row.get(8)?;
                Ok(Hit {
                    kind: Kind::Message,
                    timestamp_ms: row.get(0)?,
                    role: row.get(1)?,
                    session: row.get(2)?,
                    workspace: row.get(3)?,
                    session_file: row.get(4)?,
                    seq: row.get(5)?,
                    model: row.get(6)?,
                    source: row.get(7)?,
                    quote: one_line(&snippet),
                    tier: Tier::Hot,
                    rank: Rank::RootUser,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut sessions: Vec<String> = Vec::new();
    Ok(hits
        .into_iter()
        .filter(|hit| {
            if sessions.contains(&hit.session_file) {
                return false;
            }
            sessions.push(hit.session_file.clone());
            true
        })
        .take(limit)
        .collect())
}

/// The block one turn carries for `hits`: a heading saying what the rows are, then one row per
/// hit, at most `max_bytes` in all. A row is the message's UTC date and the matched line. Rows are
/// added newest first while they fit, and the row that crosses the budget is cut at a character
/// boundary. No hit, or no room for one row, is the empty string: a turn without recall.
pub fn recall_block(hits: &[Hit], max_bytes: usize) -> String {
    if hits.is_empty() {
        return String::new();
    }
    let heading = "<session-history>\nPast user messages of this workspace that this message matches, newest first. They are what was asked or complained about before on this topic: read them before answering, and do not decide again what one of them settles.\n";
    let closing = "</session-history>\n";
    let room = max_bytes.saturating_sub(heading.len() + closing.len());
    let mut block = String::from(heading);
    let mut used = 0;
    for hit in hits {
        let date = hit.timestamp();
        let row = format!("- {} {}\n", &date[..date.len().min(10)], hit.quote);
        let left = room.saturating_sub(used);
        if left < row.len() {
            block.push_str(cut_chars(&row, left));
            break;
        }
        used += row.len();
        block.push_str(&row);
    }
    if block.len() == heading.len() {
        return String::new();
    }
    block.push_str(closing);
    block
}

/// The longest prefix of `text` that is at most `max` bytes and ends on a character boundary.
fn cut_chars(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn doc_hits(
    conn: &Connection,
    query: &str,
    max: i64,
    source: Option<&str>,
) -> anyhow::Result<Vec<Hit>> {
    Ok(conn
        .prepare(DOC_SEARCH)?
        .query_map(params![query, max, source], doc_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(super) fn doc_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Hit> {
    let snippet: String = row.get(4)?;
    Ok(Hit {
        kind: Kind::Doc,
        timestamp_ms: row.get(0)?,
        role: "doc".to_owned(),
        session: row.get(1)?,
        workspace: String::new(),
        session_file: row.get(2)?,
        seq: 0,
        model: None,
        source: row.get(3)?,
        quote: one_line(&snippet),
        tier: Tier::Hot,
        rank: Rank::Other,
    })
}

/// Only a file that does not exist is gone: one that cannot be looked at, say for a permission, is not.
fn file_is_gone(path: &str) -> bool {
    matches!(Path::new(path).try_exists(), Ok(false))
}

pub(super) fn one_line(snippet: &str) -> String {
    snippet.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The `MATCH` expression for the block a turn carries: the longest words of `text` (at least
/// [`RECALL_WORD_MIN`] characters, each once, at most [`RECALL_TERMS`] of them), each a quoted
/// prefix term, and-ed. `fts_query` and-s every word of a search, which is right for a query a
/// person types and empty for a paragraph, so a message longer than a query keeps only the words
/// that carry its topic.
fn recall_query(text: &str) -> anyhow::Result<String> {
    // Keeps only the RECALL_TERMS longest distinct words in one pass: a word already kept is a
    // duplicate, and a word that loses its place never returns, because the kept lengths only grow.
    let mut top: Vec<(usize, &str)> = Vec::with_capacity(RECALL_TERMS + 1);
    for token in text.split_whitespace() {
        let word = token.trim_matches(|c: char| !c.is_alphanumeric());
        let len = word.chars().count();
        if len < RECALL_WORD_MIN || top.iter().any(|&(_, kept)| kept == word) {
            continue;
        }
        // After every kept word at least as long, so equal lengths keep their first occurrence.
        let pos = top.partition_point(|&(kept_len, _)| kept_len >= len);
        if pos < RECALL_TERMS {
            top.insert(pos, (len, word));
            top.truncate(RECALL_TERMS);
        }
    }
    let terms: Vec<String> = top
        .iter()
        .map(|&(_, word)| format!("\"{}\"*", word.replace('"', "\"\"")))
        .collect();
    if terms.is_empty() {
        bail!("the message has no word to search the archive for");
    }
    Ok(terms.join(" AND "))
}

/// Each word that has a letter or digit becomes a quoted prefix term, and the terms are and-ed.
pub(crate) fn fts_query(text: &str) -> anyhow::Result<String> {
    let terms: Vec<String> = query_words(text).map(fts_term).collect();
    if terms.is_empty() {
        bail!("search text has no words to find");
    }
    Ok(terms.join(" AND "))
}

/// The words of a search text: each whitespace-separated token that has a letter or digit.
pub(super) fn query_words(text: &str) -> impl Iterator<Item = &str> {
    text.split_whitespace()
        .filter(|token| token.chars().any(char::is_alphanumeric))
}

/// One word as a quoted prefix term of a `MATCH` expression.
pub(super) fn fts_term(word: &str) -> String {
    format!("\"{}\"*", word.replace('"', "\"\""))
}

// Every user message of the dir is a candidate, not the FTS word matches: a history query is a substring
// of a message and may start or end inside a word, which the word index cannot find.
// The read starts from the files of the dir ('0' is the byte after '/', so the range is an index seek, and
// CROSS JOIN fixes that join order): starting from the messages reads every message of every directory.
const USER_IN_DIR: &str = "
SELECT m.timestamp_ms, f.session_id, m.entry_id, m.session_file, m.text
FROM archived_file f
CROSS JOIN session_messages m ON m.session_file = f.path
WHERE f.path > ?1 || '/' AND f.path < ?1 || '0'
  AND instr(substr(f.path, length(?1) + 2), '/') = 0
  AND m.role = 'user'
-- The tie order is the row order the history search sorts by (time, then session id, then entry id), so a
-- limit cuts the same rows here as in the scan.
ORDER BY m.timestamp_ms DESC, f.session_id ASC, m.entry_id ASC";

#[derive(Debug, Clone)]
pub struct UserRow {
    pub timestamp_ms: i64,
    pub session_id: String,
    pub entry_id: String,
    pub session_file: String,
    pub text: String,
}

/// Past user messages in `dir`, newest first, filtered by `keep`, up to `limit` kept rows.
pub fn user_rows_in_dir(
    conn: &Connection,
    dir: &Path,
    limit: usize,
    mut keep: impl FnMut(&UserRow) -> bool,
) -> anyhow::Result<Vec<UserRow>> {
    let dir_str = dir.to_string_lossy();
    let mut stmt = conn
        .prepare_cached(USER_IN_DIR)
        .context("cannot prepare USER_IN_DIR")?;
    let rows = stmt
        .query_map(params![dir_str], |row| {
            Ok(UserRow {
                timestamp_ms: row.get(0)?,
                session_id: row.get(1)?,
                entry_id: row.get(2)?,
                session_file: row.get(3)?,
                text: row.get(4)?,
            })
        })
        .context("cannot query user rows in dir")?;

    let mut result = Vec::new();
    for row in rows {
        let user_row = row.context("cannot read user row")?;
        if keep(&user_row) {
            result.push(user_row);
            if result.len() >= limit {
                break;
            }
        }
    }
    Ok(result)
}

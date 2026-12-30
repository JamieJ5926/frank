//! `frank sessions tags`: the tags of the archive with their counts, and what carries one tag. Also
//! `frank sessions search --tag`: a search of only the sessions that carry the tags.
//!
//! Only reads the `tag` table, which `doc_tags`, `lane_tags` and `bakeoff` fill. A row names its owner by table and
//! id; [`owner_kind`] holds the one place that turns a table into a name a person reads.

use rusqlite::types::Value as SqlValue;
use serde_json::{Value, json};

use super::search::{ColdSearch, one_line, search_cold_files, search_files};
use super::*;

const NO_TAGS: &str = "no tags yet; `frank sessions archive` fills them";

/// The answer to `frank sessions tags`.
pub enum TagReport {
    /// Every tag per owner table, most used first.
    Counts(Listing<TagCount>),
    /// What carries `tag`. `any_tags` is false when the archive holds no tag at all.
    Owners {
        tag: String,
        any_tags: bool,
        listing: Listing<TagOwner>,
    },
}

/// The rows a limit let through, and how many it cut.
pub struct Listing<T> {
    pub rows: Vec<T>,
    pub left_out: usize,
}

pub struct TagCount {
    pub tag: String,
    pub owner_table: String,
    pub count: i64,
}

pub struct TagOwner {
    pub owner_table: String,
    /// `tag.owner_id` as stored: a number, or text for a writer that keys its owners by name.
    pub owner_id: Value,
    /// `None` when the owner table is unknown here or no longer holds the row.
    pub name: Option<String>,
    pub why: Option<String>,
}

/// Counts every tag, or lists the owners of `tag`, at most `limit` rows (0: all of them).
pub fn tag_report(conn: &Connection, tag: Option<&str>, limit: usize) -> anyhow::Result<TagReport> {
    // The archive is opened read-only, so one last written by an older build may have no `tag` table.
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'tag')",
        [],
        |row| row.get(0),
    )?;
    let any_tags =
        has_table && conn.query_row("SELECT EXISTS(SELECT 1 FROM tag)", [], |row| row.get(0))?;
    if !any_tags {
        return Ok(TagReport::empty(tag));
    }
    // SQLite reads a negative LIMIT as no limit.
    let bound = if limit == 0 {
        -1
    } else {
        i64::try_from(limit).unwrap_or(i64::MAX)
    };
    Ok(match tag {
        None => TagReport::Counts(counts(conn, bound)?),
        Some(tag) => TagReport::Owners {
            tag: tag.to_owned(),
            any_tags: true,
            listing: owners(conn, tag, bound)?,
        },
    })
}

fn counts(conn: &Connection, bound: i64) -> anyhow::Result<Listing<TagCount>> {
    let mut statement = conn.prepare(
        "SELECT tag, owner_table, COUNT(*) AS uses, COUNT(*) OVER () FROM tag \
         GROUP BY tag, owner_table ORDER BY uses DESC, tag, owner_table LIMIT ?1",
    )?;
    let mut rows = statement.query([bound])?;
    let mut listed = Vec::new();
    let mut total = 0;
    while let Some(row) = rows.next()? {
        total = row.get(3)?;
        listed.push(TagCount {
            tag: row.get(0)?,
            owner_table: row.get(1)?,
            count: row.get(2)?,
        });
    }
    Ok(Listing::new(listed, total))
}

fn owners(conn: &Connection, tag: &str, bound: i64) -> anyhow::Result<Listing<TagOwner>> {
    let mut statement = conn.prepare(
        "SELECT owner_table, owner_id, why, COUNT(*) OVER () FROM tag WHERE tag = ?1 \
         ORDER BY owner_table, owner_id LIMIT ?2",
    )?;
    let mut rows = statement.query(params![tag, bound])?;
    let mut listed = Vec::new();
    let mut total = 0;
    while let Some(row) = rows.next()? {
        total = row.get(3)?;
        let owner_table: String = row.get(0)?;
        let id: SqlValue = row.get(1)?;
        let name = match owner_kind(&owner_table) {
            Some(kind) => (kind.name)(conn, &id)?,
            None => None,
        };
        listed.push(TagOwner {
            owner_table,
            owner_id: sql_value(ValueRef::from(&id)),
            name,
            why: row.get(2)?,
        });
    }
    Ok(Listing::new(listed, total))
}

/// What `frank sessions search --tag` looks for.
pub struct TaggedRequest<'a> {
    pub text: &'a str,
    /// Tags a root chat or lane must all carry, each named exactly.
    pub tags: &'a [String],
    pub limit: usize,
    pub source: Option<&'a str>,
    /// Whether to read the registered cold files too.
    pub cold: bool,
    pub cold_dir: Option<&'a Path>,
}

/// The hits of `frank sessions search --tag`, not yet merged.
#[derive(Default)]
pub struct TaggedSearch {
    pub hot: Vec<Hit>,
    pub cold: Vec<Hit>,
    /// Why some cold rows were not searched.
    pub not_searched: Vec<String>,
    /// Why no session was searched, when none carries the tags.
    pub no_session: Option<String>,
}

/// The messages that hold every word of the text, from the sessions that carry every tag: at most
/// `limit` hot and `limit` cold ones, each list in the order of [`search`]. Documents and table rows
/// are no session, so none is among them.
pub fn tagged_search(
    conn: &Connection,
    request: &TaggedRequest<'_>,
) -> anyhow::Result<TaggedSearch> {
    let &TaggedRequest {
        text,
        tags,
        limit,
        source,
        cold,
        cold_dir,
    } = request;
    let files = match tagged_files(conn, tags)? {
        Ok(files) => files,
        Err(why) => return Ok(TaggedSearch::nothing(why)),
    };
    let mut found = TaggedSearch {
        hot: search_files(conn, text, limit, source, &files)?,
        ..TaggedSearch::default()
    };
    if cold {
        let ColdSearch { hits, not_searched } =
            search_cold_files(conn, cold_dir, text, limit, source, Some(&files))?;
        found.cold = hits;
        found.not_searched = not_searched;
    }
    Ok(found)
}

/// The transcripts, without `.zst`, of the root chats and lanes that carry every one of `tags`, or the
/// line that says why there is none.
fn tagged_files(
    conn: &Connection,
    tags: &[String],
) -> anyhow::Result<Result<HashSet<String>, String>> {
    // The archive is opened read-only, so one last written by an older build may lack these tables.
    let has_tables: bool = conn.query_row(
        "SELECT COUNT(*) = 3 FROM sqlite_master \
         WHERE type = 'table' AND name IN ('tag', 'lane_tagged', 'root_tagged')",
        [],
        |row| row.get(0),
    )?;
    if !has_tables {
        return Ok(Err(NO_TAGS.to_owned()));
    }
    let mut missing = Vec::new();
    let mut known = conn.prepare(
        "SELECT EXISTS(SELECT 1 FROM tag WHERE owner_table IN ('lane_tagged', 'root_tagged') AND tag = ?1)",
    )?;
    let tags: BTreeSet<&str> = tags.iter().map(String::as_str).collect();
    for &tag in &tags {
        if !known.query_row([tag], |row| row.get::<_, bool>(0))? {
            missing.push(tag);
        }
    }
    if !missing.is_empty() {
        return Ok(Err(format!(
            "no session carries the tag {}; `frank sessions tags` lists the tags",
            missing.join(" or ")
        )));
    }
    // An owner has a tag once, so the number of its rows is the number of the tags it carries.
    let mut statement = conn.prepare(
        "WITH owner AS MATERIALIZED (
           SELECT owner_table, owner_id FROM tag
           WHERE owner_table IN ('lane_tagged', 'root_tagged')
             AND tag IN (SELECT value FROM json_each(?1))
           GROUP BY owner_table, owner_id HAVING COUNT(*) = ?2)
         SELECT l.transcript FROM owner o JOIN lane_tagged t ON t.id = o.owner_id
           JOIN lane_runs l ON l.lane = t.lane
         WHERE o.owner_table = 'lane_tagged' AND l.transcript <> ''
         UNION ALL
         SELECT f.path FROM owner o JOIN root_tagged t ON t.id = o.owner_id
           JOIN archived_file f ON f.session_id = t.session AND COALESCE(f.lane, 0) = 0
         WHERE o.owner_table = 'root_tagged'",
    )?;
    let files = statement
        .query_map(
            params![serde_json::to_string(&tags)?, i64::try_from(tags.len())?],
            |row| Ok(cold::seal_key(row.get_ref(0)?.as_str()?).to_owned()),
        )?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    if files.is_empty() {
        let tags = tags.into_iter().collect::<Vec<_>>().join(" and ");
        return Ok(Err(format!("no archived session carries {tags}")));
    }
    Ok(Ok(files))
}

impl TaggedSearch {
    /// The answer of an archive that does not exist yet.
    pub fn empty() -> Self {
        Self::nothing(NO_TAGS.to_owned())
    }

    fn nothing(why: String) -> Self {
        Self {
            no_session: Some(why),
            ..Self::default()
        }
    }
}

/// How the owners of one `tag.owner_table` are shown.
struct OwnerKind {
    label: &'static str,
    /// The name of the owner with this `tag.owner_id`, `None` when its row is gone.
    name: fn(&Connection, &SqlValue) -> rusqlite::Result<Option<String>>,
}

/// The kind of each owner table a tag writer uses. A new writer adds its table here and one name
/// function below; until then its rows show the table and the id.
fn owner_kind(owner_table: &str) -> Option<OwnerKind> {
    Some(match owner_table {
        "doc" => OwnerKind {
            label: "document",
            name: document_name,
        },
        "bakeoff_result" => OwnerKind {
            label: "bake-off row",
            name: bakeoff_name,
        },
        "lane_tagged" => OwnerKind {
            label: "lane",
            name: lane_name,
        },
        "root_tagged" => OwnerKind {
            label: "root chat",
            name: root_name,
        },
        _ => return None,
    })
}

fn document_name(conn: &Connection, id: &SqlValue) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT path FROM doc WHERE id = ?1")?
        .query_row([id], |row| row.get(0))
        .optional()
}

/// By `rowid`, which a table an older build wrote has too: it had no `id` yet.
fn bakeoff_name(conn: &Connection, id: &SqlValue) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached(
        "SELECT source_file || ' row ' || row_index FROM bakeoff_result WHERE rowid = ?1",
    )?
    .query_row([id], |row| row.get(0))
    .optional()
}

fn lane_name(conn: &Connection, id: &SqlValue) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT lane FROM lane_tagged WHERE id = ?1")?
        .query_row([id], |row| row.get(0))
        .optional()
}

/// The session id, then the chat's title. A chat with no title is archived under its file's name, which
/// holds the id already.
fn root_name(conn: &Connection, id: &SqlValue) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached(
        "SELECT r.session, f.name FROM root_tagged r LEFT JOIN archived_file f ON f.session_id = r.session \
         WHERE r.id = ?1 ORDER BY f.path DESC LIMIT 1",
    )?
    .query_row([id], |row| {
        let session: String = row.get(0)?;
        let title: Option<String> = row.get(1)?;
        Ok(match title.filter(|title| !title.contains(&session)) {
            Some(title) => format!("{session} {}", one_line(&title)),
            None => session,
        })
    })
    .optional()
}

/// The label of a known owner table, else the table's own name.
fn kind_label(owner_table: &str) -> &str {
    owner_kind(owner_table).map_or(owner_table, |kind| kind.label)
}

impl<T> Listing<T> {
    fn new(rows: Vec<T>, total: i64) -> Self {
        let left_out = usize::try_from(total)
            .unwrap_or_default()
            .saturating_sub(rows.len());
        Self { rows, left_out }
    }

    fn cut_line(&self) -> Option<String> {
        (self.left_out > 0).then(|| {
            format!(
                "{} more not shown; raise --limit (0 prints all)",
                self.left_out
            )
        })
    }
}

impl TagCount {
    fn line(&self) -> String {
        format!(
            "{}  {}  {}",
            self.tag,
            kind_label(&self.owner_table),
            self.count
        )
    }
}

impl TagOwner {
    fn line(&self) -> String {
        let mut line = match (&self.name, &self.owner_id) {
            (Some(name), _) => format!("{}  {name}", kind_label(&self.owner_table)),
            (None, Value::String(id)) => format!("{} {id}", self.owner_table),
            (None, id) => format!("{} {id}", self.owner_table),
        };
        if let Some(why) = &self.why {
            line.push_str("  ");
            line.push_str(&one_line(why));
        }
        line
    }
}

impl TagReport {
    /// The report of an archive that holds no tag, or that does not exist yet.
    pub fn empty(tag: Option<&str>) -> Self {
        match tag {
            None => Self::Counts(Listing::new(Vec::new(), 0)),
            Some(tag) => Self::Owners {
                tag: tag.to_owned(),
                any_tags: false,
                listing: Listing::new(Vec::new(), 0),
            },
        }
    }

    /// One line per row, then how many rows the limit cut.
    pub fn text(&self) -> String {
        let (mut lines, cut): (Vec<String>, _) = match self {
            Self::Counts(listing) => (
                listing.rows.iter().map(TagCount::line).collect(),
                listing.cut_line(),
            ),
            Self::Owners { listing, .. } => (
                listing.rows.iter().map(TagOwner::line).collect(),
                listing.cut_line(),
            ),
        };
        if lines.is_empty() {
            return match self {
                Self::Owners {
                    tag,
                    any_tags: true,
                    ..
                } => format!("nothing carries the tag {tag}; `frank sessions tags` lists the tags"),
                _ => NO_TAGS.to_owned(),
            };
        }
        lines.extend(cut);
        lines.join("\n")
    }

    pub fn json(&self) -> Value {
        match self {
            Self::Counts(listing) => {
                let tags: Vec<Value> = listing
                    .rows
                    .iter()
                    .map(|row| {
                        json!({
                            "tag": row.tag,
                            "kind": kind_label(&row.owner_table),
                            "owner_table": row.owner_table,
                            "count": row.count,
                        })
                    })
                    .collect();
                json!({"tags": tags, "left_out": listing.left_out})
            }
            Self::Owners { tag, listing, .. } => {
                let owners: Vec<Value> = listing
                    .rows
                    .iter()
                    .map(|row| {
                        json!({
                            "kind": kind_label(&row.owner_table),
                            "owner_table": row.owner_table,
                            "owner_id": row.owner_id,
                            "owner": row.name,
                            "why": row.why,
                        })
                    })
                    .collect();
                json!({"tag": tag, "owners": owners, "left_out": listing.left_out})
            }
        }
    }
}

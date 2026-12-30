//! The tags of the archived documents: what a document is about, beyond its own words.
//!
//! A tag is the `<topic>` of a `<YYYY-MM-DD>-<topic>` folder or file name in the document's path, or a
//! `topic` or `tags` value of its front matter. It is stored as a slug (`cache-stalls`) in the `tag`
//! table under `owner_table` `doc`, beside the rows `bakeoff` writes there. Tags are derived from the
//! stored `doc` rows, not from the files, so a document archived before this module existed gets them too.

use super::search::{doc_row, fts_term, one_line, query_words};
use super::*;

/// The revision of the rules in `tags_of`. A document whose `doc_tagged` row is older is tagged again.
const TAG_REVISION: i64 = 1;
/// Documents tagged in one transaction, so the first pass over a large archive never holds the write
/// lock for all of it.
const TAG_BATCH: usize = 200;

/// The `why` of a tag from the path, and of one from the front matter. A document's tags are replaced by
/// these two values, so a `doc` tag another writer owns is left alone.
const FROM_PATH: &str = "dated name in doc.path";
const FROM_FRONT_MATTER: &str = "front matter of doc.text";

/// Replaces the tags of every document that is new or whose text changed since it was last tagged. The
/// `doc_tagged_au` trigger drops a document's `doc_tagged` row when its text is written, whichever
/// build writes it, so a pass with no such document only reads.
pub(super) fn refresh(conn: &Connection) -> anyhow::Result<()> {
    let pending: Vec<i64> = conn
        .prepare(
            "SELECT d.id FROM doc d LEFT JOIN doc_tagged t ON t.doc_id = d.id \
             WHERE t.revision IS NOT ?1",
        )?
        .query_map([TAG_REVISION], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for batch in pending.chunks(TAG_BATCH) {
        // The text is read under the write lock, so the tags stored are those of the text stored.
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let locked = Instant::now();
        {
            let mut read = tx.prepare_cached("SELECT path, text FROM doc WHERE id = ?1")?;
            let mut clear = tx.prepare_cached(
                "DELETE FROM tag WHERE owner_table = 'doc' AND owner_id = ?1 AND why IN (?2, ?3)",
            )?;
            let mut insert = tx.prepare_cached(
                "INSERT OR IGNORE INTO tag (owner_table, owner_id, tag, why) VALUES ('doc', ?1, ?2, ?3)",
            )?;
            let mut mark = tx.prepare_cached(
                "INSERT OR REPLACE INTO doc_tagged (doc_id, revision) VALUES (?1, ?2)",
            )?;
            for id in batch {
                let tags = read
                    .query_row([id], |row| {
                        Ok(tags_of(
                            row.get_ref(0)?.as_str()?,
                            row.get_ref(1)?.as_str()?,
                        ))
                    })
                    .optional()?;
                clear.execute(params![id, FROM_PATH, FROM_FRONT_MATTER])?;
                let Some(tags) = tags else {
                    continue;
                };
                for (tag, why) in tags {
                    insert.execute(params![id, tag, why])?;
                }
                mark.execute(params![id, TAG_REVISION])?;
            }
        }
        commit_then_leave_gap(tx, locked)?;
    }
    Ok(())
}

/// The documents `text` finds only with the help of a tag, newest first, up to `limit`: each word is in
/// the document's text or in one of its tags, and at least one word is in a tag alone. A document whose
/// text holds every word is left to the text search, whose `MATCH` expression is `query`. `keep` takes a
/// document's path and source; it is asked newest first and only until `limit` documents are kept.
pub(super) fn tagged_hits(
    conn: &Connection,
    text: &str,
    query: &str,
    limit: usize,
    keep: impl Fn(&str, &str) -> bool,
) -> anyhow::Result<Vec<Hit>> {
    // A search opens the archive read-only, so one last written by an older build may have no `tag` table.
    let has_tags: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'tag')",
        [],
        |row| row.get(0),
    )?;
    if !has_tags {
        return Ok(Vec::new());
    }
    let terms: Vec<String> = query_words(text).map(fts_term).collect();
    let slugs: Vec<String> = query_words(text).map(slug).collect();
    let mut candidates: HashMap<i64, Candidacy> = HashMap::new();
    {
        let mut statement =
            conn.prepare("SELECT owner_id, tag FROM tag WHERE owner_table = 'doc'")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let tag = row.get_ref(1)?.as_str()?;
            for (index, word) in slugs.iter().enumerate() {
                if tag_has(tag, word) {
                    candidates
                        .entry(row.get(0)?)
                        .or_insert_with(|| Candidacy {
                            found: vec![false; slugs.len()],
                            tag: tag.to_owned(),
                        })
                        .found[index] = true;
                }
            }
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut matching = conn.prepare("SELECT rowid FROM doc_fts WHERE doc_fts MATCH ?1")?;
    let mut rows = matching.query([query])?;
    while let Some(row) = rows.next()? {
        candidates.remove(&row.get::<_, i64>(0)?);
    }
    drop(rows);
    for (index, term) in terms.iter().enumerate() {
        if candidates.values().all(|candidacy| candidacy.found[index]) {
            continue;
        }
        let mut rows = matching.query([term])?;
        while let Some(row) = rows.next()? {
            if let Some(candidacy) = candidates.get_mut(&row.get::<_, i64>(0)?) {
                candidacy.found[index] = true;
            }
        }
        drop(rows);
        candidates.retain(|_, candidacy| candidacy.found[index]);
    }

    let mut document =
        conn.prepare("SELECT mtime_ms, title, path, source, '' FROM doc WHERE id = ?1")?;
    let mut found = Vec::new();
    for (id, candidacy) in candidates {
        let Some(hit) = document.query_row([id], doc_row).optional()? else {
            continue;
        };
        found.push((id, candidacy.tag, hit));
    }
    found.sort_by_key(|(id, _, hit)| Reverse((hit.timestamp_ms, *id)));
    // The quote shows the words the text does hold; a document found by its tags alone shows the tag.
    let any_term = terms.join(" OR ");
    let mut snippet = conn.prepare(
        "SELECT snippet(doc_fts, 1, '[', ']', '...', 16) FROM doc_fts \
         WHERE doc_fts MATCH ?1 AND rowid = ?2",
    )?;
    let kept = found
        .into_iter()
        .filter(|(_, _, hit)| keep(&hit.session_file, &hit.source))
        .take(limit);
    let mut hits = Vec::new();
    for (id, tag, mut hit) in kept {
        let quote: Option<String> = snippet
            .query_row(params![any_term, id], |row| row.get(0))
            .optional()?;
        hit.quote = match quote {
            Some(quote) => one_line(&quote),
            None => format!("{}, tagged [{tag}]", hit.session),
        };
        hits.push(hit);
    }
    Ok(hits)
}

/// A document with a tag that holds a query word: which words were found in it so far, and that tag.
struct Candidacy {
    found: Vec<bool>,
    tag: String,
}

/// Whether the slug `word` starts at a word of the slug `tag`, the prefix match the text index makes:
/// `lat` and `walrus-lat` are in `walrus-latency`, `rus` is not.
fn tag_has(tag: &str, word: &str) -> bool {
    tag.split_inclusive('-')
        .scan(0, |at, part| {
            let start = *at;
            *at += part.len();
            Some(start)
        })
        .any(|start| tag[start..].starts_with(word))
}

/// Each tag of the document at `path` holding `text`, with its `why`. Two sources may give one tag; the
/// first is the one stored.
fn tags_of(path: &str, text: &str) -> Vec<(String, &'static str)> {
    let path = Path::new(path);
    let folders = path.parent().into_iter().flat_map(Path::iter);
    let mut tags: Vec<(String, &'static str)> = folders
        .chain(path.file_stem())
        .filter_map(|name| dated_topic(name.to_str()?))
        .map(|topic| (slug(topic), FROM_PATH))
        .collect();
    tags.extend(
        front_matter_tags(text)
            .into_iter()
            .map(|tag| (tag, FROM_FRONT_MATTER)),
    );
    tags.retain(|(tag, _)| !tag.is_empty());
    tags
}

/// The `<topic>` of a `<YYYY-MM-DD>-<topic>` name.
fn dated_topic(name: &str) -> Option<&str> {
    let (date, topic) = name.split_at_checked("YYYY-MM-DD".len())?;
    let dated = date.bytes().enumerate().all(|(at, byte)| match at {
        4 | 7 => byte == b'-',
        _ => byte.is_ascii_digit(),
    });
    if dated { topic.strip_prefix('-') } else { None }
}

/// The slugs of the front matter's `topic` and of each item of its `tags`, which may be a list on one
/// line, a list of `- item` lines or plain words between commas. Slugging drops the quotes and brackets,
/// so no YAML parser is needed. Text with no closed front matter gives none.
fn front_matter_tags(text: &str) -> Vec<String> {
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return Vec::new();
    }
    let mut key = "";
    let mut tags = Vec::new();
    for line in lines {
        if line.trim_end() == "---" {
            return tags;
        }
        // An indented line or a list item carries on the value of the key above it.
        let value = if line.starts_with([' ', '\t', '-']) {
            line
        } else if let Some((name, value)) = line.split_once(':') {
            key = name.trim_end();
            value
        } else {
            continue;
        };
        match key {
            "topic" => tags.push(slug(value)),
            "tags" => tags.extend(value.split(',').map(slug)),
            _ => {}
        }
    }
    Vec::new()
}

/// `text` in lower case with each run of characters that are not letters or digits as one `-`, and none
/// at either end. The bake-off tags have this form too.
fn slug(text: &str) -> String {
    let mut slug = String::with_capacity(text.len());
    for part in text.split(|c: char| !c.is_alphanumeric()) {
        if part.is_empty() {
            continue;
        }
        if !slug.is_empty() {
            slug.push('-');
        }
        slug.extend(part.chars().flat_map(char::to_lowercase));
    }
    slug
}

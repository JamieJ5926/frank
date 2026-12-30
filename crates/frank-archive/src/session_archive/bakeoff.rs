use frank_panel_wire::project::NOTES_DIRS;
use super::*;
use super::checkpoint::{complete_len, tsv_header_line};
use std::io::{Read, Seek, SeekFrom};

/// The file under the agent dir that lists the bake-off and model-comparison TSVs
/// `archive_bakeoff_results` reads, relative to the vault root.
const BAKEOFF_FILES: &str = "config/bakeoff-files.toml";

/// The `files` list of `<agent dir>/config/bakeoff-files.toml`, in file order. `None` when the file is
/// absent. An unreadable or malformed file is an error naming it.
fn bakeoff_files(agent_dir: &Path) -> anyhow::Result<Option<Vec<String>>> {
    #[derive(serde::Deserialize)]
    struct BakeoffFiles {
        files: Vec<String>,
    }
    let path = agent_dir.join(BAKEOFF_FILES);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(anyhow::Error::from(error).context(format!("reading {}", path.display())));
        }
    };
    let parsed: BakeoffFiles =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(parsed.files))
}

/// One row per data line of a bake-off TSV under the `vault=` root; `payload` is its cells keyed by the header's
/// names. `id` is declared because `tag.owner_id` holds it, and `VACUUM` may change an implicit rowid.
pub(super) const DDL: &str = "
CREATE TABLE IF NOT EXISTS bakeoff_result (
  id INTEGER PRIMARY KEY,
  source_file TEXT NOT NULL, row_index INTEGER NOT NULL, tag TEXT NOT NULL, payload TEXT NOT NULL,
  UNIQUE (source_file, row_index, tag));
";

/// Drops `comparison_result` when it exists and holds no row. Nothing in the archive writes it: the bake-off
/// rows are in `bakeoff_result`. A table with rows is left alone. The emptiness check runs first with no write
/// lock, so an archive without an empty table takes none; the drop repeats the check inside an `Immediate`
/// transaction, so a row written in between is kept.
pub(super) fn drop_empty_comparison_result(conn: &Connection) -> rusqlite::Result<()> {
    if !comparison_result_is_empty(conn)? {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if comparison_result_is_empty(&tx)? {
        tx.execute_batch("DROP TABLE comparison_result")?;
    }
    tx.commit()
}

/// Whether `comparison_result` exists and holds no row. An absent table is not empty, so there is nothing to drop.
fn comparison_result_is_empty(conn: &Connection) -> rusqlite::Result<bool> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'comparison_result')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(false);
    }
    let has_row: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM comparison_result)",
        [],
        |row| row.get(0),
    )?;
    Ok(!has_row)
}

/// Rebuilds a `bakeoff_result` that has no `id`, with each row's rowid as its `id`, so its tags still name it.
/// The caller holds the write transaction. The table is made anew and not renamed, because SQLite refuses a
/// rename while any view in the archive names a missing table.
pub(super) fn declare_ids(tx: &Connection) -> rusqlite::Result<()> {
    tx.execute_batch(&format!(
        "CREATE TEMP TABLE bakeoff_copy AS
           SELECT rowid AS id, source_file, row_index, tag, payload FROM bakeoff_result;
         DROP TABLE bakeoff_result;
         {DDL}
         INSERT INTO bakeoff_result (id, source_file, row_index, tag, payload)
           SELECT id, source_file, row_index, tag, payload FROM temp.bakeoff_copy;
         DROP TABLE temp.bakeoff_copy;"
    ))
}

/// The `tag` every `bakeoff_result` row and every bake-off lane carries.
pub(super) const BAKEOFF_TAG: &str = "model-comparison";

/// The SQL `LIKE` pattern a `lane_runs.label` matches when the lane is a bake-off run. A NULL label does not match.
pub const BAKE_LABEL_PATTERN: &str = "Bake:%";

/// The bake-off vault root when no `vault=PATH` names one: the first `NOTES_DIRS` folder directly under the
/// program checkout that is a directory. `None` when the checkout is unknown or holds none of them.
pub(crate) fn default_vault(checkout: Option<&Path>) -> Option<PathBuf> {
    let checkout = checkout?;
    NOTES_DIRS.iter().map(|name| checkout.join(name)).find(|dir| dir.is_dir())
}

/// Copies the bake-off TSVs under `vault_root` into `bakeoff_result`. A row is one data line: the
/// header (line 1) is skipped, `row_index` is the line's 1-based data line number, and `payload` maps
/// each header name to the line's cell. Each run reads a file whole, so an edit anywhere in it is seen:
/// a row whose payload changed is replaced in place (same `id`), and rows past the file's last data
/// line are deleted with their tag rows. A missing file is a warning in `report` and holds nothing; a
/// file that fails is a warning too, and the next file still imports.
/// Returns the rows added (new or changed) and the rows removed.
pub(crate) fn archive_bakeoff_results(
    conn: &Connection,
    agent_dir: &Path,
    vault_root: &Path,
    report: &mut Report,
) -> (usize, usize) {
    let files = match bakeoff_files(agent_dir) {
        Ok(Some(files)) => files,
        Ok(None) => return (0, 0),
        Err(error) => {
            report.warnings.push(format!("bakeoff files: {error:#}"));
            return (0, 0);
        }
    };
    let mut added = 0;
    let mut removed = 0;
    for rel in &files {
        let file = vault_root.join(rel);
        match archive_bakeoff_file(conn, &file, rel) {
            Ok(Some((rows, gone))) => {
                added += rows;
                removed += gone;
            }
            Ok(None) => report.warnings.push(format!("bakeoff {rel}: missing, skipped")),
            Err(error) => report.warnings.push(format!("bakeoff {}: {error:#}", file.display())),
        }
    }
    (added, removed)
}

/// One bake-off file, read whole, in one `Immediate` transaction. Returns `(added, removed)`; `None`
/// when the file does not exist.
fn archive_bakeoff_file(conn: &Connection, file: &Path, rel: &str) -> anyhow::Result<Option<(usize, usize)>> {
    let mut handle = match fs::File::open(file) {
        Ok(handle) => handle,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let size = handle.metadata()?.len();
    // A file with no non-blank line has no header and no data lines, so every row it held is removed.
    let header = tsv_header_line(&mut handle, size)?.unwrap_or_default();
    let names: Vec<&str> = header.split('\t').map(str::trim).collect();
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // Data line numbers count from 1 over the non-blank data lines, and the file is always read from the top.
    let mut row_index: i64 = 0;
    handle.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    handle.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let complete = complete_len(&text);
    let mut added = 0;
    // The header is the first non-blank line and is not a data row.
    let mut header_pending = true;
    for segment in text[..complete].split_inclusive('\n') {
        let line = segment.trim_end_matches(['\n', '\r']);
        if line.trim().is_empty() {
            continue;
        }
        if header_pending {
            header_pending = false;
            continue;
        }
        row_index += 1;
        let payload: serde_json::Map<String, serde_json::Value> = names
            .iter()
            .zip(line.split('\t').map(str::trim))
            .map(|(name, cell)| ((*name).to_owned(), serde_json::Value::String(cell.to_owned())))
            .collect();
        added += tx.execute(
            "INSERT INTO bakeoff_result (source_file, row_index, tag, payload) VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(source_file, row_index, tag) DO UPDATE SET payload = excluded.payload \
             WHERE bakeoff_result.payload IS NOT excluded.payload",
            params![rel, row_index, BAKEOFF_TAG, serde_json::Value::Object(payload).to_string()],
        )?;
    }
    tx.execute(
        "DELETE FROM tag WHERE owner_table = 'bakeoff_result' AND owner_id IN \
         (SELECT id FROM bakeoff_result WHERE source_file = ?1 AND row_index > ?2)",
        params![rel, row_index],
    )?;
    let removed = tx.execute(
        "DELETE FROM bakeoff_result WHERE source_file = ?1 AND row_index > ?2",
        params![rel, row_index],
    )?;
    tx.commit()?;
    Ok(Some((added, removed)))
}

/// Tags the rows that make up the model comparison: every `bakeoff_result` row and every bake-off doc
/// (its `path` names `bake-off`, `bakeoff` or `model-comparison`). The lanes whose label matches
/// [`BAKE_LABEL_PATTERN`] get theirs from `lane_tags`. Runs in one `Immediate` transaction; a failure
/// is a warning in `report`. `INSERT OR IGNORE` on the (`owner_table`, `owner_id`, `tag`) key means a
/// rerun over the same rows adds 0.
pub(crate) fn archive_model_comparison_tags(conn: &Connection, report: &mut Report) {
    if let Err(error) = tag_model_comparisons(conn) {
        report.warnings.push(format!("model-comparison tags: {error:#}"));
    }
}

fn tag_model_comparisons(conn: &Connection) -> anyhow::Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT OR IGNORE INTO tag (owner_table, owner_id, tag, why) \
         SELECT 'bakeoff_result', id, ?1, 'bakeoff_result.source_file is ' || source_file FROM bakeoff_result",
        params![BAKEOFF_TAG],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO tag (owner_table, owner_id, tag, why) \
         SELECT 'doc', id, ?1, 'doc is a bake-off doc' FROM doc \
         WHERE path LIKE '%bake-off%' OR path LIKE '%bakeoff%' OR path LIKE '%model-comparison%'",
        params![BAKEOFF_TAG],
    )?;
    tx.commit()?;
    Ok(())
}

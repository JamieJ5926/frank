//! Imports the orchestration store into the session archive: what each unit is, how it was judged,
//! what its build cost, which landing carries it. The store's TSVs, the build log beside the
//! archive and the repo's `land/*` tags stay the source of truth; these tables are diffed by
//! primary key from them on every archive pass - only new or changed rows are written - so they
//! never drift and an edited TSV row shows on the next import.
//! What each agent spent is the metrics index's `spend` view, which `read` takes from the metrics
//! connection.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context as _;
use rusqlite::{Connection, Transaction, TransactionBehavior};

use super::program_diff;

/// Where an import reads from. `store` holds the program's TSVs and is optional: without it only
/// the landings, which come from `repo`'s tags, are filled.
#[derive(Debug, Clone)]
pub struct Sources {
    pub store: Option<PathBuf>,
    pub repo: PathBuf,
}

impl Sources {
    /// The sources `program.store` and `program.repo` name, each taken as it is when absolute and
    /// resolved against `cwd` otherwise. An unset `repo` is `cwd`.
    pub fn from_settings(
        program: &frank_settings::program::ProgramSettings,
        cwd: &Path,
    ) -> anyhow::Result<Self> {
        let resolve = |text: Option<&str>| -> anyhow::Result<Option<PathBuf>> {
            match text.map(str::trim).filter(|text| !text.is_empty()) {
                Some(text) => Ok(Some(frank_fs::path_utils::resolve_to_cwd(text, cwd)?)),
                None => Ok(None),
            }
        };
        Ok(Self {
            store: resolve(program.store.as_deref())?,
            repo: resolve(program.repo.as_deref())?.unwrap_or_else(|| cwd.to_path_buf()),
        })
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub units: usize,
    pub verdicts: usize,
    pub landings: usize,
    /// One line per source that could not be read. An import with a warning still writes the
    /// sources it could read.
    pub warnings: Vec<String>,
}

/// Diffs the program tables from `sources` by primary key inside one transaction, so a reader
/// never sees half a program. Only new or changed rows are written and rows absent from the
/// source are deleted; a read error leaves that source's vec empty, so (as with the old full
/// rewrite) the diff empties that table.
pub fn import(conn: &Connection, sources: &Sources) -> anyhow::Result<ImportReport> {
    let mut report = ImportReport::default();
    let mut units = Vec::new();
    if let Some(store) = &sources.store {
        match read_units(store) {
            Ok(rows) => units = rows,
            Err(error) => report.warnings.push(format!("{error:#}")),
        }
    }
    let verdicts = match &sources.store {
        Some(store) if !units.is_empty() => match read_verdicts(store, &units) {
            Ok(rows) => rows,
            Err(error) => {
                report.warnings.push(format!("{error:#}"));
                Vec::new()
            }
        },
        _ => Vec::new(),
    };
    let landings = match read_landings(&sources.repo, &units) {
        Ok(rows) => rows,
        Err(error) => {
            report.warnings.push(format!("{error:#}"));
            Vec::new()
        }
    };

    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    program_diff::diff_program_tables(&tx, &units, &verdicts, &landings)?;
    tx.commit()?;
    report.units = units.len();
    report.verdicts = verdicts.len();
    report.landings = landings.len();
    Ok(report)
}

/// The program store's `units.tsv`, one row per unit: its id, the stack (track) it belongs to, its
/// state, and the commit it landed as. A repeated id keeps its last row in file order, since rows
/// are appended and the later one is the newer state.
fn read_units(store: &Path) -> anyhow::Result<Vec<UnitRecord>> {
    let path = store.join("units.tsv");
    let text = read_tsv_text(&path)?;
    let table = parse_tsv(&text, &path)?;
    // Each id keeps its last row in file order. The map borrows the rows, so an overwritten row
    // never builds owned strings.
    let by_id: BTreeMap<&str, &[&str]> = table
        .rows
        .iter()
        .filter_map(|row| Some((table.cell(row, "id")?, row.as_slice())))
        .collect();
    Ok(by_id
        .into_iter()
        .map(|(id, row)| UnitRecord {
            id: id.to_owned(),
            stack: table.cell(row, "track").unwrap_or_default().to_owned(),
            state: table.cell(row, "state").unwrap_or_default().to_owned(),
            sha: table.cell(row, "sha").map(short_sha),
            pr: table.cell(row, "pr").map(str::to_owned),
            branch: table.cell(row, "branch").map(str::to_owned),
        })
        .collect())
}

/// The store's `ledger.tsv`, one row per verdict a verifier filed: it names a pull request number
/// and the commit it judged, so the unit is the one whose recorded `sha` matches.
fn read_verdicts(store: &Path, units: &[UnitRecord]) -> anyhow::Result<Vec<VerdictRecord>> {
    let path = store.join("ledger.tsv");
    let text = read_tsv_text(&path)?;
    let table = parse_tsv(&text, &path)?;
    let by_sha: BTreeMap<&str, &str> = units
        .iter()
        .filter_map(|unit| Some((unit.sha.as_deref()?, unit.id.as_str())))
        .collect();
    // One row per (unit, sha, ts): a repeated key keeps its last row in file order. Only the rows
    // that survive become records.
    let mut by_key: BTreeMap<(&str, &str, &str), &[&str]> = BTreeMap::new();
    for row in &table.rows {
        let Some(sha) = table.cell(row, "sha").map(short_sha_ref) else {
            continue;
        };
        let Some(&unit) = by_sha.get(sha) else {
            continue;
        };
        let ts = table.cell(row, "ts").unwrap_or_default();
        by_key.insert((unit, sha, ts), row.as_slice());
    }
    Ok(by_key
        .into_iter()
        .map(|((unit, sha, _), row)| {
            let reason = table.cell(row, "verdict").unwrap_or_default();
            VerdictRecord {
                unit: unit.to_owned(),
                pass: verdict_pass(reason),
                reason: reason.to_owned(),
                verifier: table.cell(row, "verifier").map(str::to_owned),
                ts: table.cell(row, "ts").unwrap_or_default().to_owned(),
                sha: sha.to_owned(),
            }
        })
        .collect())
}

/// What a ledger verdict says about the unit, by the vocabulary the ledger uses: a verdict ending
/// in `verified` passed and one ending in `failed` failed. Anything else is unknown.
fn verdict_pass(reason: &str) -> Option<i64> {
    if reason.ends_with("verified") {
        Some(1)
    } else if reason.ends_with("failed") {
        Some(0)
    } else {
        None
    }
}

/// The build log `tools/build-slot.sh` appends to `builds.tsv` in the data dir, one row per hold.
/// The holder is the unit, the build class the profile, the held seconds the seconds and the
/// growth in kilobytes the bytes (kept in bytes). A repeated (unit, profile, ts) keeps its last row
/// in file order. A data dir with no such file has no build rows, which is not an error.
pub(crate) fn read_builds(data: &Path) -> anyhow::Result<Vec<BuildRecord>> {
    let path = data.join("builds.tsv");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = read_tsv_text(&path)?;
    let table = parse_tsv(&text, &path)?;
    let by_key: BTreeMap<(&str, &str, &str), BuildRecord> = table
        .rows
        .iter()
        .filter_map(|row| {
            // A second header line (two first holds writing one at once) is not a hold.
            if table.cell(row, "holder") == Some("holder") {
                return None;
            }
            let unit = table.cell(row, "holder")?;
            let profile = table.cell(row, "class").unwrap_or_default();
            let ts = table.cell(row, "ts").unwrap_or_default();
            let record = BuildRecord {
                unit: unit.to_owned(),
                profile: profile.to_owned(),
                ts: ts.to_owned(),
                seconds: table.cell(row, "held_s").and_then(|text| text.parse().ok()),
                bytes: table
                    .cell(row, "growth_kb")
                    .and_then(|text| text.parse::<i64>().ok())
                    .map(|kb| kb * 1024),
                wait_seconds: table.cell(row, "wait_s").and_then(|text| text.parse().ok()),
                exit: table.cell(row, "exit").and_then(|text| text.parse().ok()),
                branch: table.cell(row, "branch").map(str::to_owned),
                machine: table.cell(row, "machine").map(str::to_owned),
            };
            Some(((unit, profile, ts), record))
        })
        .collect();
    Ok(by_key.into_values().collect())
}

/// The repo's `land/<name>` tags: the commit each one points at, its date, and the units it
/// carries, which are the units whose recorded `sha` is that commit plus the unit the tag names.
fn read_landings(repo: &Path, units: &[UnitRecord]) -> anyhow::Result<Vec<LandingRecord>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "for-each-ref",
            "--format=%(refname:short)%09%(objectname:short)%09%(creatordate:short)",
            "refs/tags/land/",
        ])
        .output()
        .with_context(|| format!("listing land tags in {}", repo.display()))?;
    if !output.status.success() {
        anyhow::bail!(
            "git for-each-ref in {} exited with {}",
            repo.display(),
            output.status
        );
    }
    let mut by_sha: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for unit in units {
        if let Some(sha) = unit.sha.as_deref() {
            by_sha.entry(sha).or_default().push(unit.id.as_str());
        }
    }
    let ids: HashSet<&str> = units.iter().map(|unit| unit.id.as_str()).collect();
    let text = String::from_utf8(output.stdout).context("land tag list is not UTF-8")?;
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut fields = line.split('\t');
        let (Some(tag), Some(sha)) = (fields.next(), fields.next()) else {
            continue;
        };
        if tag.is_empty() || sha.is_empty() {
            continue;
        }
        let sha = short_sha(sha);
        let mut carried: Vec<String> = by_sha
            .get(sha.as_str())
            .map(|ids| ids.iter().map(|id| (*id).to_owned()).collect())
            .unwrap_or_default();
        if let Some(named) = tag.strip_prefix("land/")
            && ids.contains(&named)
            && !carried.iter().any(|id| id == named)
        {
            carried.push(named.to_owned());
        }
        rows.push(LandingRecord {
            tag: tag.to_owned(),
            sha,
            ts: fields.next().map(str::to_owned),
            units: carried,
        });
    }
    Ok(rows)
}

/// A tab-separated file with a header line. A blank line and a line of the wrong width are skipped,
/// so a half-written row never fails the import.
pub(crate) struct Tsv<'a> {
    pub(crate) header: Vec<&'a str>,
    pub(crate) rows: Vec<Vec<&'a str>>,
}

impl<'a> Tsv<'a> {
    /// The trimmed cell of `row` under the column `name`, or `None` when the header has no such
    /// column or the cell is empty.
    pub(crate) fn cell(&self, row: &[&'a str], name: &str) -> Option<&'a str> {
        let column = self.header.iter().position(|key| *key == name)?;
        row.get(column)
            .copied()
            .map(str::trim)
            .filter(|cell| !cell.is_empty())
    }
}

fn read_tsv_text(path: &Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

/// Splits `text` into cells that borrow from it. A blank line and a line of the wrong width are
/// skipped, so a half-written row never fails the import.
pub(crate) fn parse_tsv<'a>(text: &'a str, path: &Path) -> anyhow::Result<Tsv<'a>> {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let header: Vec<&str> = lines
        .next()
        .with_context(|| format!("{} holds no header line", path.display()))?
        .split('\t')
        .map(str::trim)
        .collect();
    let rows = lines
        .map(|line| line.split('\t').map(str::trim).collect::<Vec<&str>>())
        .filter(|row| row.len() == header.len())
        .collect();
    Ok(Tsv { header, rows })
}

/// The first seven characters of a commit id, the width the store records and the tags carry.
fn short_sha_ref(sha: &str) -> &str {
    sha.char_indices()
        .nth(7)
        .map_or(sha, |(end, _)| &sha[..end])
}

fn short_sha(sha: &str) -> String {
    short_sha_ref(sha).to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnitRecord {
    pub(crate) id: String,
    pub(crate) stack: String,
    pub(crate) state: String,
    pub(crate) sha: Option<String>,
    pub(crate) pr: Option<String>,
    pub(crate) branch: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerdictRecord {
    pub(crate) unit: String,
    pub(crate) sha: String,
    pub(crate) ts: String,
    pub(crate) pass: Option<i64>,
    pub(crate) reason: String,
    pub(crate) verifier: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BuildRecord {
    pub(crate) unit: String,
    pub(crate) profile: String,
    pub(crate) ts: String,
    pub(crate) seconds: Option<f64>,
    pub(crate) bytes: Option<i64>,
    pub(crate) wait_seconds: Option<f64>,
    pub(crate) exit: Option<i64>,
    pub(crate) branch: Option<String>,
    pub(crate) machine: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LandingRecord {
    pub(crate) tag: String,
    pub(crate) sha: String,
    pub(crate) ts: Option<String>,
    pub(crate) units: Vec<String>,
}

/// One unit as `frank usage --units` prints it: the store's row, the newest verdict the ledger
/// holds for it, and what its builds summed to.
#[derive(Debug, Clone, PartialEq)]
pub struct UnitRow {
    pub id: String,
    pub stack: String,
    pub state: String,
    pub sha: Option<String>,
    pub pr: Option<String>,
    pub verdict: Option<String>,
    pub builds: i64,
    pub seconds: Option<f64>,
}

/// Every unit in the index, in id order.
pub fn units(conn: &Connection) -> anyhow::Result<Vec<UnitRow>> {
    let mut statement = conn.prepare_cached(
        "SELECT u.id, u.stack, u.state, u.sha, u.pr,
           (SELECT reason FROM verdict v WHERE v.unit = u.id ORDER BY v.ts DESC LIMIT 1),
           (SELECT COUNT(*) FROM build b WHERE b.unit = u.id),
           (SELECT SUM(b.seconds) FROM build b WHERE b.unit = u.id)
         FROM unit u ORDER BY u.id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(UnitRow {
            id: row.get(0)?,
            stack: row.get(1)?,
            state: row.get(2)?,
            sha: row.get(3)?,
            pr: row.get(4)?,
            verdict: row.get(5)?,
            builds: row.get(6)?,
            seconds: row.get(7)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// One build as `frank usage --builds` prints it.
#[derive(Debug, Clone, PartialEq)]
pub struct BuildRow {
    pub unit: String,
    pub profile: String,
    pub ts: String,
    pub seconds: Option<f64>,
    pub bytes: Option<i64>,
}

/// Every build in the index, in unit and time order.
pub fn builds(conn: &Connection) -> anyhow::Result<Vec<BuildRow>> {
    let mut statement = conn
        .prepare_cached("SELECT unit, profile, ts, seconds, bytes FROM build ORDER BY unit, ts")?;
    let rows = statement.query_map([], |row| {
        Ok(BuildRow {
            unit: row.get(0)?,
            profile: row.get(1)?,
            ts: row.get(2)?,
            seconds: row.get(3)?,
            bytes: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// One landing as `frank usage --landings` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandingRow {
    pub tag: String,
    pub sha: String,
    pub ts: Option<String>,
    pub units: Vec<String>,
}

/// Every landing in the index, in tag order.
pub fn landings(conn: &Connection) -> anyhow::Result<Vec<LandingRow>> {
    let mut statement =
        conn.prepare_cached("SELECT tag, sha, ts, units FROM landing ORDER BY tag")?;
    let rows = statement.query_map([], |row| {
        Ok(LandingRow {
            tag: row.get(0)?,
            sha: row.get(1)?,
            ts: row.get(2)?,
            units: row
                .get::<_, String>(3)?
                .split(',')
                .filter(|unit| !unit.is_empty())
                .map(str::to_owned)
                .collect(),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// What the lane rows of the call data add up to: how many calls, how many tokens, what they cost
/// and how many lanes they came from. A cost total is `None` only when no call reported one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpendTotals {
    pub calls: i64,
    pub tokens: Option<i64>,
    pub cost_nano: Option<i64>,
    /// Calls whose cost the provider did not report, so `cost_nano` is short of those.
    pub unknown_cost: i64,
    pub lanes: i64,
}

/// The `spend` view as one row. A store with no call row comes back as `None`.
pub fn spend(conn: &Connection) -> anyhow::Result<Option<SpendTotals>> {
    let (calls, tokens, cost_nano, unknown_cost, lanes): (
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        i64,
    ) = conn.query_row(
        "SELECT SUM(calls), SUM(tokens), SUM(cost_nano), SUM(unknown_cost), COUNT(*) FROM spend",
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?;
    Ok(calls.filter(|calls| *calls > 0).map(|calls| SpendTotals {
        calls,
        tokens,
        cost_nano,
        unknown_cost: unknown_cost.unwrap_or(0),
        lanes,
    }))
}

/// The program tables and the spend, as the views read them.
#[derive(Debug, Default)]
pub struct ProgramIndex {
    pub units: Vec<UnitRow>,
    pub builds: Vec<BuildRow>,
    pub landings: Vec<LandingRow>,
    pub spend: Option<SpendTotals>,
}

/// Reads the program rows from the archive, which `archive` imports, and the spend from the metrics
/// index. The views print what this returns.
pub fn read(archive: &Connection, metrics: &Connection) -> anyhow::Result<ProgramIndex> {
    Ok(ProgramIndex {
        units: units(archive)?,
        builds: builds(archive)?,
        landings: landings(archive)?,
        spend: spend(metrics)?,
    })
}

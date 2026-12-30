//! The `cold_files` row of `frank doctor`: whether every registered cold file of the session archive
//! is there and whole. Each run checks a file's size, SQLite header and opening. The sha256 of the
//! whole file is read again when the last result is a week old or the file's size or time changed;
//! results are kept in `data/cold-checks.tsv`. It writes nothing else.
//!
//! A bad file fails the row. An unregistered one is only named: no row is lost with it, and it can
//! belong to another archive that uses the same folder.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use chrono::Utc;
use frank_archive::backup::sha256_file;
use frank_archive::session_archive::cold::{self, Segment};
use frank_archive::session_archive::{archive_path, open_read_only_at};
use frank_fmt::truncate::format_size;
use frank_fs::durable_write::durable_write;
use frank_runtime::runtime::setup::Setup;
use frank_settings::session_search::SessionSearchSettings;

use crate::doctor::Check;

const NAME: &str = "cold_files";
const HEADER: &str = "checked_ms\tbytes\tmtime_ns\tsha256\tpath";
/// How long a matching sha256 result of an unchanged file is trusted.
const FULL_CHECK_MS: i64 = 7 * 86_400_000;
/// A run starts no further sha256 once it has spent this long on them; the rest wait for the next run.
const FULL_CHECK_BUDGET_MS: u128 = 2_000;

/// Reads the same settings layer as `frank sessions cold`.
pub(crate) fn check(setup: &Setup) -> Check {
    let search = setup.loaded.settings.get::<SessionSearchSettings>();
    judge(&setup.agent_dir, search).unwrap_or_else(|error| {
        Check::fail(
            NAME,
            format!("cold files not checked: {error:#}"),
            "make the session archive and sessionSearch.coldDir readable",
        )
    })
}

/// One sha256 of a whole file, and the size and time the file had then.
struct FullCheck {
    checked_ms: i64,
    bytes: u64,
    mtime_ns: i64,
    sha256: String,
}

/// A registered file that passed the quick check.
struct Present<'a> {
    segment: &'a Segment,
    path: PathBuf,
    bytes: u64,
    mtime_ns: i64,
}

impl Present<'_> {
    /// The last result, unless the file changed after it.
    fn last<'c>(&self, results: &'c HashMap<PathBuf, FullCheck>) -> Option<&'c FullCheck> {
        results
            .get(&self.path)
            .filter(|last| last.bytes == self.bytes && last.mtime_ns == self.mtime_ns)
    }

    fn due(&self, results: &HashMap<PathBuf, FullCheck>, now_ms: i64) -> bool {
        self.last(results).is_none_or(|last| {
            last.sha256 != self.segment.sha256
                || !(0..FULL_CHECK_MS).contains(&now_ms.saturating_sub(last.checked_ms))
        })
    }
}

fn judge(agent_dir: &Path, search: &SessionSearchSettings) -> Result<Check> {
    let Some(cold_dir) = cold::cold_dir(agent_dir, search.cold_dir.as_deref())? else {
        return Ok(Check::pass(
            NAME,
            "cold storage is off: sessionSearch.coldDir is unset",
        ));
    };
    let dir = cold_dir.display();
    let archive = archive_path(agent_dir, search.archive_path.as_deref())?;
    if !archive.exists() {
        return Ok(Check::pass(
            NAME,
            format!("no archive yet at {}", archive.display()),
        ));
    }
    let conn = open_read_only_at(&archive, search.archive_read_busy_timeout_ms)
        .with_context(|| format!("open {}", archive.display()))?;
    let segments = cold::list_segments(&conn)?;

    let mut bad: BTreeMap<&str, String> = BTreeMap::new();
    let mut present = Vec::with_capacity(segments.len());
    let mut bytes = 0;
    for segment in &segments {
        let path = cold::segment_path(&cold_dir, segment)?;
        match cold::check_segment(&cold_dir, segment) {
            Ok(meta) => {
                bytes += meta.len();
                present.push(Present {
                    segment,
                    path,
                    bytes: meta.len(),
                    mtime_ns: mtime_ns(&meta),
                });
            }
            Err(error) => {
                bytes += fs::metadata(&path).map_or(0, |meta| meta.len());
                bad.insert(&segment.name, format!("{error:#}"));
            }
        }
    }
    let full = full_checks(&agent_dir.join("data"), &present, &mut bad);

    let (unregistered, folder) = match unregistered(&cold_dir, &segments) {
        Ok((names, extra)) => {
            bytes += extra;
            (names, None)
        }
        Err(error) => (Vec::new(), Some(format!("{dir} did not read: {error}"))),
    };
    let mut detail = format!(
        "{dir}: {} registered file(s), {} in all; {full}",
        segments.len(),
        format_size(usize::try_from(bytes).unwrap_or(usize::MAX))
    );
    if !unregistered.is_empty() {
        detail.push_str(&format!(
            "; warning: {} unregistered: {} (the next seal removes what a stopped seal of this archive left; any other is not searched until `frank sessions cold add FILE`, or belongs to another archive)",
            unregistered.len(),
            unregistered.join(", ")
        ));
    }
    if bad.is_empty() && folder.is_none() {
        return Ok(Check::pass(NAME, detail));
    }
    for (name, reason) in &bad {
        let (held, sessions) = cold::transcripts_left(&conn, name)?;
        detail.push_str(&format!(
            "; {name} {reason} ({held} of the {sessions} session(s) last sealed in it still have a transcript)"
        ));
    }
    if let Some(folder) = &folder {
        detail.push_str(&format!("; {folder}"));
    }
    let mut fix = String::new();
    if folder.is_some() || (!bad.is_empty() && bad.len() == segments.len()) {
        fix.push_str(&format!("check that {dir} exists and its disk is mounted"));
    }
    if !bad.is_empty() {
        if !fix.is_empty() {
            fix.push_str("; ");
        }
        fix.push_str(
            "put the same file back from your own copy of the folder (Frank makes none). Without one, `frank sessions archive` alone does not bring the rows back: follow \"A lost cold file\" in docs/sessions.md, which rebuilds them from the transcripts that are left, or registers a sessions.sqlite.bak.zst made before the seal",
        );
    }
    Ok(Check::fail(NAME, detail, fix))
}

/// Reads the sha256 of the files that are due, the longest unread first, adds each file whose content
/// changed to `bad`, and says how current the results are.
fn full_checks<'a>(
    data: &Path,
    present: &[Present<'a>],
    bad: &mut BTreeMap<&'a str, String>,
) -> String {
    let tsv = data.join("cold-checks.tsv");
    // An unreadable file of results only means every sha256 is read again.
    let mut results = parse(&fs::read_to_string(&tsv).unwrap_or_default());
    let now_ms = Utc::now().timestamp_millis();
    let mut due: Vec<&Present<'a>> = present
        .iter()
        .filter(|file| file.due(&results, now_ms))
        .collect();
    due.sort_by_key(|file| file.last(&results).map_or(0, |last| last.checked_ms));
    let started = Instant::now();
    let mut read = 0;
    for file in due {
        if read > 0 && started.elapsed().as_millis() >= FULL_CHECK_BUDGET_MS {
            break;
        }
        read += 1;
        match sha256_file(&file.path) {
            Ok(sha256) => {
                results.insert(
                    file.path.clone(),
                    FullCheck {
                        checked_ms: now_ms,
                        bytes: file.bytes,
                        mtime_ns: file.mtime_ns,
                        sha256,
                    },
                );
            }
            Err(error) => {
                bad.insert(&file.segment.name, format!("cannot be read: {error:#}"));
            }
        }
    }
    for file in present {
        if file
            .last(&results)
            .is_some_and(|last| last.sha256 != file.segment.sha256)
        {
            bad.insert(
                &file.segment.name,
                "does not match its registered sha256".to_owned(),
            );
        }
    }
    let waiting = present
        .iter()
        .filter(|file| file.last(&results).is_none())
        .count();
    let mut line = format!(
        "sha256 read of {read} file(s) now, of each again after {} days",
        FULL_CHECK_MS / 86_400_000
    );
    if waiting > 0 {
        line.push_str(&format!(", {waiting} not read yet"));
    }
    if read > 0 {
        let kept: HashSet<&Path> = present.iter().map(|file| file.path.as_path()).collect();
        results.retain(|path, _| kept.contains(path.as_path()));
        if let Err(error) = save(data, &tsv, &results) {
            line.push_str(&format!(", results not kept: {error:#}"));
        }
    }
    line
}

/// The results by file path. The path is the last column; a line that does not parse is dropped, so
/// its file is read again.
fn parse(text: &str) -> HashMap<PathBuf, FullCheck> {
    text.lines()
        .filter_map(|line| {
            let mut cols = line.splitn(5, '\t');
            let check = FullCheck {
                checked_ms: cols.next()?.parse().ok()?,
                bytes: cols.next()?.parse().ok()?,
                mtime_ns: cols.next()?.parse().ok()?,
                sha256: cols.next()?.to_owned(),
            };
            Some((PathBuf::from(cols.next()?), check))
        })
        .collect()
}

fn save(data: &Path, tsv: &Path, results: &HashMap<PathBuf, FullCheck>) -> Result<()> {
    let mut text = format!("{HEADER}\n");
    for (path, check) in results {
        text.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            check.checked_ms,
            check.bytes,
            check.mtime_ns,
            check.sha256,
            path.display()
        ));
    }
    frank_fs::durable_write::create_private_dir(data)
        .with_context(|| format!("create {}", data.display()))?;
    durable_write(tsv, text.as_bytes()).with_context(|| format!("write {}", tsv.display()))
}

fn mtime_ns(meta: &fs::Metadata) -> i64 {
    meta.mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec())
}

/// The `messages-*.sqlite` files in the cold folder that no catalog row names, sorted, and their bytes.
fn unregistered(cold_dir: &Path, segments: &[Segment]) -> std::io::Result<(Vec<String>, u64)> {
    let registered: HashSet<&str> = segments
        .iter()
        .map(|segment| segment.name.as_str())
        .collect();
    let mut names = Vec::new();
    let mut bytes = 0;
    for entry in fs::read_dir(cold_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("messages-")
            && name.ends_with(".sqlite")
            && !registered.contains(name.as_str())
        {
            bytes += entry.metadata().map_or(0, |meta| meta.len());
            names.push(name);
        }
    }
    names.sort();
    Ok((names, bytes))
}

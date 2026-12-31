//! The knowledge base: one markdown file per cited finding, in `kb.dir`, or in the agent folder's
//! `kb-received` folder when that is empty. `add` writes an entry; `search` finds entries through the
//! sessions archive's `doc` table and marks each one stale or fresh. Staleness marks an entry and never
//! hides it.

mod entry;
mod note;

use std::cmp::Reverse;
use std::fmt::{self, Write as _};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use frank_archive::session_archive;
use frank_archive::session_archive::search::Kind;
use frank_archive::session_search::iso_millis;
use frank_fs::path_utils::expand_path;
use frank_settings::kb::KbSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::{Settings, run_shell};
use serde::{Deserialize, Serialize};
use entry::Frontmatter;

/// The folder under the agent folder where a placement from another machine writes its research map; a
/// machine whose kb.dir is empty reads the map from there.
pub const RECEIVED_MAP_DIR: &str = "kb-received";
/// The research map file a placement writes into `RECEIVED_MAP_DIR` on the machine it places on.
pub const AGENT_MAP_FILE: &str = "MAP.md";
const DOCS_DIR: &str = "docs";
const DAY_MS: i64 = 86_400_000;
const CONFIDENCE: [&str; 4] = ["verified", "read", "inferred", "unverified"];
/// The confidence a search row carries when the file under `kb.dir` or `docs/` is not an entry.
const DOC_KIND: &str = "doc";
const UNVERIFIED: &str = "unverified";

/// Where the knowledge base lives and the settings its reads and writes use. Built once from the
/// settings by `from_settings`.
#[derive(Debug, Clone)]
pub struct KbLocation {
    pub project_root: PathBuf,
    pub dir: PathBuf,
    /// True when `kb.dir` is empty, so `dir` is the received copy under `RECEIVED_MAP_DIR`.
    pub received: bool,
    /// `kb.map` resolved against `dir` when relative.
    pub map: PathBuf,
    pub docs_dir: PathBuf,
    pub stale_days: u64,
    /// `shellCommandTimeoutMs`: the longest a source's `probe` may run.
    pub probe_timeout_ms: u64,
    /// `sessionSearch.archiveBusyTimeoutMs`: how long an add's archive write waits for a lock.
    pub archive_busy_timeout_ms: u64,
    /// `sessionSearch.archiveReadBusyTimeoutMs`: how long a search's archive read waits for a lock.
    pub archive_read_busy_timeout_ms: u32,
}

impl KbLocation {
    /// `kb.dir` resolved against `project_root` when relative, or `RECEIVED_MAP_DIR` under `agent_dir`
    /// when it is empty; `docs/` under the project root.
    pub fn from_settings(
        settings: &Settings,
        project_root: &Path,
        agent_dir: &Path,
    ) -> Result<Self> {
        let kb = settings.get::<KbSettings>();
        let received = kb.dir.trim().is_empty();
        let dir = if received {
            agent_dir.join(RECEIVED_MAP_DIR)
        } else {
            let dir = expand_path(&kb.dir)?;
            if dir.is_relative() {
                project_root.join(dir)
            } else {
                dir
            }
        };
        let map = expand_path(&kb.map)?;
        Ok(Self {
            project_root: project_root.to_owned(),
            map: if map.is_relative() {
                dir.join(map)
            } else {
                map
            },
            dir,
            received,
            docs_dir: project_root.join(DOCS_DIR),
            stale_days: kb.stale_days,
            probe_timeout_ms: settings.shell_command_timeout_ms,
            archive_busy_timeout_ms: settings
                .get::<SessionSearchSettings>()
                .archive_busy_timeout_ms,
            archive_read_busy_timeout_ms: settings
                .get::<SessionSearchSettings>()
                .archive_read_busy_timeout_ms,
        })
    }
}

/// What `add` is given. `source_version` and `source_probe` apply to the first source only.
#[derive(Debug, Clone, Default)]
pub struct AddInput {
    pub topic: String,
    pub claim: String,
    pub sources: Vec<String>,
    pub source_version: Option<String>,
    pub source_probe: Option<String>,
    pub confidence: Option<String>,
    pub recheck_by: Option<String>,
    pub supersedes: Vec<String>,
    pub tags: Vec<String>,
    pub author: String,
    pub evidence: String,
}

/// A written entry: its id and the file it lives in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub path: PathBuf,
}

#[derive(Debug)]
pub enum KbError {
    Missing(&'static str),
    Invalid(String),
    Io(String),
}

impl fmt::Display for KbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing("source") => write!(
                f,
                "kb add: missing required field `source` (give --source <url, file:line at a commit, or command>)"
            ),
            Self::Missing(field) => {
                write!(
                    f,
                    "kb add: missing required field `{field}` (give --{field} <text>)"
                )
            }
            Self::Invalid(message) | Self::Io(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for KbError {}

/// One source of an entry. `version` and `probe` are empty when the source has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRec {
    pub locator: String,
    pub retrieved_at: String,
    pub version: String,
    pub probe: String,
}

/// One entry a search found. `path` is relative to the project root when the file is under it.
/// An empty `stale` means fresh. `tags` holds a plain note's tags; an entry's own are not shown. `gone`
/// says that the file at `path` no longer exists, which only a table row's match can.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub id: String,
    pub topic: String,
    pub tags: Vec<String>,
    pub claim: String,
    pub confidence: String,
    pub sources: Vec<SourceRec>,
    pub path: PathBuf,
    pub gone: bool,
    pub retrieved_at: String,
    pub age_days: i64,
    pub stale: Vec<String>,
}

/// The blocks of the research map at `location.map` whose heading and text contain every word, one
/// after the other, each with ` [Topic]` at the end of its first line: the text of its heading, or
/// no suffix for a block without one. When every word matched, blocks come first by a score: 4 for
/// each word in their ` | tags:` and ` | report:` parts (each field counted), 8 for each adjacent
/// pair of query words in the claim joined by a space or hyphen, 12 when every word is in
/// ` | tags:`, and 1 when every word is in ` | tags:` or ` | report:`. When none contains every word,
/// only the blocks with the highest rarity-weighted match score are returned, under a line saying
/// no block matched every word; a word in fewer blocks counts for more, and those blocks name more
/// words in their ` | tags:` and ` | report:` parts first. Either way ties keep the file's order. A
/// block starts at a `- ` line and continues on lines that start with a space; a `#` line sets the
/// heading. Matching is case-insensitive and ignores surrounding spaces, and a trailing plural `s`
/// on a query word is ignored; a word that is blank is refused. Builds no index.
pub fn map(words: &[String], location: &KbLocation) -> Result<String> {
    if words.is_empty() || words.iter().any(|word| word.trim().is_empty()) {
        anyhow::bail!("kb map: give one or more non-empty words to find");
    }
    let text = fs::read_to_string(&location.map)
        .with_context(|| format!("kb map: cannot read {}", location.map.display()))?;
    let needles: Vec<String> = words
        .iter()
        .map(|word| {
            let word = word.trim().to_lowercase();
            if word.len() > 3
                && word.ends_with('s')
                && !word.ends_with("ss")
                && !word.ends_with("us")
                && !word.ends_with("is")
            {
                word[..word.len() - 1].to_owned()
            } else {
                word
            }
        })
        .collect();
    let mut heading = "";
    let mut open = false;
    let mut blocks: Vec<(&str, String)> = Vec::new();
    for line in text.lines() {
        if line.starts_with('#') {
            heading = line;
            open = false;
        } else if line.starts_with("- ") {
            blocks.push((heading, line.to_owned()));
            open = true;
        } else if open && line.starts_with(' ') {
            if let Some((_, block)) = blocks.last_mut() {
                block.push('\n');
                block.push_str(line);
            }
        } else {
            open = false;
        }
    }
    let total = blocks.len();
    let hays: Vec<String> = blocks
        .iter()
        .map(|(heading, block)| format!("{heading}\n{block}").to_lowercase())
        .collect();
    let push_hit = |out: &mut String, heading: &str, block: &str| {
        if !out.is_empty() {
            out.push('\n');
        }
        let (first, rest) = block.split_at(block.find('\n').unwrap_or(block.len()));
        out.push_str(first);
        let topic = heading.trim_start_matches('#').trim();
        if !topic.is_empty() {
            out.push_str(" [");
            out.push_str(topic);
            out.push(']');
        }
        out.push_str(rest);
    };
    let subject_words = |hay: &str| {
        let block = hay.split_once('\n').map_or(hay, |(_, block)| block);
        needles
            .iter()
            .filter(|needle| {
                block
                    .split(" | ")
                    .filter_map(|part| {
                        part.strip_prefix("tags:")
                            .or_else(|| part.strip_prefix("report:"))
                    })
                    .any(|subject| subject.contains(needle.as_str()))
            })
            .count()
    };
    let push_hits = |out: &mut String, mut hits: Vec<(&String, &(&str, String))>| {
        hits.sort_by_cached_key(|(hay, _)| Reverse(subject_words(hay)));
        for (_, (heading, block)) in hits {
            push_hit(out, heading, block);
        }
    };
    let full_words = |hay: &str| {
        let block = hay.split_once('\n').map_or(hay, |(_, block)| block);
        let first = block.split('\n').next().unwrap_or(block);
        let claim = first.split(" | ").next().unwrap_or(first);
        let subject = |prefix: &str, needle: &str| {
            first.split(" | ").skip(1).any(|part| {
                part.strip_prefix(prefix)
                    .is_some_and(|field| field.contains(needle))
            })
        };
        let mut subject_count = 0;
        let mut all_tags = true;
        let mut all_subject = true;
        for needle in &needles {
            let tags = subject("tags:", needle.as_str());
            let report = subject("report:", needle.as_str());
            subject_count += usize::from(tags) + usize::from(report);
            all_tags &= tags;
            all_subject &= tags || report;
        }
        let pair_in = |a: &str, b: &str| {
            claim.match_indices(a).any(|(i, _)| {
                claim[i + a.len()..]
                    .strip_prefix(' ')
                    .or_else(|| claim[i + a.len()..].strip_prefix('-'))
                    .is_some_and(|rest| rest.starts_with(b))
            })
        };
        let claim_pairs = needles
            .windows(2)
            .filter(|pair| pair_in(pair[0].as_str(), pair[1].as_str()))
            .count();
        4 * subject_count
            + 8 * claim_pairs
            + 12 * usize::from(all_tags)
            + usize::from(all_subject)
    };
    let mut out = String::new();
    let mut full: Vec<(&String, &(&str, String))> = hays
        .iter()
        .zip(&blocks)
        .filter(|(hay, _)| needles.iter().all(|needle| hay.contains(needle.as_str())))
        .collect();
    if !full.is_empty() {
        full.sort_by_cached_key(|(hay, _)| Reverse(full_words(hay)));
        for (_, (heading, block)) in full {
            push_hit(&mut out, heading, block);
        }
        return Ok(out);
    }
    let idf: Vec<f64> = needles
        .iter()
        .map(|needle| {
            let df = hays
                .iter()
                .filter(|hay| hay.contains(needle.as_str()))
                .count();
            if df == 0 || total == 0 {
                0.0
            } else {
                (total as f64 / df as f64).ln()
            }
        })
        .collect();
    let scored: Vec<(f64, (&String, &(&str, String)))> = hays
        .iter()
        .zip(&blocks)
        .filter_map(|(hay, block)| {
            let mut matched = false;
            let mut score = 0.0;
            for (needle, weight) in needles.iter().zip(&idf) {
                if hay.contains(needle.as_str()) {
                    matched = true;
                    score += weight;
                }
            }
            matched.then_some((score, (hay, block)))
        })
        .collect();
    if scored.is_empty() {
        return Ok("no matches".to_owned());
    }
    let best = scored
        .iter()
        .map(|(score, _)| *score)
        .fold(f64::NEG_INFINITY, f64::max);
    out.push_str("no block matched every word; best matches:");
    let top = scored
        .into_iter()
        .filter(|(score, _)| *score == best)
        .map(|(_, hit)| hit)
        .collect();
    push_hits(&mut out, top);
    Ok(out)
}

/// Writes one entry as `<kb dir>/<id>.md`, then indexes it in the archive's `doc` table so the new note
/// is searchable at once. The id is the topic's slug, `-`, and the UTC time to the second; a second
/// entry in the same second gets a `-2`, `-3`, ... suffix.
pub fn add(
    input: AddInput,
    location: &KbLocation,
    archive: &Path,
    now_ms: i64,
) -> Result<Entry, KbError> {
    if location.received {
        return Err(KbError::Invalid(format!(
            "kb add: {} is a received copy of the research map sent from another machine; the note was NOT saved. Add it on the machine that owns the knowledge base, or set kb.dir on this machine.",
            location.dir.display()
        )));
    }
    let topic = required(&input.topic, "topic")?;
    let claim = required(&input.claim, "claim")?;
    let locators: Vec<String> = input
        .sources
        .iter()
        .map(|source| source.trim())
        .filter(|source| !source.is_empty())
        .map(str::to_owned)
        .collect();
    if locators.is_empty() {
        return Err(KbError::Missing("source"));
    }
    let confidence = input.confidence.unwrap_or_else(|| UNVERIFIED.to_owned());
    if !CONFIDENCE.contains(&confidence.as_str()) {
        return Err(KbError::Invalid(format!(
            "kb add: confidence must be verified, read, inferred or unverified; got `{confidence}`"
        )));
    }
    let recheck_by = match input.recheck_by.as_deref().map(str::trim) {
        None | Some("") => String::new(),
        Some(date) => NaiveDate::parse_from_str(date, "%Y-%m-%d")
            .map(|parsed| parsed.to_string())
            .map_err(|_| {
                KbError::Invalid(format!(
                    "kb add: recheck_by must be YYYY-MM-DD; got `{date}`"
                ))
            })?,
    };
    let now = utc(now_ms).map_err(|error| KbError::Invalid(format!("kb add: {error}")))?;
    let retrieved_at = iso_millis(now_ms);
    // A probe given without a version records the probe's output now, as the flag's help says.
    let first_version = match (
        input.source_version.as_deref(),
        input.source_probe.as_deref(),
    ) {
        (Some(version), _) if !version.is_empty() => version.to_owned(),
        (_, Some(probe)) if !probe.is_empty() => {
            let stdout = run_shell(
                probe,
                Some(&location.project_root),
                Duration::from_millis(location.probe_timeout_ms),
            )
            .map_err(|err| KbError::Invalid(format!("source probe failed: {err}")))?;
            if stdout.is_empty() {
                return Err(KbError::Invalid(format!(
                    "kb add: source probe `{probe}` printed nothing; nothing written"
                )));
            }
            stdout
        }
        _ => String::new(),
    };
    let sources: Vec<SourceRec> = locators
        .into_iter()
        .enumerate()
        .map(|(index, locator)| SourceRec {
            locator,
            retrieved_at: retrieved_at.clone(),
            version: if index == 0 {
                first_version.clone()
            } else {
                String::new()
            },
            probe: if index == 0 {
                input.source_probe.clone().unwrap_or_default()
            } else {
                String::new()
            },
        })
        .collect();
    let base = format!("{}-{}", slug(&topic)?, now.format("%Y%m%d-%H%M%S"));
    let io = |path: &Path, error: std::io::Error| {
        KbError::Io(format!("kb add: cannot write {}: {error}", path.display()))
    };
    fs::create_dir_all(&location.dir).map_err(|error| {
        KbError::Io(format!(
            "kb add: cannot create {}: {error}",
            location.dir.display()
        ))
    })?;
    let mut suffix = 1;
    loop {
        let id = if suffix == 1 {
            base.clone()
        } else {
            format!("{base}-{suffix}")
        };
        let path = location.dir.join(format!("{id}.md"));
        let fm = Frontmatter {
            id: id.clone(),
            topic: topic.clone(),
            claim: claim.clone(),
            confidence: confidence.clone(),
            sources: sources.clone(),
            recheck_by: recheck_by.clone(),
            supersedes: input.supersedes.clone(),
            tags: input.tags.clone(),
            author: input.author.clone(),
            retrieved_at: retrieved_at.clone(),
        };
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                file.write_all(entry::to_text(&fm, &input.evidence).as_bytes())
                    .map_err(|error| io(&path, error))?;
                refresh_index(location, archive, &path, now_ms)?;
                return Ok(Entry { id, path });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => suffix += 1,
            Err(error) => return Err(io(&path, error)),
        }
    }
}

/// Indexes `docs/` and the new note into the archive's `doc` table. `docs/` goes first: a document
/// under both folders is labelled `docs`, whichever folder the knowledge base is set to. The note at
/// `note` is already on disk when this runs; a failure here leaves it there and says so.
fn refresh_index(
    location: &KbLocation,
    archive: &Path,
    note: &Path,
    now_ms: i64,
) -> Result<(), KbError> {
    let refresh = || -> Result<()> {
        let conn = session_archive::open(archive, location.archive_busy_timeout_ms)?;
        session_archive::archive_kb_note(&conn, &location.docs_dir, &location.dir, note, now_ms)?;
        Ok(())
    };
    refresh().map_err(|error| {
        KbError::Io(format!(
            "kb add: wrote {} but the index refresh failed (the note stays on disk): {error:#}",
            note.display()
        ))
    })
}

/// The entries that match `query` in the archive, best match first. The archive's `doc` table is
/// refreshed by `add`, not here, so a search reads the archive without taking its write lock. A document
/// outside those dirs, or one that is gone or can no longer be read, is left out; a gone one takes none
/// of `limit`. A row of a table that `sessionSearch.docRoots` names is a match wherever its file is, and
/// that file is not read.
pub fn search(
    query: &str,
    limit: usize,
    location: &KbLocation,
    archive: &Path,
    now_ms: i64,
) -> Result<Vec<Found>> {
    // A read-only open cannot create the archive, so a missing one has no documents to find.
    if !archive.exists() {
        return Ok(Vec::new());
    }
    let conn = session_archive::open_read_only_at(archive, location.archive_read_busy_timeout_ms)?;
    let root = canonical(&location.project_root);
    let dir = canonical(&location.dir);
    let docs = canonical(&location.docs_dir);
    let repo = root.ancestors().find(|dir| dir.join(".git").exists());
    let today = utc(now_ms)?.date_naive();
    let mut found = Vec::new();
    let hits = session_archive::search_docs_under(&conn, query, limit, [&dir, &docs])?;
    for hit in hits {
        let path = PathBuf::from(&hit.session_file);
        let relative = path
            .strip_prefix(&root)
            .map_or(path.clone(), Path::to_path_buf);
        let id = || {
            path.file_stem()
                .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned())
        };
        if hit.kind == Kind::TableRow {
            // The row is the match. The file it points at is only named: it may be anywhere, empty, a
            // database or gone.
            let gone = hit.is_gone();
            found.push(Found {
                gone,
                id: id(),
                topic: hit.session,
                tags: Vec::new(),
                claim: hit.quote,
                confidence: DOC_KIND.to_owned(),
                sources: Vec::new(),
                path: relative,
                retrieved_at: String::new(),
                age_days: (now_ms - hit.timestamp_ms) / DAY_MS,
                stale: Vec::new(),
            });
            continue;
        }
        if !(path.starts_with(&dir) || path.starts_with(&docs)) {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(fm) = entry::parse(&text) else {
            // A document that is not an entry (a docs page, a plain note) is still a match. It shows
            // what its own frontmatter gives, and its age falls back to the file's modified time.
            let note = note::parse(&text);
            found.push(Found {
                gone: false,
                id: id(),
                topic: note.topic,
                tags: note.tags,
                claim: hit.quote,
                confidence: DOC_KIND.to_owned(),
                sources: Vec::new(),
                path: relative,
                retrieved_at: String::new(),
                age_days: (now_ms - note.date_ms.unwrap_or(hit.timestamp_ms)) / DAY_MS,
                stale: Vec::new(),
            });
            continue;
        };
        let earliest = earliest_ms(&fm);
        found.push(Found {
            gone: false,
            id: fm.id.clone(),
            topic: fm.topic.clone(),
            tags: Vec::new(),
            claim: fm.claim.clone(),
            confidence: fm.confidence.clone(),
            age_days: earliest.map_or(0, |ms| (now_ms - ms) / DAY_MS),
            stale: staleness(&fm, &text, location, repo, earliest, now_ms, &today),
            retrieved_at: fm.retrieved_at.clone(),
            sources: fm.sources.clone(),
            path: relative,
        });
    }
    Ok(found)
}

/// Why an entry is stale, one reason per failed rule; empty when it is fresh. A source's `probe`
/// is checked only when the source records a `version`. `text` is the whole entry file, and `repo` the
/// root of the repository the search runs in; without one, no missing file is reported.
fn staleness(
    fm: &Frontmatter,
    text: &str,
    location: &KbLocation,
    repo: Option<&Path>,
    earliest: Option<i64>,
    now_ms: i64,
    today: &NaiveDate,
) -> Vec<String> {
    let mut reasons = Vec::new();
    for source in &fm.sources {
        if source.probe.is_empty() || source.version.is_empty() {
            continue;
        }
        match run_shell(
            &source.probe,
            Some(&location.project_root),
            Duration::from_millis(location.probe_timeout_ms),
        ) {
            Ok(now) if now == source.version => {}
            Ok(now) => reasons.push(format!(
                "version changed (recorded {}, now {now})",
                source.version
            )),
            Err(err) => reasons.push(format!("version probe failed: {err}")),
        }
    }
    // ISO dates order as text, and `add` stores only YYYY-MM-DD.
    let today = today.to_string();
    if !fm.recheck_by.is_empty() && fm.recheck_by < today {
        reasons.push(format!("recheck_by {} passed", fm.recheck_by));
    }
    let limit = i64::try_from(location.stale_days)
        .unwrap_or(i64::MAX)
        .saturating_mul(DAY_MS);
    if earliest.is_some_and(|ms| now_ms - ms > limit) {
        reasons.push(format!("older than kb.staleDays={}", location.stale_days));
    }
    if let Some(repo) = repo {
        let timeout = Duration::from_millis(location.probe_timeout_ms);
        reasons.extend(
            missing_files(fm, text, repo, timeout)
                .into_iter()
                .map(|path| format!("named file is gone: {path}")),
        );
    }
    reasons
}

/// The files of `repo` that the entry names, as a backticked path or as a source's first word, and
/// that no longer exist. A path missing on disk counts only when a commit reachable from `HEAD`
/// touched it: an entry can name a file of another repository, and nothing else tells the two apart.
/// Git runs once per entry, and only when a path is missing; when it fails or times out, nothing is
/// reported.
fn missing_files<'a>(
    fm: &'a Frontmatter,
    text: &'a str,
    repo: &Path,
    timeout: Duration,
) -> Vec<&'a str> {
    let quoted = text
        .lines()
        .flat_map(|line| line.split('`').skip(1).step_by(2));
    let locators = fm
        .sources
        .iter()
        .filter_map(|source| source.locator.split_whitespace().next());
    let mut missing: Vec<&str> = quoted
        .chain(locators)
        .filter_map(repo_path)
        .filter(|path| {
            fs::symlink_metadata(repo.join(path)).is_err_and(|error| {
                matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                )
            })
        })
        .collect();
    if missing.is_empty() {
        return missing;
    }
    missing.sort_unstable();
    missing.dedup();
    // `repo_path` lets through only characters that the shell and git's pathspecs read literally.
    let command = format!(
        "git log --no-follow --format= --name-only -- {}",
        missing.join(" ")
    );
    let known = run_shell(&command, Some(repo), timeout).unwrap_or_default();
    missing.retain(|path| known.lines().any(|line| line == *path));
    missing
}

/// `token` without its `:line` suffix when it has the form of a file path relative to a repository
/// root: a directory, an extension and plain characters only. That leaves out URLs, absolute and home
/// paths, globs and placeholders.
fn repo_path(token: &str) -> Option<&str> {
    let path = match token.split_once(':') {
        Some((path, line)) if line.starts_with(|c: char| c.is_ascii_digit()) => path,
        Some(_) => return None,
        None => token,
    };
    let plain = path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+@".contains(c));
    let relative = path.contains('/')
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."));
    (plain && relative && Path::new(path).extension().is_some()).then_some(path)
}

/// The earliest source retrieval, in epoch milliseconds.
fn earliest_ms(fm: &Frontmatter) -> Option<i64> {
    fm.sources
        .iter()
        .filter_map(|source| DateTime::parse_from_rfc3339(&source.retrieved_at).ok())
        .map(|time| time.timestamp_millis())
        .min()
}

/// The `add` id's slug: lowercase ASCII letters and digits, runs of anything else as one `-`.
fn slug(topic: &str) -> Result<String, KbError> {
    let mut out = String::new();
    for c in topic.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_owned();
    if out.is_empty() {
        return Err(KbError::Invalid(format!(
            "kb add: topic `{topic}` has no ASCII letter or digit to name its file"
        )));
    }
    Ok(out)
}

fn required(value: &str, field: &'static str) -> Result<String, KbError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(KbError::Missing(field));
    }
    Ok(value.to_owned())
}

fn utc(now_ms: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp_millis(now_ms)
        .ok_or_else(|| anyhow::anyhow!("timestamp {now_ms} ms is out of range"))
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The text `frank kb search` and the `kb` tool print: a block of lines per entry, `no matches`
/// when there are none.
pub fn render(found: &[Found]) -> String {
    if found.is_empty() {
        return "no matches".to_owned();
    }
    let mut out = String::new();
    for entry in found {
        let status = if entry.confidence == DOC_KIND {
            "status: not a KB entry (doc)".to_owned()
        } else if entry.stale.is_empty() {
            "status: fresh".to_owned()
        } else {
            format!("status: stale ({})", entry.stale.join("; "))
        };
        writeln!(
            out,
            "{}  confidence={}  age={}d  {status}",
            entry.id, entry.confidence, entry.age_days
        )
        .expect("writing to a String does not fail");
        writeln!(out, "  topic: {}", entry.topic).expect("writing to a String does not fail");
        if !entry.tags.is_empty() {
            out.push_str("  tags: ");
            out.push_str(&entry.tags.join(", "));
            out.push('\n');
        }
        writeln!(out, "  claim: {}", entry.claim).expect("writing to a String does not fail");
        for source in &entry.sources {
            let version = if source.version.is_empty() {
                "-"
            } else {
                &source.version
            };
            writeln!(
                out,
                "  source: {} (retrieved {}, version {version})",
                source.locator, source.retrieved_at
            )
            .expect("writing to a String does not fail");
        }
        let gone = if entry.gone { " (gone)" } else { "" };
        writeln!(out, "  file: {}{gone}", entry.path.display())
            .expect("writing to a String does not fail");
    }
    out.trim_end().to_owned()
}

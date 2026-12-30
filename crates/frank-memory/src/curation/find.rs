//! Search-before-build decisions.
//!
//! Lifted from `crates/frank_find_not_invent/src/lib.rs` in earlier Frank
//! (b134a9536). This module owns the stage order, the stage dispatch, and the
//! verdict contract (ADOPT-EXISTING / BUILD-JUSTIFIED / REINVENT-DELIBERATE).
//! Rendering lives in `curation::report`.
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

use frank_settings::curation::CurationSettings;
use frank_fs::path_utils::resolve_to_cwd;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ArtifactClass {
    CodeReuse,
    Pattern,
    Data,
    Instruction,
    Research,
    Harness,
}

impl ArtifactClass {
    pub fn as_str(self) -> &'static str {
        match self {
            ArtifactClass::CodeReuse => "code-reuse",
            ArtifactClass::Pattern => "pattern",
            ArtifactClass::Data => "data",
            ArtifactClass::Instruction => "instruction",
            ArtifactClass::Research => "research",
            ArtifactClass::Harness => "harness",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [
            ArtifactClass::CodeReuse,
            ArtifactClass::Pattern,
            ArtifactClass::Data,
            ArtifactClass::Instruction,
            ArtifactClass::Research,
            ArtifactClass::Harness,
        ]
        .into_iter()
        .find(|class| class.as_str() == name)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    AdoptExisting,
    BuildJustified,
    ReinventDeliberate,
}

impl Verdict {
    pub fn as_contract(self) -> &'static str {
        match self {
            Verdict::AdoptExisting => "ADOPT-EXISTING",
            Verdict::BuildJustified => "BUILD-JUSTIFIED",
            Verdict::ReinventDeliberate => "REINVENT-DELIBERATE",
        }
    }
}

/// Where a citation was found: a line of a file, or a commit in the repository's history.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum Location {
    Line { file: PathBuf, line: usize },
    Commit { sha: String, history: History },
}

/// Whether a commit is in the mainline the installed build comes from, or only on another ref.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum History {
    Landed,
    Unlanded { refname: String },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Citation {
    pub location: Location,
    pub snippet: String,
}

impl Citation {
    pub fn anchor(&self) -> String {
        match &self.location {
            Location::Line { file, line } => format!("{}:{line}", file.display()),
            Location::Commit {
                sha,
                history: History::Landed,
            } => format!("landed {sha}"),
            Location::Commit {
                sha,
                history: History::Unlanded { refname },
            } => format!("unlanded {sha} on {refname}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Finding {
    pub stage: u8,
    pub citation: Citation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchReport {
    pub class: ArtifactClass,
    pub name: String,
    pub intent: String,
    pub verdict: Verdict,
    pub contract: String,
    pub searches: Vec<String>,
    pub findings: Vec<Finding>,
}

pub struct SearchRoots {
    pub repo: PathBuf,
    /// The ref a commit must be reachable from to count as landed, `<update.remote>/<update.branch>`.
    pub mainline: String,
    pub ledgers: Vec<PathBuf>,
    pub harness: Vec<PathBuf>,
    pub tools: Vec<PathBuf>,
    pub foreign: Vec<PathBuf>,
    /// Paths no stage descends into, from `curation.harnessSkip` under the agent directory.
    pub skip: Vec<PathBuf>,
    /// Longest line a scan reads, from `curation.maxLineBytes`.
    pub max_line_bytes: usize,
    /// Folders whose symlinked children a walk descends into: the agent's `skills` and `hooks`,
    /// which the loaders read through their links.
    pub links: Vec<PathBuf>,
}

impl SearchRoots {
    /// The roots of one scan. The agent directory is always a harness root, with its `skills` and
    /// `hooks` folders as foreign roots; every other root is a `curation.*` setting, `~` expanded and
    /// a relative path taken against the repo.
    pub fn from_settings(
        repo: impl AsRef<Path>,
        mainline: String,
        agent_dir: &Path,
        settings: &CurationSettings,
    ) -> Result<Self> {
        let repo = repo.as_ref().to_path_buf();
        let resolve = |rows: &[String]| -> Result<Vec<PathBuf>> {
            rows.iter().map(|row| resolve_to_cwd(row, &repo)).collect()
        };
        let mut harness = vec![agent_dir.to_path_buf()];
        harness.extend(resolve(&settings.harness_roots)?);
        let agent_folders = vec![agent_dir.join("skills"), agent_dir.join("hooks")];
        let mut foreign = agent_folders.clone();
        foreign.extend(resolve(&settings.foreign_roots)?);
        Ok(Self {
            ledgers: resolve(&settings.ledgers)?,
            tools: resolve(&settings.tool_roots)?,
            skip: settings
                .harness_skip
                .iter()
                .map(|row| agent_dir.join(row))
                .collect(),
            harness,
            foreign,
            repo,
            mainline,
            max_line_bytes: settings.max_line_bytes,
            links: agent_folders,
        })
    }

    fn paths_for(&self, stage: Stage) -> Vec<PathBuf> {
        match stage {
            Stage::Repo | Stage::History => vec![self.repo.clone()],
            Stage::Ledgers => self.ledgers.clone(),
            Stage::Harness => self.harness.clone(),
            Stage::Tools => self.tools.clone(),
            Stage::Foreign => self.foreign.clone(),
        }
    }
}

/// One place a scan reads. Every scan reads all six; the artifact class only decides the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Repo,
    Ledgers,
    Harness,
    Tools,
    Foreign,
    History,
}

impl Stage {
    fn number(self) -> u8 {
        match self {
            Stage::Repo => 1,
            Stage::Ledgers => 2,
            Stage::Harness => 3,
            Stage::Tools => 4,
            Stage::Foreign => 5,
            Stage::History => 6,
        }
    }
}

pub struct SearchRequest<'a> {
    pub class: ArtifactClass,
    pub name: &'a str,
    pub intent: &'a str,
    pub cap: usize,
    pub skip_dirs: &'a [String],
    pub reinvent: bool,
}

/// One file, read a line at a time: the whole file never sits in memory, which is what the peak
/// memory bound of one scan over a large tree rests on. A byte sequence that is not UTF-8 decodes
/// lossily, so a mostly-text file still searches. A line over `max_line_bytes` stops that file,
/// because one pathological row must not hold the scan. A NUL byte marks the file binary, as git
/// decides, and a binary file contributes nothing: a database's matching bytes are not a line.
pub fn scan_file(path: &Path, needle: &str, max_line_bytes: usize) -> Vec<Citation> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut reader = std::io::BufReader::new(file);
    let mut line = Vec::new();
    let mut out = Vec::new();
    let mut number = 0usize;
    loop {
        line.clear();
        match std::io::BufRead::read_until(&mut reader, b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        if line.contains(&0) {
            return Vec::new();
        }
        if line.len() > max_line_bytes {
            break;
        }
        number += 1;
        let text = String::from_utf8_lossy(&line);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        let text = text.strip_suffix('\r').unwrap_or(text);
        if text.contains(needle) {
            out.push(Citation {
                location: Location::Line {
                    file: path.to_path_buf(),
                    line: number,
                },
                snippet: text.to_owned(),
            });
        }
    }
    out
}

/// What a tree walk never descends into: directory names anywhere, and exact paths.
#[derive(Clone, Copy)]
pub struct Skip<'a> {
    pub names: &'a [String],
    pub paths: &'a [PathBuf],
    /// Folders whose symlinked children a walk descends into, from `SearchRoots::links`.
    pub links: &'a [PathBuf],
}

pub fn scan_tree(
    base: &Path,
    needle: &str,
    cap: usize,
    max_line_bytes: usize,
    skip: Skip<'_>,
    out: &mut Vec<Citation>,
) {
    if out.len() >= cap || !base.exists() || skip.paths.iter().any(|path| path == base) {
        return;
    }
    if base.is_file() {
        out.extend(scan_file(base, needle, max_line_bytes));
        if out.len() > cap {
            out.truncate(cap);
        }
        return;
    }
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| skip.names.iter().any(|skip| skip == name))
        {
            continue;
        }
        // The cap counts citations, not visits, so a walk that never matches never stops in a
        // symlinked directory that loops back or leads into a large tree. A symlinked file
        // is still read; a symlinked folder is read only directly under a `links` folder.
        if entry.file_type().is_ok_and(|kind| kind.is_symlink())
            && path.is_dir()
            && !skip.links.iter().any(|link| link == base)
        {
            continue;
        }
        scan_tree(&path, needle, cap, max_line_bytes, skip, out);
        if out.len() >= cap {
            break;
        }
    }
}

fn crate_name_hits(repo: &Path, needle: &str) -> Vec<Citation> {
    let crates = if repo.join("crates").is_dir() {
        repo.join("crates")
    } else {
        repo.to_path_buf()
    };
    let Ok(entries) = std::fs::read_dir(&crates) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        if path.is_dir() && name.contains(needle) {
            out.push(Citation {
                location: Location::Line {
                    file: path,
                    line: 1,
                },
                snippet: format!("matching crate owner {name}"),
            });
        }
    }
    out
}

/// Every commit whose message or diff names `needle`: messages on the mainline as landed, then
/// messages and diffs of commits no mainline commit reaches, under the first ref that reaches each.
/// A tree that is not a repository, or a mainline that does not resolve, contributes nothing.
fn history_hits(repo: &Path, mainline: &str, needle: &str, cap: usize) -> Vec<Citation> {
    const FORMAT: &str = "--format=%h%x09%S%x09%s";
    let grep = format!("--grep={needle}");
    let pickaxe = format!("-S{needle}");
    let not_landed = format!("^{mainline}");
    let runs: [(&[&str], bool); 3] = [
        (
            &[
                "log",
                "--fixed-strings",
                &grep,
                FORMAT,
                "--source",
                mainline,
            ],
            true,
        ),
        (
            &[
                "log",
                "--all",
                "--no-merges",
                "--fixed-strings",
                &grep,
                FORMAT,
                "--source",
                &not_landed,
            ],
            false,
        ),
        (
            &[
                "log",
                "--all",
                "--no-merges",
                &pickaxe,
                FORMAT,
                "--source",
                &not_landed,
            ],
            false,
        ),
    ];
    let mut out: Vec<Citation> = Vec::new();
    for (args, landed) in runs {
        let Ok(output) = Command::new("git").arg("-C").arg(repo).args(args).output() else {
            return out;
        };
        if !output.status.success() {
            continue;
        }
        for row in String::from_utf8_lossy(&output.stdout).lines() {
            let mut fields = row.splitn(3, '\t');
            let (Some(sha), Some(refname), Some(subject)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let seen = out.iter().any(
                |kept| matches!(&kept.location, Location::Commit { sha: kept, .. } if kept == sha),
            );
            if seen {
                continue;
            }
            let history = if landed {
                History::Landed
            } else {
                History::Unlanded {
                    refname: refname.trim_start_matches("refs/remotes/").into(),
                }
            };
            out.push(Citation {
                location: Location::Commit {
                    sha: sha.into(),
                    history,
                },
                snippet: subject.into(),
            });
            if out.len() >= cap {
                return out;
            }
        }
    }
    out
}

fn stages_for(class: ArtifactClass) -> [Stage; 6] {
    use Stage::*;
    match class {
        ArtifactClass::CodeReuse => [Repo, History, Tools, Harness, Ledgers, Foreign],
        ArtifactClass::Pattern => [Foreign, Repo, History, Harness, Ledgers, Tools],
        ArtifactClass::Data => [Tools, Harness, Repo, History, Ledgers, Foreign],
        ArtifactClass::Instruction => [Repo, Ledgers, Harness, History, Foreign, Tools],
        ArtifactClass::Research => [Foreign, Ledgers, Repo, Harness, History, Tools],
        ArtifactClass::Harness => [Harness, Repo, History, Ledgers, Foreign, Tools],
    }
}

pub fn search(
    root: impl AsRef<Path>,
    mainline: String,
    agent_dir: &Path,
    settings: &CurationSettings,
    request: &SearchRequest<'_>,
) -> Result<SearchReport> {
    search_with(
        SearchRoots::from_settings(root, mainline, agent_dir, settings)?,
        request,
    )
}

pub fn search_with(roots: SearchRoots, request: &SearchRequest<'_>) -> Result<SearchReport> {
    if request.name.trim().is_empty() || request.intent.trim().is_empty() {
        return Err(anyhow!("name and intent must not be empty"));
    }
    let mut searches = Vec::new();
    let mut findings = Vec::new();
    for stage in stages_for(request.class) {
        let paths = roots.paths_for(stage);
        let place = paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let number = stage.number();
        searches.push(match stage {
            Stage::History => format!(
                "stage {number}: search the git history of {place} for {}, landed meaning on {}",
                request.name, roots.mainline
            ),
            _ => format!("stage {number}: search {place} for {}", request.name),
        });
        // The cap is per stage, so a stage with many hits never hides the stages after it.
        let skip = Skip {
            names: request.skip_dirs,
            paths: &roots.skip,
            links: &roots.links,
        };
        let mut citations = Vec::new();
        for path in paths {
            match stage {
                Stage::History => citations.extend(history_hits(
                    &path,
                    &roots.mainline,
                    request.name,
                    request.cap,
                )),
                Stage::Repo => {
                    citations.extend(crate_name_hits(&path, request.name));
                    scan_tree(
                        &path,
                        request.name,
                        request.cap,
                        roots.max_line_bytes,
                        skip,
                        &mut citations,
                    );
                }
                _ => scan_tree(
                    &path,
                    request.name,
                    request.cap,
                    roots.max_line_bytes,
                    skip,
                    &mut citations,
                ),
            }
            if citations.len() >= request.cap {
                break;
            }
        }
        citations.truncate(request.cap);
        findings.extend(citations.into_iter().map(|citation| Finding {
            stage: number,
            citation,
        }));
    }
    let verdict = if request.reinvent {
        Verdict::ReinventDeliberate
    } else if findings.is_empty() {
        Verdict::BuildJustified
    } else {
        Verdict::AdoptExisting
    };
    Ok(SearchReport {
        class: request.class,
        name: request.name.into(),
        intent: request.intent.into(),
        contract: verdict.as_contract().into(),
        verdict,
        searches,
        findings,
    })
}

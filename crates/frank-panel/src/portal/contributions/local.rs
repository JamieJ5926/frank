//! The local preparation ledger and drafts, never paths supplied by a request.
use super::now;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

#[derive(Default)]
pub(super) struct Local {
    pub prepared: BTreeMap<u64, Prepared>,
    pub observed: BTreeSet<u64>,
    /// Neither the ledger nor the drafts folder could be read, so how many updates exist is unknown, not zero.
    pub unknown_prepared: bool,
    pub report: Value,
}

#[derive(Default)]
pub(super) struct Prepared {
    pub branch: Option<String>,
    pub head: Option<String>,
    pub proof: Option<bool>,
    pub base: Option<String>,
    pub missing: Vec<String>,
    post: Option<String>,
    title: Option<String>,
    draft: Option<String>,
    at: Option<u64>,
}

fn same(a: &str, b: &str) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

impl Prepared {
    pub fn summary(&self, pr: &Value) -> Value {
        let published = pr["headRefOid"].as_str();
        let differs = self
            .head
            .as_deref()
            .zip(published)
            .map(|(a, b)| !same(a, b));
        let recheck = !self
            .base
            .as_deref()
            .zip(pr["baseRefOid"].as_str())
            .is_some_and(|(a, b)| same(a, b));
        json!({"number":pr["number"], "title":pr["title"], "url":pr["url"], "branch":self.branch,
            "localHead":self.head, "publishedHead":published, "headsDiffer":differs, "proof":self.proof,
            "proofBase":self.base, "recheck":recheck, "preparedAt":self.at, "missing":self.missing,
            "wouldPost":self.post, "draftTitle":self.title, "missingFile":self.draft.is_none()})
    }

    fn load(&mut self, text: String, at: Option<u64>) {
        for line in text.lines() {
            let line = line.trim().trim_start_matches('*');
            if let Some(value) = line.strip_prefix("Title:") {
                self.title = field(value);
            }
            if let Some(value) = line.strip_prefix("Head to post:") {
                if let Some(head) = sha(value) {
                    self.head = Some(head);
                }
                if let Some(branch) = value
                    .split_whitespace()
                    .find_map(field)
                    .filter(|s| sha(s).is_none())
                {
                    self.branch = Some(branch);
                }
            }
            if let Some(value) = line.strip_prefix("Base:") {
                self.base = sha(value);
            }
        }
        self.at = at;
        self.draft = Some(text);
    }
}

fn field(s: &str) -> Option<String> {
    let s = s.trim_matches(|c: char| c.is_whitespace() || matches!(c, '`' | '*'));
    (!matches!(s, "" | "-" | "—" | "–" | "none" | "None" | "n/a")).then(|| s.to_owned())
}

fn sha(text: &str) -> Option<String> {
    text.split(|c: char| !c.is_ascii_hexdigit())
        .find(|s| (7..=64).contains(&s.len()))
        .map(str::to_ascii_lowercase)
}

fn status(text: &str, records: &mut BTreeMap<u64, Prepared>) {
    for line in text.lines() {
        let cells: Vec<_> = line
            .trim()
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        let [pr, proof, branch, head, prepared, post, missing] = cells.as_slice() else {
            continue;
        };
        let Some(number) = pr
            .trim_start_matches(['[', '#'])
            .split(']')
            .next()
            .and_then(|n| n.parse().ok())
        else {
            continue;
        };
        if field(prepared).is_none() || prepared.eq_ignore_ascii_case("no") {
            continue;
        }
        records.insert(
            number,
            Prepared {
                proof: match proof.trim_matches(['*', '`']).to_ascii_lowercase().as_str() {
                    "yes" | "true" | "proven" | "✅" => Some(true),
                    "no" | "false" | "❌" => Some(false),
                    _ => None,
                },
                branch: field(branch),
                head: sha(head),
                post: field(post),
                missing: missing.split(';').filter_map(field).collect(),
                ..Prepared::default()
            },
        );
    }
}

fn observed(text: &str, numbers: &mut BTreeSet<u64>) {
    let mut section = false;
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        let marked = lower.contains("observed") && !lower.contains("not observed");
        if lower.starts_with("# ") || lower.starts_with("## ") {
            section = marked;
        }
        if !section && !marked {
            continue;
        }
        for part in line.split(['#', '[', '|']).skip(1) {
            let digits = part
                .trim_start()
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .unwrap_or_default();
            if let Ok(n) = digits.parse::<u64>() {
                numbers.insert(n);
            }
        }
    }
}

fn entries(path: &Path) -> Option<fs::ReadDir> {
    fs::symlink_metadata(path)
        .ok()?
        .is_dir()
        .then(|| fs::read_dir(path).ok())?
}

fn file(path: &Path) -> Option<(String, Option<u64>)> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let at = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64);
    Some((fs::read_to_string(path).ok()?, at))
}

impl Local {
    pub fn read(folder: &Path) -> Self {
        let mut local = Self::default();
        let mut missing = Vec::new();
        let mut status_at = None;
        let mut prepared_at = None;
        let mut issues_at = None;
        let mut status_missing = false;
        if let Some((text, at)) = file(&folder.join("status.md")) {
            status(&text, &mut local.prepared);
            status_at = at;
        } else {
            status_missing = true;
            missing.push("status.md".into());
        }
        let mut prepared_missing = false;
        if let Some(files) = entries(&folder.join("prepared")) {
            for entry in files.flatten() {
                let name = entry.file_name();
                let Some(n) = name
                    .to_str()
                    .and_then(|s| s.strip_prefix("pr-"))
                    .and_then(|s| s.strip_suffix(".md"))
                    .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|s| s.parse::<u64>().ok())
                else {
                    continue;
                };
                if let Some((text, at)) = file(&entry.path()) {
                    prepared_at = prepared_at.max(at);
                    local.prepared.entry(n).or_default().load(text, at);
                } else {
                    missing.push(name.to_string_lossy().into_owned());
                }
            }
        } else {
            prepared_missing = true;
            missing.push("prepared/".into());
        }
        local.unknown_prepared = status_missing && prepared_missing;
        for (n, record) in &local.prepared {
            if record.draft.is_none() {
                missing.push(format!("prepared/pr-{n}.md"));
            }
        }
        if let Some(files) = entries(&folder.join("issues")) {
            for entry in files.flatten() {
                let name = entry.file_name();
                if !name
                    .to_str()
                    .is_some_and(|s| s.starts_with("ranked-") && s.ends_with(".md"))
                {
                    continue;
                }
                if let Some((text, at)) = file(&entry.path()) {
                    issues_at = issues_at.max(at);
                    observed(&text, &mut local.observed);
                } else {
                    missing.push(name.to_string_lossy().into_owned());
                }
            }
        }
        if issues_at.is_none() {
            missing.push("issues/ranked-*.md".into());
        }
        local.report = json!({"folderReadAt":now(), "statusAt":status_at, "preparedAt":prepared_at, "issuesAt":issues_at, "missing":missing});
        local
    }

    pub fn drafts(&self) -> BTreeMap<u64, String> {
        self.prepared
            .iter()
            .filter_map(|(n, p)| Some((*n, p.draft.clone()?)))
            .collect()
    }
}

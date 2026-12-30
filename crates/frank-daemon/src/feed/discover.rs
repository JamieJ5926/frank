//! Shallow project discovery on the panel writer thread.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use frank_panel_wire::project::{notes_found, plan_is_parked};

/// How long a known projects folder's listing is kept before the daemon lists it again.
pub const DISCOVER_TTL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub folder: String,
    pub notes: Option<String>,
    pub name: Option<String>,
    pub parked: bool,
    pub repo: PathBuf,
    pub origin: Option<String>,
}

#[derive(Debug, Default)]
pub struct Cache {
    roots: Mutex<BTreeMap<PathBuf, (Instant, Vec<Found>)>>,
}

impl Cache {
    pub fn scan(&self, roots: &[PathBuf], plan_files: &[String]) -> Vec<Found> {
        let mut cache = self.roots.lock().unwrap_or_else(PoisonError::into_inner);
        cache.retain(|root, (at, _)| roots.contains(root) && at.elapsed() < DISCOVER_TTL);
        let mut projects = BTreeMap::new();
        for root in roots {
            let (_, found) = cache.entry(root.clone()).or_insert_with(|| {
                let found = discover(root, plan_files);
                (Instant::now(), found)
            });
            for project in found.iter() {
                projects.insert(project.folder.clone(), project.clone());
            }
        }
        projects.into_values().collect()
    }
}

/// Only immediate, visible child directories with notes qualify.
pub fn discover(root: &Path, plan_files: &[String]) -> Vec<Found> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let file = entry.file_name();
            if file.is_empty() || file.to_string_lossy().starts_with('.') {
                return None;
            }
            let child = entry.path();
            if !child.is_dir() {
                return None;
            }
            let found = notes_found(&child, plan_files)?;
            let repo = frank_rpc::project::project_root(&child);
            Some(Found {
                folder: child.to_string_lossy().into_owned(),
                name: found.name,
                notes: Some(found.dir.to_string_lossy().into_owned()),
                parked: found.plan.as_deref().is_some_and(plan_is_parked),
                origin: origin_of(&repo),
                repo,
            })
        })
        .collect()
}

/// Compare HTTPS and SSH checkouts by host and path, without launching git.
pub(crate) fn origin_of(repo: &Path) -> Option<String> {
    let config = std::fs::read_to_string(crate::lane_workspace::dot_git(repo).join("config")).ok()?;
    let mut origin = false;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            origin = line.eq_ignore_ascii_case("[remote \"origin\"]");
        } else if origin
            && let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("url")
        {
            let url = value.trim().trim_matches('"').trim_end_matches('/');
            // The suffix is case-insensitive; the path stays as written, since a server may tell `Docs` from `docs`.
            let url = match url.len().checked_sub(4) {
                Some(at)
                    if url
                        .get(at..)
                        .is_some_and(|tail| tail.eq_ignore_ascii_case(".git")) =>
                {
                    &url[..at]
                }
                _ => url,
            };
            let scheme = url.split_once("://");
            let address = scheme.map_or(url, |(_, address)| address);
            let address = address
                .split_once('@')
                .filter(|(user, _)| !user.contains('/'))
                .map_or(address, |(_, host)| host);
            if scheme.is_none()
                && let Some((host, path)) = address.split_once(':')
                && !host.contains('/')
            {
                return Some(format!("{}/{path}", host.to_ascii_lowercase()));
            }
            // Only the host is case-insensitive; the path keeps its case.
            let (host, tail) = match address.split_once('/') {
                Some((host, tail)) => (host, format!("/{tail}")),
                None => (address, String::new()),
            };
            let normalized = format!("{}{tail}", host.to_ascii_lowercase());
            return (!normalized.is_empty()).then_some(normalized);
        }
    }
    None
}

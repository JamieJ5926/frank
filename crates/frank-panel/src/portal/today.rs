//! What each project got done today, from local git history and its finished posts. A background thread asks
//! git at a slow pace and only when a ref or the local day changed; a request reads the held value.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use frank_panel_tabs::portal::posts as work;
use frank_panel_tabs::portal::projects::update_ref_parts;
use serde::{Deserialize, Serialize};

use super::Portal;
use super::agents;
use super::posts;
use super::shape::{self, Change, InstallState, Post, PostKind, Project, Votes};
use super::words;

const LOOK_SECS: u64 = 15;
const POLL_MS: u64 = 250;
const GIT_LIMIT_SECS: u64 = 3;

/// How long between background reads.
const LOOK: Duration = Duration::from_secs(LOOK_SECS);
/// How often it checks whether the daemon's document has arrived yet.
const POLL: Duration = Duration::from_millis(POLL_MS);
/// Longest one git read may take.
const GIT_LIMIT: Duration = Duration::from_secs(GIT_LIMIT_SECS);
/// Characters of a finished title kept on the Home line.
const LINE_CHARS: usize = 60;
/// Seconds between two commits with no batch name that still land in one batch.
const LANDING_GAP: u64 = 1800;
/// The install record's file in the portal folder.
const INSTALL_FILE: &str = "install.json";

#[derive(Clone)]
enum Mark {
    Missing,
    File {
        len: u64,
        modified: Option<SystemTime>,
        bytes: Option<Vec<u8>>,
    },
}

impl PartialEq for Mark {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Mark::Missing, Mark::Missing) => true,
            (
                Mark::File {
                    len: one,
                    modified: one_at,
                    bytes: one_bytes,
                },
                Mark::File {
                    len: two,
                    modified: two_at,
                    bytes: two_bytes,
                },
            ) => one == two && one_at == two_at && one_bytes == two_bytes,
            _ => false,
        }
    }
}

impl Eq for Mark {}

type Stamp = Vec<(PathBuf, Mark)>;

/// Whether each installed piece's commit is in the installed build, keyed by the commit sha and the installed sha.
type Marks = BTreeMap<(String, String), Option<bool>>;

#[derive(Clone)]
struct RepoState {
    common: PathBuf,
    stamp: Stamp,
    installed: Option<String>,
    count: usize,
    latest: u64,
    titles: Vec<String>,
    batches: Vec<Batch>,
}

#[derive(Clone)]
struct ProjectState {
    day: u64,
    day_start: u64,
    total: usize,
    latest: u64,
    titles: Vec<String>,
    batches: Vec<Batch>,
    repos: Vec<RepoState>,
}

struct Cache {
    day: Option<u64>,
    projects: BTreeMap<String, ProjectState>,
    marks: Marks,
    /// The install posts the record lists, as the last refresh built them.
    installs: Vec<Post>,
    /// Each install's post by its previous sha, installed sha and time; `None` when no project holds the build.
    built: BTreeMap<(String, String, u64), Option<Post>>,
}

static CACHE: Mutex<Cache> = Mutex::new(Cache {
    day: None,
    projects: BTreeMap::new(),
    marks: BTreeMap::new(),
    installs: Vec::new(),
    built: BTreeMap::new(),
});
static CLOCK: Mutex<(String, u64)> = Mutex::new((String::new(), 0));
/// The install record as the last refresh read or wrote it.
static RECORD: Mutex<Option<InstallRecord>> = Mutex::new(None);
/// Each repository's web address, by its common git folder, read once.
static REMOTES: Mutex<BTreeMap<PathBuf, Option<String>>> = Mutex::new(BTreeMap::new());

/// One install: the build it put in place, the build it replaced and when it was seen.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Install {
    sha: String,
    #[serde(default)]
    prev: String,
    at: u64,
}

/// The install record: the installed build's sha and when it was first seen, and the installs since the record began,
/// oldest first.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct InstallRecord {
    sha: String,
    at: u64,
    #[serde(default)]
    installs: Vec<Install>,
}

struct Repo {
    folder: PathBuf,
    gitdir: PathBuf,
    common: PathBuf,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// Milliseconds in one day.
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// The epoch millisecond of local midnight of the day `at_ms` falls in. Two times share a day when this is equal.
pub fn day_start(at_ms: u64) -> u64 {
    let clock = frank_panel_tabs::local_clock(at_ms);
    let since_midnight = (|| -> Option<u64> {
        let mut parts = clock.split(':');
        let hours: u64 = parts.next()?.parse().ok()?;
        let minutes: u64 = parts.next()?.parse().ok()?;
        let seconds: u64 = parts.next()?.parse().ok()?;
        Some(((hours * 60 + minutes) * 60 + seconds) * 1000 + at_ms % 1000)
    })();
    match since_midnight {
        Some(elapsed) => at_ms.saturating_sub(elapsed),
        None => at_ms / DAY_MS * DAY_MS,
    }
}

/// A counter that steps once when the local clock passes midnight. The background thread and requests share it, so
/// a count from yesterday is never read as today's.
fn current_day() -> u64 {
    let clock = frank_panel_tabs::local_clock(now_ms());
    let mut held = lock(&CLOCK);
    if !held.0.is_empty() && clock < held.0 {
        held.1 = held.1.wrapping_add(1);
    }
    held.0 = clock;
    held.1
}

/// One landing batch: the changes of the commits that share a batch key, the earliest and newest commit times in
/// milliseconds, whether the installed build has every one of its changes (`None` when the installed sha is not
/// known), and the changes grouped in `GROUPS` order.
#[derive(Debug, Clone)]
pub struct Batch {
    pub key: String,
    pub at: u64,
    pub first: u64,
    pub installed: Option<bool>,
    pub changes: Vec<Change>,
    /// The main-line commits the batch landed, one per change's source commit, so its install state does not depend
    /// on the repository having a web address to link them with.
    pub commits: Vec<String>,
}

/// One project's landed changes today, for its post: how many pieces, when the last landed, the names of the last few,
/// and the landing batches, newest first.
#[derive(Debug, Clone)]
pub struct Landed {
    pub project: String,
    pub day: u64,
    pub count: usize,
    pub at: u64,
    pub titles: Vec<String>,
    pub batches: Vec<Batch>,
}

/// Every project's landed changes today, from the background read. Never asks git.
pub fn landed_posts() -> Vec<Landed> {
    let day = current_day();
    let cache = lock(&CACHE);
    if cache.day != Some(day) {
        return Vec::new();
    }
    cache
        .projects
        .iter()
        .filter(|(_, state)| state.total > 0)
        .map(|(project, state)| Landed {
            project: project.clone(),
            day: state.day_start,
            count: state.total,
            at: if state.latest > 0 {
                state.latest
            } else {
                state.day_start
            },
            titles: state.titles.clone(),
            batches: state.batches.clone(),
        })
        .collect()
}

/// The installs the held record lists, one post each, from the background refresh. Never asks git.
pub fn install_posts() -> Vec<Post> {
    lock(&CACHE).installs.clone()
}

/// When the installed build was first seen, from the held install record; `None` before the first refresh.
pub fn installed_at() -> Option<u64> {
    lock(&RECORD).as_ref().map(|record| record.at)
}

/// What the background read holds for `project` today: the landed changes, or `None` before its first read or until
/// the next one after midnight.
fn landed(key: &str) -> Option<usize> {
    let day = current_day();
    let cache = lock(&CACHE);
    if cache.day != Some(day) {
        return None;
    }
    cache.projects.get(key).map(|state| state.total)
}

/// What each of `projects` got done today, in their order: its held landed changes, else the title of its last
/// finished post cut to a line, else `Nothing yet today`. The posts are read only for projects with no landed change.
pub fn labels(portal: &Portal, projects: &[Project]) -> Vec<String> {
    let counted: Vec<Option<String>> = projects
        .iter()
        .map(|project| match landed(&project.key) {
            Some(1) => Some("1 change landed".to_owned()),
            Some(count) if count > 1 => Some(format!("{count} changes landed")),
            _ => None,
        })
        .collect();
    let without: BTreeSet<&str> = projects
        .iter()
        .zip(&counted)
        .filter(|(_, counted)| counted.is_none())
        .map(|(project, _)| project.key.as_str())
        .collect();
    let last = if without.is_empty() {
        BTreeMap::new()
    } else {
        posts::last_done(portal, &without, one_line)
    };
    projects
        .iter()
        .zip(counted)
        .map(|(project, counted)| {
            counted
                .or_else(|| last.get(&project.key).cloned())
                .unwrap_or_else(|| "Nothing yet today".to_owned())
        })
        .collect()
}

fn one_line(text: &str) -> String {
    super::words::summary(text, LINE_CHARS)
}

/// Starts the background thread that keeps the landed counts current.
pub fn start(portal: &Arc<Portal>) {
    let portal = Arc::clone(portal);
    thread::spawn(move || {
        let refs = branch_refs(update_ref_parts(&portal.agent_dir));
        let mut last: Option<Instant> = None;
        loop {
            if portal.feed.now().is_some() && last.is_none_or(|at| at.elapsed() >= LOOK) {
                refresh(&portal, &refs);
                last = Some(Instant::now());
            }
            thread::sleep(POLL);
        }
    });
}

/// Reads each project's landed changes and the install record, asking git only for a repository whose refs or day
/// changed, and for an install whose post is not built yet.
fn refresh(portal: &Portal, refs: &[String]) {
    let projects = shape::projects(portal);
    let day = current_day();
    let installed = crate::installed_sha_now();
    refresh_install(portal, installed.as_deref());
    let (previous, mut marks, mut built) = {
        let cache = lock(&CACHE);
        (
            cache.projects.clone(),
            cache.marks.clone(),
            cache.built.clone(),
        )
    };
    let started = day_start(now_ms());
    let mut probes = Probes::new();
    let mut next = BTreeMap::new();
    // Read at most once per refresh, and only when a commit with no lane of its own needs a transcript.
    let transcripts = OnceCell::new();
    for project in &projects {
        let mut states = Vec::new();
        let mut total = 0usize;
        let mut latest = 0u64;
        let mut titles: Vec<String> = Vec::new();
        let mut batches: Vec<Batch> = Vec::new();
        for repo in repos_of(project, &mut probes) {
            let fresh = stamp(&repo, refs);
            let held = previous
                .get(&project.key)
                .filter(|state| state.day == day)
                .and_then(|state| {
                    state.repos.iter().find(|state| {
                        state.common == repo.common
                            && state.stamp == fresh
                            && state.installed == installed
                    })
                })
                .cloned();
            let counted = held
                .map(|held| Counted {
                    count: held.count,
                    latest: held.latest,
                    titles: held.titles,
                    batches: held.batches,
                })
                .unwrap_or_else(|| {
                    landed_in(
                        &portal.agent_dir,
                        &repo,
                        refs,
                        installed.as_deref(),
                        &mut marks,
                        &transcripts,
                    )
                });
            let count = counted.count;
            total = total.saturating_add(count);
            latest = latest.max(counted.latest);
            for title in &counted.titles {
                if titles.len() >= 100 {
                    break;
                }
                titles.push(title.clone());
            }
            batches.extend(counted.batches.iter().cloned());
            states.push(RepoState {
                common: repo.common,
                stamp: fresh,
                installed: installed.clone(),
                count,
                latest: counted.latest,
                titles: counted.titles,
                batches: counted.batches,
            });
        }
        batches.sort_by(|one, two| two.at.cmp(&one.at));
        next.insert(
            project.key.clone(),
            ProjectState {
                day,
                day_start: started,
                total,
                latest,
                titles,
                batches,
                repos: states,
            },
        );
    }
    let record = lock(&RECORD).clone();
    let installs = record
        .map(|record| {
            installs_posts(
                &projects,
                portal.agent_dir.as_path(),
                &record,
                &mut built,
                &transcripts,
            )
        })
        .unwrap_or_default();
    let changed = {
        let mut cache = lock(&CACHE);
        let old: Vec<(String, usize)> = cache
            .projects
            .iter()
            .map(|(key, state)| (key.clone(), state.total))
            .collect();
        let new: Vec<(String, usize)> = next
            .iter()
            .map(|(key, state)| (key.clone(), state.total))
            .collect();
        let changed = cache.day != Some(day) || old != new || cache.installs != installs;
        marks.retain(|(_, at), _| installed.as_deref() == Some(at.as_str()));
        cache.marks = marks;
        cache.day = Some(day);
        cache.projects = next;
        cache.installs = installs;
        cache.built = built;
        changed
    };
    if changed {
        portal.changes.rows();
    }
}

/// The time the watched installed binary was written, in milliseconds; `None` when it cannot be read.
fn install_time() -> Option<u64> {
    let path = crate::watch_path().ok()?;
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|since| since.as_millis() as u64)
}

/// Keeps the install record current: the installed sha, when it was first seen, and each install that replaced a
/// build. The file is written only when it changes. A record that cannot be read is left as it is.
fn refresh_install(portal: &Portal, now: Option<&str>) {
    let Some(now) = now else {
        return;
    };
    let stored = match fs::read(portal.store.join(INSTALL_FILE)) {
        Ok(bytes) => match serde_json::from_slice::<InstallRecord>(&bytes) {
            Ok(record) => Some(record),
            Err(_) => return,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return,
    };
    let at = install_time().unwrap_or_else(now_ms);
    let (record, changed) = match stored {
        None => (
            InstallRecord {
                sha: now.to_owned(),
                at,
                installs: Vec::new(),
            },
            true,
        ),
        Some(record) if record.sha == now => (record, false),
        Some(mut record) => {
            if !record.sha.is_empty() {
                record.installs.push(Install {
                    sha: now.to_owned(),
                    prev: record.sha.clone(),
                    at,
                });
            }
            record.sha = now.to_owned();
            record.at = at;
            (record, true)
        }
    };
    if changed {
        let Ok(bytes) = serde_json::to_vec(&record) else {
            return;
        };
        if portal.save(INSTALL_FILE, &bytes).is_err() {
            return;
        }
    }
    *lock(&RECORD) = Some(record);
}

/// The install posts of every install the record holds that replaced another build. Each is built from git once per
/// event, and kept in `built` for the refreshes after.
fn installs_posts(
    projects: &[Project],
    agent_dir: &Path,
    record: &InstallRecord,
    built: &mut BTreeMap<(String, String, u64), Option<Post>>,
    transcripts: &OnceCell<work::ShaTranscripts>,
) -> Vec<Post> {
    let wanted: BTreeSet<_> = record
        .installs
        .iter()
        .filter(|install| !install.prev.is_empty() && install.prev != install.sha)
        .map(|install| (install.prev.clone(), install.sha.clone(), install.at))
        .collect();
    built.retain(|key, _| wanted.contains(key));
    let mut posts = Vec::new();
    for install in &record.installs {
        if install.prev.is_empty() || install.prev == install.sha {
            continue;
        }
        let key = (install.prev.clone(), install.sha.clone(), install.at);
        let post = built
            .entry(key)
            .or_insert_with(|| build_install(projects, agent_dir, install, transcripts));
        posts.extend(post.clone());
    }
    posts
}

/// The post of one install: the landed changes from its previous build to it, in the project whose repository
/// holds the installed sha. `None` when no project folder holds that sha.
fn build_install(
    projects: &[Project],
    agent_dir: &Path,
    install: &Install,
    transcripts: &OnceCell<work::ShaTranscripts>,
) -> Option<Post> {
    let check = format!("{}^{{commit}}", install.sha);
    let mut probes = Probes::new();
    let (project, repo) = projects.iter().find_map(|project| {
        repos_of(project, &mut probes)
            .into_iter()
            .find(|repo| git(repo, &["cat-file", "-e", check.as_str()]).is_some())
            .map(|repo| (project, repo))
    })?;
    let kept = landings(&repo, &install.sha, Some(&install.prev));
    let mut changes: Vec<Change> = kept
        .iter()
        .flat_map(|commit| pieces_of(agent_dir, &repo, commit, transcripts))
        .collect();
    changes.sort_by_key(|change| group_index(&change.group));
    let count = changes.len();
    let title = match count {
        1 => "1 change installed".to_owned(),
        count => format!("{count} changes installed"),
    };
    Some(Post {
        id: format!(
            "install:{}:{}:{}",
            project.key,
            install.sha.chars().take(8).collect::<String>(),
            install.at
        ),
        project: project.key.clone(),
        kind: PostKind::Install,
        who: "installed".to_owned(),
        title,
        body: String::new(),
        at: install.at,
        picture: None,
        link: None,
        copy: None,
        replies: 0,
        votes: Votes { mine: None },
        tried: None,
        answer: None,
        details: None,
        times: 1,
        taken_up: false,
        sent_at: None,
        problem: None,
        to: None,
        reply: None,
        answering: false,
        changes,
        todos: Vec::new(),
        install: Some(InstallState {
            installed: true,
            at: Some(install.at),
        }),
    })
}

/// Whether the installed build holds every commit in `shas` in the repository of `project` (by key), with the build
/// it asked about: the installed sha and when that build was installed. `None` when the installed build or its
/// repository is unknown, git cannot say, or the build lacks a commit.
pub fn installed_holds(
    projects: &[Project],
    project: &str,
    shas: &[String],
) -> Option<(String, u64)> {
    let installed = crate::installed_sha_now()?;
    let mut marks = lock(&CACHE).marks.clone();
    // Every answer is already known: no git call this time.
    let known = !shas.is_empty()
        && shas
            .iter()
            .all(|sha| marks.contains_key(&(sha.clone(), installed.clone())));
    let holds = if known {
        Some(shas.iter().all(|sha| {
            marks.get(&(sha.clone(), installed.clone())) == Some(&Some(true))
        }))
    } else {
        let project = projects.iter().find(|item| item.key == project)?;
        let check = format!("{installed}^{{commit}}");
        let repos = repos_of(project, &mut Probes::new());
        let mut holder = None;
        let mut answered = !repos.is_empty();
        for repo in repos {
            match git_run(&repo, &["cat-file", "-e", check.as_str()]).and_then(|(code, _)| code) {
                Some(0) => {
                    holder = Some(repo);
                    break;
                }
                Some(_) => {}
                None => answered = false,
            }
        }
        let Some(repo) = holder else {
            // Kept only when git answered for every repository, so a git that did not run or finish is asked again.
            if answered {
                let mut cache = lock(&CACHE);
                for sha in shas {
                    cache.marks.entry((sha.clone(), installed.clone())).or_insert(None);
                }
            }
            return None;
        };
        let mut holds = Some(true);
        for sha in shas {
            match installed_mark(&repo, sha, &installed, &mut marks) {
                Some(false) => holds = Some(false),
                None if holds == Some(true) => holds = None,
                _ => {}
            }
        }
        // The other background thread may have added marks for this build since the copy was taken.
        let mut cache = lock(&CACHE);
        for (key, value) in marks {
            cache.marks.entry(key).or_insert(value);
        }
        holds
    };
    holds.is_some_and(|holds| holds).then(|| (installed.clone(), installed_since(&installed)))
}

/// When the build `installed` was installed: the install record's time when it names that build, else the watched
/// binary's write time, which is the time the next install refresh records.
fn installed_since(installed: &str) -> u64 {
    let recorded = lock(&RECORD)
        .as_ref()
        .filter(|record| record.sha == installed)
        .map(|record| record.at);
    recorded.or_else(install_time).unwrap_or_else(now_ms)
}

/// The distinct git repositories behind a project's folders, one entry per common git folder. The probes of a refresh
/// are kept in `probes`, so a folder or an ancestor that several folders share is looked at once.
fn repos_of(project: &Project, probes: &mut Probes) -> Vec<Repo> {
    let mut seen = BTreeSet::new();
    let mut repos = Vec::new();
    for folder in &project.folders {
        let path = Path::new(folder);
        let Some((gitdir, common)) = git_dirs(path, probes) else {
            continue;
        };
        if !seen.insert(common.clone()) {
            continue;
        }
        repos.push(Repo {
            folder: path.to_path_buf(),
            gitdir,
            common,
        });
    }
    repos
}

/// What a folder holds as its `.git`: nothing, a repository with its git directory and common git directory (both
/// resolved), or a `.git` file that cannot be read, which ends the walk up from a folder.
enum Probe {
    Nothing,
    Repo { gitdir: PathBuf, common: PathBuf },
    Broken,
}

/// The probe of each folder a refresh has looked at, by folder.
type Probes = HashMap<PathBuf, Probe>;

/// The git directory and common git directory of the repository holding `start`, if any.
fn git_dirs(start: &Path, probes: &mut Probes) -> Option<(PathBuf, PathBuf)> {
    for dir in start.ancestors() {
        match probes
            .entry(dir.to_path_buf())
            .or_insert_with(|| probe(dir))
        {
            Probe::Nothing => {}
            Probe::Repo { gitdir, common } => return Some((gitdir.clone(), common.clone())),
            Probe::Broken => return None,
        }
    }
    None
}

/// What `dir` holds as its `.git`, with the git directories resolved: a common folder is resolved once, and a git
/// directory that is the common folder is not resolved again.
fn probe(dir: &Path) -> Probe {
    let dot = dir.join(".git");
    let Ok(meta) = fs::metadata(&dot) else {
        return Probe::Nothing;
    };
    let (gitdir, common) = if meta.is_dir() {
        (dot.clone(), dot)
    } else if meta.is_file() {
        let Ok(text) = fs::read_to_string(&dot) else {
            return Probe::Broken;
        };
        let Some(rest) = text.trim().strip_prefix("gitdir:").map(str::trim) else {
            return Probe::Broken;
        };
        let written = Path::new(rest);
        let gitdir = if written.is_absolute() {
            written.to_path_buf()
        } else {
            dir.join(written)
        };
        let common = match fs::read_to_string(gitdir.join("commondir")) {
            Ok(link) => {
                let written = Path::new(link.trim());
                if written.is_absolute() {
                    written.to_path_buf()
                } else {
                    gitdir.join(written)
                }
            }
            Err(_) => gitdir.clone(),
        };
        (gitdir, common)
    } else {
        return Probe::Nothing;
    };
    let common_resolved = fs::canonicalize(&common).unwrap_or_else(|_| common.clone());
    let gitdir_resolved = if gitdir == common {
        common_resolved.clone()
    } else {
        fs::canonicalize(&gitdir).unwrap_or(gitdir)
    };
    Probe::Repo {
        gitdir: gitdir_resolved,
        common: common_resolved,
    }
}

/// Try the configured update branch first, then the project's conventional refs in their original order.
/// The same full ref names drive history lookup and the loose-file stamp.
fn branch_refs(update: Option<(String, String)>) -> Vec<String> {
    let mut refs = Vec::new();
    if let Some((remote, branch)) = update {
        refs.extend(
            [
                format!("refs/remotes/{remote}/{branch}"),
                format!("refs/heads/{branch}"),
            ]
            .into_iter()
            .filter(|name| is_ref_path(name)),
        );
    }
    for name in [
        "refs/remotes/origin/main",
        "refs/heads/main",
        "refs/remotes/origin/master",
        "refs/heads/master",
        "refs/remotes/origin/HEAD",
    ] {
        if !refs.iter().any(|candidate| candidate == name) {
            refs.push(name.to_owned());
        }
    }
    refs
}

/// Ref file names must not contain a path component that steps outside the Git directory.
fn is_ref_path(name: &str) -> bool {
    name.starts_with("refs/")
        && name.split('/').all(|part| !part.is_empty() && !part.starts_with('.'))
}

/// What the repository's ref files look like now; a change here means git may have something new to say.
fn stamp(repo: &Repo, refs: &[String]) -> Stamp {
    let mut paths = BTreeSet::from([repo.common.join("packed-refs")]);
    for path in std::iter::once(repo.gitdir.join("HEAD"))
        .chain(refs.iter().map(|name| repo.common.join(name)))
    {
        if let Ok(text) = fs::read_to_string(&path)
            && let Some(target) = text.trim().strip_prefix("ref:").map(str::trim)
            && is_ref_path(target)
        {
            paths.insert(repo.common.join(target));
            paths.insert(repo.gitdir.join(target));
        }
        paths.insert(path);
    }
    paths
        .into_iter()
        .map(|path| {
            let mark = match fs::metadata(&path) {
                Ok(meta) => Mark::File {
                    len: meta.len(),
                    modified: meta.modified().ok(),
                    bytes: if meta.len() <= 64 * 1024 {
                        fs::read(&path).ok()
                    } else {
                        None
                    },
                },
                Err(_) => Mark::Missing,
            };
            (path, mark)
        })
        .collect()
}

fn main_branch(repo: &Repo, refs: &[String]) -> Option<String> {
    refs.iter()
        .find(|name| git(repo, &["show-ref", "--verify", "--quiet", name]).is_some())
        .cloned()
}

/// A repository's landed changes today: how many pieces, the newest one's time in milliseconds, the last few names and
/// the landing batches.
struct Counted {
    count: usize,
    latest: u64,
    titles: Vec<String>,
    batches: Vec<Batch>,
}

/// The changelog groups, in the order a batch lists them.
const GROUPS: [&str; 4] = ["New", "Fixed", "Faster", "Behind the scenes"];

/// The group a change without a known type falls in.
const OTHER: &str = "Behind the scenes";

/// Commit subjects that are bookkeeping, not landed work.
const NOISE: [&str; 11] = [
    "Refresh the generated files",
    "Merge the trunk into the gated head",
    "Merge remote-tracking branch",
    "Merge origin/main",
    "Merge the trunk",
    "Record that the merge range",
    "fix(gate):",
    "chore(gate):",
    "changelog:",
    "docs(changelog):",
    "fix: a batch landing refreshes docs/CHANGELOG.md",
];

/// One commit from a git log.
struct Commit {
    sha: String,
    ct: u64,
    parents: Vec<String>,
    subject: String,
    body: String,
    /// The first-parent commit on the main branch that landed this commit: itself, or the trunk merge it came in by.
    landed: String,
    /// For a merge made on the unit branch, the unit's first-parent commits, newest first.
    reverse: Option<Vec<Commit>>,
}

/// How many pieces of work landed on the project's main branch since local midnight, the newest one's time, the last
/// few names, and the landing batches. Each landing is one piece of work, or the `Changelog:` lines it gives.
fn landed_in(
    agent_dir: &Path,
    repo: &Repo,
    refs: &[String],
    installed: Option<&str>,
    marks: &mut Marks,
    transcripts: &OnceCell<work::ShaTranscripts>,
) -> Counted {
    let empty = Counted {
        count: 0,
        latest: 0,
        titles: Vec::new(),
        batches: Vec::new(),
    };
    let Some(branch) = main_branch(repo, refs) else {
        return empty;
    };
    let kept = landings(repo, &branch, None);
    count_landings(agent_dir, repo, installed, marks, &kept, transcripts)
}

/// The changes that reached `tip` since the previous build, or since midnight for today's count.
fn landings(repo: &Repo, tip: &str, previous: Option<&str>) -> Vec<Commit> {
    let chain = |rev: &str| match previous {
        Some(prev) => commits(repo, &["--first-parent", &format!("{prev}..{rev}")]),
        None => commits(repo, &["--first-parent", "--since=midnight", "-n", "300", rev]),
    };
    let mut found = chain(tip);
    // Work landed earlier sits on the second parent of a trunk merge, which `--first-parent` does not walk, so every
    // such merge's side is read too, however deeply the trunk merges are stacked.
    let mut seen: BTreeSet<String> = found.iter().map(|commit| commit.sha.clone()).collect();
    let mut walked: BTreeSet<String> = BTreeSet::new();
    let mut pending: Vec<(String, String)> = trunk_merge_parents(&found);
    while let Some((rev, landed)) = pending.pop() {
        if !walked.insert(rev.clone()) {
            continue;
        }
        let mut side: Vec<Commit> = chain(&rev)
            .into_iter()
            .filter(|commit| seen.insert(commit.sha.clone()))
            .map(|mut commit| {
                commit.landed = landed.clone();
                commit
            })
            .collect();
        pending.extend(trunk_merge_parents(&side));
        found.append(&mut side);
    }
    // Each sha occurs once. Keep a reverse merge's branch on it so the title and the count use the same walk.
    let mut covered = BTreeSet::new();
    found.retain(|commit| !noise(&commit.subject));
    for commit in &mut found {
        let [first, second, ..] = commit.parents.as_slice() else {
            continue;
        };
        // A self-merge names its own first parent. Ancestry alone cannot tell it from a merge onto a main
        // that advanced after the unit branched off.
        let tip = commit.subject.strip_prefix("merge: ")
            .and_then(|text| text.split_once(" onto main ("))
            .and_then(|(_, tail)| tail.split_once(','))
            .map(|(sha, _)| sha);
        if !tip.is_some_and(|sha| sha.len() >= 7 && first.starts_with(sha)) {
            continue;
        }
        let branch = commits(repo, &["--first-parent", &format!("{second}..{first}")]);
        covered.extend(branch.iter().map(|item| item.sha.clone()));
        commit.reverse = Some(branch);
    }
    let mut kept = found;
    kept.retain(|commit| !covered.contains(&commit.sha));
    // Oldest first, so a batch's changes read in the order they landed.
    kept.sort_by(|one, two| one.ct.cmp(&two.ct).then_with(|| one.sha.cmp(&two.sha)));
    kept
}

/// Counts the pieces in the day's landings and gathers them into batches.
fn count_landings(
    agent_dir: &Path,
    repo: &Repo,
    installed: Option<&str>,
    marks: &mut Marks,
    kept: &[Commit],
    transcripts: &OnceCell<work::ShaTranscripts>,
) -> Counted {
    let mut batches: Vec<Batch> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    let mut count = 0usize;
    let mut latest = 0u64;
    // The last commit that landed under a fallback batch key, with its time.
    let mut fallback: Option<(String, u64)> = None;
    for commit in kept {
        let changes = pieces_of(agent_dir, repo, commit, transcripts);
        let at = commit.ct.saturating_mul(1000);
        latest = latest.max(at);
        count += changes.len();
        let mark = installed.and_then(|sha| installed_mark(repo, &commit.landed, sha, marks));
        texts.extend(changes.iter().map(|change| change.text.clone()));
        let key = match named_batch(&commit.subject) {
            Some(key) => {
                fallback = None;
                key
            }
            None => {
                let key = match fallback.take() {
                    Some((key, prev)) if commit.ct.saturating_sub(prev) <= LANDING_GAP => key,
                    _ => format!("land-{}", commit.ct / 900),
                };
                fallback = Some((key.clone(), commit.ct));
                key
            }
        };
        let index = match batches.iter().position(|batch| batch.key == key) {
            Some(index) => index,
            None => {
                batches.push(Batch {
                    key,
                    at: 0,
                    first: at,
                    installed: installed.map(|_| true),
                    changes: Vec::new(),
                    commits: Vec::new(),
                });
                batches.len() - 1
            }
        };
        let batch = &mut batches[index];
        batch.at = batch.at.max(at);
        batch.first = batch.first.min(at);
        batch.installed = batch.installed.map(|all| all && mark == Some(true));
        if !batch.commits.contains(&commit.landed) {
            batch.commits.push(commit.landed.clone());
        }
        batch.changes.extend(changes);
    }
    for batch in &mut batches {
        batch
            .changes
            .sort_by_key(|change| group_index(&change.group));
    }
    batches.sort_by(|one, two| two.at.cmp(&one.at));
    Counted {
        count,
        latest,
        titles: texts.into_iter().rev().take(100).collect(),
        batches,
    }
}

/// The subjects of merges that bring the main line (`origin/main`, the trunk) into a working branch or the gated
/// head, as git and the gate write them.
const TRUNK_MERGES: [&str; 7] = [
    "Merge remote-tracking branch 'origin/main'",
    "Merge origin/main",
    "Merge main ",
    "Merge the trunk",
    "merge: origin/main",
    "merge: main ",
    "merge: the trunk",
];

/// The last parents of the trunk merges in `commits`, whose side chains carry earlier landings, each with the commit
/// that landed the merge.
fn trunk_merge_parents(commits: &[Commit]) -> Vec<(String, String)> {
    commits
        .iter()
        .filter(|commit| {
            commit.parents.len() > 1
                && TRUNK_MERGES
                    .iter()
                    .any(|prefix| commit.subject.starts_with(prefix))
        })
        .filter_map(|commit| Some((commit.parents.last()?.clone(), commit.landed.clone())))
        .collect()
}

/// The commits `git log <args>` lists, newest first, as `commit_of` reads them; empty when git cannot say.
fn commits(repo: &Repo, args: &[&str]) -> Vec<Commit> {
    let mut all = vec!["log", "--format=%H%x09%ct%x09%P%x09%s%x09%b%x1e"];
    all.extend_from_slice(args);
    git(repo, &all)
        .map(|out| out.split('\x1e').filter_map(commit_of).collect())
        .unwrap_or_default()
}

/// A `git log` record from `commits`, or `None` when it is not one.
fn commit_of(record: &str) -> Option<Commit> {
    let mut fields = record.trim().splitn(5, '\t');
    let sha = fields.next()?;
    let ct = fields.next()?.parse().ok()?;
    let parents = fields.next()?;
    let subject = fields.next()?;
    let body = fields.next().unwrap_or("");
    Some(Commit {
        sha: sha.to_owned(),
        ct,
        parents: parents.split_whitespace().map(str::to_owned).collect(),
        subject: subject.to_owned(),
        body: body.to_owned(),
        landed: sha.to_owned(),
        reverse: None,
    })
}

fn noise(subject: &str) -> bool {
    NOISE.iter().any(|prefix| subject.starts_with(*prefix))
}

/// The pieces of work one commit landed, each linked to that commit: one per `Changelog:`
/// line it gives, else one from its subject or, for a merge, from the unit branch it merged.
fn pieces_of(
    agent_dir: &Path,
    repo: &Repo,
    commit: &Commit,
    transcripts: &OnceCell<work::ShaTranscripts>,
) -> Vec<Change> {
    let link = commit_link(repo, &commit.sha);
    let given: Vec<&str> = commit
        .body
        .lines()
        .filter_map(|line| line.trim().strip_prefix("Changelog:"))
        .collect();
    if !given.is_empty() {
        return given
            .into_iter()
            .map(|line| {
                let line = line.trim();
                let (group, text) = match line.split_once('|') {
                    Some((head, rest)) => (token_group(head.trim()), rest.trim()),
                    None => (type_group(&commit.subject), line),
                };
                change(group, text, link.clone(), &commit.subject)
            })
            .collect();
    }
    let merged = commit.parents.len() > 1
        || commit.subject.starts_with("merge:")
        || commit.subject.starts_with("Merge ");
    let (primary, lane) = if merged {
        unit_of(repo, commit)
    } else {
        (commit.subject.clone(), None)
    };
    let sha = match commit.parents.as_slice() {
        [first, _, ..] if commit.reverse.is_some() => first,
        [_, second, ..] => second,
        _ => &commit.sha,
    };
    let text = goal_for(agent_dir, lane.as_deref(), sha, transcripts)
        .unwrap_or_else(|| plain_title(&primary).to_owned());
    vec![change(type_group(&primary), &text, link, &commit.subject)]
}

/// The primary commit of a merged unit and the lane its branch names: the unit branch's first real commit, newest
/// first, and the `lane-<n>` its commit subjects and bodies give. A merge whose branch has no real commit takes the
/// merge's own subject.
fn unit_of(repo: &Repo, commit: &Commit) -> (String, Option<String>) {
    let forward;
    let branch = if let Some(branch) = &commit.reverse {
        branch
    } else {
        forward = match commit.parents.as_slice() {
            [first, second, ..] => commits(repo, &["--no-merges", &format!("{first}..{second}")]),
            [parent] => commits(repo, &["--no-merges", "-n", "3", parent]),
            [] => Vec::new(),
        };
        &forward
    };
    let lane = commit.reverse.as_ref().and_then(|_| lane_in(&commit.subject)).or_else(|| {
        branch
            .iter()
            .flat_map(|item| [item.subject.as_str(), item.body.as_str()])
            .find_map(lane_in)
    });
    let primary = branch
        .iter()
        .find(|commit| !noise(&commit.subject) && !plain_title(&commit.subject).is_empty())
        .map_or_else(
            || fallback_merge(&commit.subject).to_owned(),
            |commit| commit.subject.clone(),
        );
    (primary, lane)
}

/// The `lane-<n>` a text names, `None` when it names none.
fn lane_in(text: &str) -> Option<String> {
    number_after(text, "lane-").map(|digits| format!("lane-{digits}"))
}

/// The brief's goal line of the work a commit landed: the named lane's own session when it names one, else the session
/// of `sha`. `None` when neither gives a goal.
fn goal_for(
    agent_dir: &Path,
    lane: Option<&str>,
    sha: &str,
    transcripts: &OnceCell<work::ShaTranscripts>,
) -> Option<String> {
    let transcript = lane
        .and_then(|lane| work::one_run(agent_dir, lane))
        .and_then(|run| run.transcript)
        .or_else(|| {
            let found = transcripts.get_or_init(|| work::sha_transcripts(agent_dir));
            work::transcript_in(found, sha)
        });
    transcript.and_then(|path| agents::goal_of(Path::new(&path)))
}

/// A merge's subject without its `merge:` or `Merge ` lead, its ` into ...` tail and its trailing ` (...)`.
fn fallback_merge(subject: &str) -> &str {
    let text = subject.trim();
    let text = text
        .strip_prefix("merge:")
        .or_else(|| text.strip_prefix("Merge "))
        .unwrap_or(text)
        .trim();
    let text = text.split_once(" into ").map_or(text, |(head, _)| head);
    match text
        .strip_suffix(')')
        .and_then(|rest| rest.rfind(" (").map(|index| &rest[..index]))
    {
        Some(head) => head.trim_end(),
        None => text,
    }
}

/// One change with its text in the words the list shows. A text with no words falls back to the commit's subject, so
/// every commit that landed gives its line.
fn change(group: &str, text: &str, link: Option<String>, subject: &str) -> Change {
    let mut text = words::summary(text, words::TITLE);
    if text.is_empty() {
        text = words::summary(plain_title(subject), words::TITLE);
    }
    Change {
        group: group.to_owned(),
        text,
        link,
    }
}

/// The changelog group a `Changelog:` token names: New, Feature or feat is New, Fix is Fixed, Faster, Speed or perf is
/// Faster, and anything else is Behind the scenes.
fn token_group(token: &str) -> &'static str {
    match token.to_ascii_lowercase().as_str() {
        "new" | "feature" | "feat" => "New",
        "fix" => "Fixed",
        "faster" | "speed" | "perf" => "Faster",
        _ => OTHER,
    }
}

/// The group of a commit subject by its type prefix: `feat` is New, `fix` Fixed, `perf` Faster, anything else Behind
/// the scenes.
fn type_group(subject: &str) -> &'static str {
    match conventional_type(subject)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("feat") => "New",
        Some("fix") => "Fixed",
        Some("perf") => "Faster",
        _ => OTHER,
    }
}

/// The type of a conventional `type(scope)!: ` subject, without its scope.
fn conventional_type(subject: &str) -> Option<&str> {
    let (head, _) = subject.split_once(':')?;
    let head = head.trim_end_matches('!');
    let kind = head.split_once('(').map_or(head, |(kind, _)| kind);
    (!kind.is_empty() && kind.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        .then_some(kind)
}

fn group_index(group: &str) -> usize {
    GROUPS
        .iter()
        .position(|known| *known == group)
        .unwrap_or(GROUPS.len())
}

/// The batch a commit names: the `fix/lander-…` branch its merge subject names, keyed as `lander-…` with the `fix/`
/// prefix stripped and any `/` turned to `-`, so the key is safe in a post id; else `batch-<n>` or `public-<n>`, else
/// `None`.
fn named_batch(subject: &str) -> Option<String> {
    if let Some(branch) = subject
        .split_once(" into ")
        .and_then(|(_, tail)| tail.split_whitespace().next())
        && branch.starts_with("fix/lander-")
    {
        return Some(branch.strip_prefix("fix/").unwrap_or(branch).replace('/', "-"));
    }
    if let Some(digits) = number_after(subject, "batch-") {
        return Some(format!("batch-{digits}"));
    }
    number_after(subject, "public-").map(|digits| format!("public-{digits}"))
}

/// The digits right after the first `marker` in `text`.
fn number_after(text: &str, marker: &str) -> Option<String> {
    let rest = text.split(marker).nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then_some(digits)
}

/// Whether the commit `sha` is in the installed build `installed`, asked of git once per pair. `None` when git cannot
/// say.
fn installed_mark(repo: &Repo, sha: &str, installed: &str, marks: &mut Marks) -> Option<bool> {
    let key = (sha.to_owned(), installed.to_owned());
    if let Some(known) = marks.get(&key) {
        return *known;
    }
    let known = match git_run(repo, &["merge-base", "--is-ancestor", sha, installed])
        .and_then(|(code, _)| code)
    {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    };
    marks.insert(key, known);
    known
}

/// The web address of a commit in the repository's `origin`, `None` when the origin cannot be read as a web remote.
fn commit_link(repo: &Repo, sha: &str) -> Option<String> {
    remote_base(repo).map(|base| format!("{base}/commit/{sha}"))
}

/// The web address of the repository's `origin`, read once per repository.
fn remote_base(repo: &Repo) -> Option<String> {
    if let Some(known) = lock(&REMOTES).get(&repo.common) {
        return known.clone();
    }
    let base = git(repo, &["remote", "get-url", "origin"]).and_then(|url| web_base(url.trim()));
    lock(&REMOTES).insert(repo.common.clone(), base.clone());
    base
}

/// A git remote as its web address: `git@host:owner/repo.git`, `ssh://git@host/owner/repo` and `https://host/owner/repo`
/// all become `https://host/owner/repo`.
fn web_base(remote: &str) -> Option<String> {
    let remote = remote.trim_end_matches('/');
    let (host, path) = if let Some(rest) = remote
        .strip_prefix("https://")
        .or_else(|| remote.strip_prefix("http://"))
        .or_else(|| remote.strip_prefix("ssh://"))
    {
        let rest = rest.split_once('@').map_or(rest, |(_, after)| after);
        rest.split_once('/')?
    } else {
        let rest = remote.split_once('@').map_or(remote, |(_, after)| after);
        rest.split_once(':')?
    };
    let path = path.strip_suffix(".git").unwrap_or(path).trim_matches('/');
    (!host.is_empty() && !path.is_empty()).then(|| format!("https://{host}/{path}"))
}

/// A commit subject as a reader sees it: without its `type(scope): ` prefix and its trailing ` (#N)` pull request number.
fn plain_title(subject: &str) -> &str {
    let mut title = subject.trim();
    if let Some((head, rest)) = title.split_once(": ") {
        let conventional = !head.is_empty()
            && head.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '!' | '(' | ')' | '/')
            });
        if conventional && !rest.trim().is_empty() {
            title = rest.trim();
        }
    }
    if let Some(index) = title.rfind(" (#") {
        let number = title[index + 3..].strip_suffix(')');
        if number
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        {
            title = title[..index].trim_end();
        }
    }
    title
}

/// The output of a successful `git` run, else `None`.
fn git(repo: &Repo, args: &[&str]) -> Option<String> {
    git_run(repo, args).and_then(|(code, out)| (code == Some(0)).then_some(out))
}

/// Runs `git` in the repository's folder with its exit code and standard output; `None` when it could not run or ran
/// past `GIT_LIMIT`. Output is read while git runs, so a long log cannot fill the pipe and stall.
fn git_run(repo: &Repo, args: &[&str]) -> Option<(Option<i32>, String)> {
    const GIT_POLL_MS: u64 = 10;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(&repo.folder)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut out = String::new();
        stdout.read_to_string(&mut out).map(|_| out)
    });
    let deadline = Instant::now() + GIT_LIMIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(GIT_POLL_MS)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = reader.join().ok()?.ok()?;
    Some((status.code(), out))
}

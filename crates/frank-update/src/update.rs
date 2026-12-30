//! `frank update`: fetch the configured branch, build the installed binaries (`BINARIES`) from it in the dist
//! profile, and swap them into the install directory.
//!
//! The build runs in a detached worktree at `update.worktreeDir`, never in a checkout someone is
//! working in, and its artifacts land in the shared cargo target so the next lane seeded from it
//! starts warm. The worktree path stays the same between runs, which keeps the target's
//! fingerprints valid.

use frank_settings::daemon::DaemonSettings;
use frank_settings::update::UpdateSettings;
use std::collections::{BTreeSet, HashMap};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local};

use frank_settings::Settings;
use frank_fs::path_utils::resolve_under;

use crate::build_inputs::is_build_input;
use crate::uninstall::INSTALL_MARKER;

pub use frank_settings::update::InstallPolicy;

/// The one list of installed binaries, by name. `tools/install.sh` reads the list by the
/// `const BINARIES` line and the `];` that closes it, so rustfmt may split the list across lines.
/// `frank host update` on a peer installs the same list, so it is public.
pub const BINARIES: [&str; 10] = [
    "frank",
    "frank-daemon",
    "frank-panel",
    "frank-chan",
    "frank-factory",
    "frank-remind",
    "frank-omfg",
    "frank-extract",
    "frank-github",
    "frank-print",
];
/// The binary every `frank` command runs: the first of `BINARIES`, named once, so a caller that
/// compares the installed `frank` beside the daemon does not repeat the name as its own literal.
pub const FRANK_BINARY: &str = BINARIES[0];
/// The packages the release build names with `-p`: every package one of `BINARIES` comes from.
/// `frank update` and `frank host update` both build these.
pub const BUILD_PACKAGES: [&str; 6] = [
    "frank-cli",
    "frank-daemon-bin",
    "frank-panel-bin",
    "frank-chan",
    "frank-factory",
    "frank-ext",
];
/// The binaries every kept build holds: the four that were all of BINARIES before frank-factory was added.
/// A build from before a later entry of BINARIES lacks that entry, so a kept build is judged by these four alone.
const KEPT_BINARIES: [&str; 4] = ["frank", "frank-daemon", "frank-panel", "frank-chan"];

/// The binaries `update.signIdentity` signs: all installed binaries (an earlier issue).
pub(crate) const SIGNED_BINARIES: [&str; 10] = ["frank", "frank-daemon", "frank-panel", "frank-chan", "frank-factory",
    "frank-remind", "frank-omfg", "frank-extract", "frank-github", "frank-print"];

/// Where a replaced build is kept: <binDir>/builds/<version>-<sha>/, one directory per build holding the BINARIES it was kept with.
const BUILDS_DIR: &str = "builds";

/// The file in a kept build's directory holding the RFC 3339 time the build was replaced. It is written
/// before the directory takes its name, so every kept build has one.
const REPLACED_AT: &str = "replaced-at";

/// Where an update runs and what it installs, resolved once from settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub repo: PathBuf,
    pub remote: String,
    pub branch: String,
    pub bin_dir: PathBuf,
    pub launcher: PathBuf, // gate-home launcher; resolved from agent dir, never env HOME
    pub worktree: PathBuf,
    pub target: PathBuf,
    pub note: NoteStyle,
    /// The codesign identity the install signs `SIGNED_BINARIES` with. Empty signs them ad hoc on macOS and nothing elsewhere (see `install`).
    pub sign_identity: String,
    /// The daemon directory whose activation.json names the build the daemon last published; frank-daemon.prev is kept against it.
    pub daemon_dir: PathBuf,
    /// Past this build time, in seconds, the update keeps its cargo `--timings` report.
    pub timings_over_secs: u64,
    /// How many replaced builds stay under builds/, from update.keepBuilds. The newest stay; 0 keeps none.
    pub keep_builds: usize,
    /// The build-slot script the dist build runs through, from update.buildScript, relative to the
    /// worktree. An install waits for and holds a slot like the landing gate instead of compiling
    /// uncounted. Empty refuses an update.
    pub build_script: String,
    /// The install script that refreshes the shipped seats, from update.installScript. Empty is a failure that names the key.
    pub install_script: String,
    /// The probe script run after an install, from update.probeScript. Empty runs none.
    pub probe_script: String,
    /// The per-build recorder started after an install, from update.buildMetricsScript. Empty starts none.
    pub build_metrics_script: String,
    /// The worktree files copied into `<binDir>/tools/` under their own names, from update.installedScripts.
    pub installed_scripts: Vec<String>,
}

impl Update {
    /// Where the change note for an install from this update reads its units from.
    pub fn note_source(&self) -> NoteSource {
        NoteSource {
            repo: self.repo.clone(),
            style: self.note.clone(),
        }
    }
}

/// How a change note lists the landed units, resolved once from the `update.note*` keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteStyle {
    /// Most commit subjects listed under one unit. 0 lists the unit names only.
    pub commits: usize,
    /// A subject that starts with one of these is left out of a unit's list and of its count.
    pub skip_subjects: Vec<String>,
    /// The directory of the repo whose files name a unit. Empty names none.
    pub name_dir: String,
}

impl NoteStyle {
    pub fn from_settings(settings: &Settings) -> Self {
        let update = settings.get::<UpdateSettings>();
        Self {
            commits: update.note_commits,
            skip_subjects: update
                .note_skip_subjects
                .iter()
                .filter(|prefix| !prefix.is_empty())
                .cloned()
                .collect(),
            name_dir: update.note_name_dir.trim().trim_matches('/').to_string(),
        }
    }
}

/// The checkout a change note reads its landed units from, and how it lists them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteSource {
    pub repo: PathBuf,
    pub style: NoteStyle,
}

/// What an install reports about itself: the whole `frank <version> (<sha>)` line and its sha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub line: String,
    pub sha: String,
}

/// What a fetch found: the branch's commit, the installed build, and how far apart they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    /// The short sha of `update.remote`/`update.branch` after the fetch.
    pub sha: String,
    /// The `frank` already installed, when one is and it answers `--version`.
    pub installed: Option<Installed>,
    /// Commits from the installed build to the fetched one, when both resolve here.
    pub behind: Option<usize>,
}

impl Fetched {
    /// Whether a run has anything to install.
    pub fn stale(&self) -> bool {
        self.installed.as_ref().map(|old| old.sha.as_str()) != Some(self.sha.as_str())
    }
}

/// Whether the commits from `from` to `to` change a build input (see `is_build_input`).
/// An error from git means the caller builds (fail closed).
pub fn build_inputs_changed(update: &Update, from: &str, to: &str) -> Result<bool> {
    // A build from a dirty tree is not the commit it names, so rebuild.
    if strip_dirty(from) != from {
        return Ok(true);
    }
    // `--no-renames` so a file moved out of crates/ still counts. `-z` so git prints paths raw: without it git quotes
    // non-ASCII and special paths, and a quoted name would match no build input.
    let names = git_text(&update.repo, &["diff", "-z", "--no-renames", "--name-only", from, to, "--"])?;
    // An install payload (update.installedScripts, update.installScript, tools/launcher/) builds nothing, but the install
    // writes or copies it, so a change to one is an install: a launcher-only change must reach PATH without a new binary.
    Ok(names.split('\0').filter(|p| !p.is_empty()).any(|p| {
        is_build_input(p)
            || p.starts_with("tools/launcher/")
            || update.installed_scripts.iter().any(|s| s == p)
            || update.install_script == p
    }))
}

/// Resolves the update paths. An empty `update.repo` is refused here rather than later, because
/// every later step needs it.
pub fn resolve(settings: &Settings, agent_dir: &Path) -> Result<Update> {
    let update = &settings.get::<UpdateSettings>();
    if update.repo.trim().is_empty() {
        bail!("{}", empty_repo_message(settings, agent_dir));
    }
    let repo = resolve_under(agent_dir, update.repo.trim(), "", "update.repo")?;
    if !repo.is_dir() {
        bail!("update.repo {} is not a directory", repo.display());
    }
    let inside = git(&repo, &["rev-parse", "--is-inside-work-tree"])?;
    if !inside.status.success() || String::from_utf8_lossy(&inside.stdout).trim() != "true" {
        bail!(
            "update.repo {} is not inside a git worktree",
            repo.display()
        );
    }
    let dirs = install_dirs(settings, agent_dir)?;
    let worktree = worktree_dir(settings, agent_dir)?;
    let target = target_dir(settings, agent_dir, &worktree)?;
    Ok(Update {
        daemon_dir: dirs.daemon_dir,
        keep_builds: dirs.keep_builds,
        repo,
        remote: update.remote.trim().to_string(),
        branch: update.branch.trim().to_string(),
        bin_dir: dirs.bin_dir,
        launcher: frank_settings::gate::home(settings, agent_dir)?.join(".local/bin/frank"),
        worktree,
        target,
        note: NoteStyle::from_settings(settings),
        sign_identity: update.sign_identity.trim().to_string(),
        timings_over_secs: update.timings_over_secs,
        build_script: update.build_script.trim().to_string(),
        install_script: update.install_script.trim().to_string(),
        probe_script: update.probe_script.trim().to_string(),
        build_metrics_script: update.build_metrics_script.trim().to_string(),
        installed_scripts: update.installed_scripts.clone(),
    })
}

/// The refusal for an empty `update.repo`, told for the install kind the marker in the bin dir records. A clone build
/// writes a `source <checkout>` line (tools/install.sh), so its instruction can name that clone. An archive install has no
/// checkout to build from, so it is told to rerun `tools/install.sh --prebuilt` with newer binaries, with the same `--prefix DIR`
/// it was installed with. No marker keeps the clone text. The marker read is the running install's: the prefix the running
/// binary lives in, then `update.binDir`. A marker that cannot be read keeps the clone text, which names `update.repo`.
fn empty_repo_message(settings: &Settings, agent_dir: &Path) -> String {
    const CLONE: &str = "update.repo is empty: frank update is not set up on this install. To update, run git pull and then tools/install.sh in the Frank clone you installed from, with the same --prefix DIR you installed with if you used one";
    let bin_dir = match install_dirs(settings, agent_dir) {
        Ok(dirs) => dirs.bin_dir,
        Err(error) => return format!("{CLONE}. The install marker was not read: {error:#}"),
    };
    let mut dirs = Vec::new();
    if let Some(prefix) = running_prefix() {
        dirs.push(prefix);
    }
    dirs.push(bin_dir);
    let text = match read_install_marker(&dirs) {
        Ok(Some(text)) => text,
        Ok(None) => return CLONE.to_string(),
        Err(error) => return format!("{CLONE}. The install marker was not read: {error}"),
    };
    if text.lines().any(|line| line.starts_with("source ")) {
        return CLONE.to_string();
    }
    "update.repo is empty: frank update has no checkout to build from on this install, because it came from a prebuilt archive. To get newer programs, run tools/install.sh --prebuilt again with the newer archive, with the same --prefix DIR you installed with if you used one, then frank daemon reload".to_string()
}

/// The prefix the running `frank` was installed into. On Linux the executable resolves into
/// `<prefix>/.frank-install/generations/<id>/`; elsewhere it is the folder the binary was run from.
fn running_prefix() -> Option<PathBuf> {
    let dir = env::current_exe().ok()?.parent()?.to_path_buf();
    if let Some(generations) = dir.parent()
        && let Some(install) = generations.parent()
        && generations.file_name() == Some(OsStr::new(crate::generations::GENERATIONS_DIR))
        && install.file_name() == Some(OsStr::new(crate::generations::INSTALL_ROOT))
    {
        return install.parent().map(Path::to_path_buf);
    }
    Some(dir)
}

/// The text of the first `.frank-installed` marker in `dirs` that exists. `Ok(None)` when none does.
fn read_install_marker(dirs: &[PathBuf]) -> std::io::Result<Option<String>> {
    for dir in dirs {
        match fs::read_to_string(dir.join(INSTALL_MARKER)) {
            Ok(text) => return Ok(Some(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Where an install puts its files and how many replaced builds it keeps, resolved from settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallDirs {
    pub bin_dir: PathBuf,
    pub daemon_dir: PathBuf,
    pub keep_builds: usize,
}

/// Resolves the install directories. Needs no update repo or git, so `rollback` can run from it.
pub fn install_dirs(settings: &Settings, agent_dir: &Path) -> Result<InstallDirs> {
    let update = &settings.get::<UpdateSettings>();
    Ok(InstallDirs {
        bin_dir: resolve_under(
            agent_dir,
            &frank_settings::gate::derived_value(settings, "update.binDir"),
            "",
            "update.binDir",
        )?,
        daemon_dir: resolve_under(
            agent_dir,
            &settings.get::<DaemonSettings>().dir,
            "daemon",
            "daemon.dir",
        )?,
        keep_builds: update.keep_builds,
    })
}

/// The update worktree: the detached checkout `frank update` builds from, at the installed
/// build's commit. The daemon reads relative tool scripts (lanes.retroScript) from here.
pub fn worktree_dir(settings: &Settings, agent_dir: &Path) -> Result<PathBuf> {
    let update = &settings.get::<UpdateSettings>();
    if update.worktree_dir.trim().is_empty() {
        Ok(agent_dir.join("update").join("wt"))
    } else {
        resolve_under(agent_dir, update.worktree_dir.trim(), "", "update.worktreeDir")
    }
}

/// A build kept under builds/. `replaced` is when an install or a rollback displaced it: the time
/// `keep_replaced` wrote into its directory. It is not a binary's mtime, which a copy may carry from its source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptBuild {
    pub version: String,
    pub sha: String,
    pub dir: PathBuf,
    pub replaced: DateTime<Local>,
}

/// The builds kept under `bin_dir/builds/`, newest replaced first. Staging dirs of an install that did
/// not finish start with '.' and are skipped.
pub fn kept_builds(bin_dir: &Path) -> Result<Vec<KeptBuild>> {
    let root = bin_dir.join(BUILDS_DIR);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", root.display())),
    };
    let mut builds = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", root.display()))?;
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let dir = entry.path();
        // Staging dirs start with '.'. A file, or a directory without the kept binaries, is not a kept build.
        if name.starts_with('.') || !holds_kept_binaries(&dir) {
            continue;
        }
        // The version has no '-', so the first one splits the name; the sha may end in `-dirty`.
        let Some((version, sha)) = name.split_once('-') else {
            continue;
        };
        let marker = dir.join(REPLACED_AT);
        let text =
            fs::read_to_string(&marker).with_context(|| format!("read {}", marker.display()))?;
        let replaced = DateTime::parse_from_rfc3339(text.trim())
            .with_context(|| format!("parse {}", marker.display()))?;
        builds.push(KeptBuild {
            version: version.to_string(),
            sha: sha.to_string(),
            dir,
            replaced: replaced.with_timezone(&Local),
        });
    }
    builds.sort_by(|a, b| b.replaced.cmp(&a.replaced).then_with(|| a.dir.cmp(&b.dir)));
    Ok(builds)
}

/// Fetches `remote`/`branch` and reports where the install stands against it.
pub fn fetch(update: &Update) -> Result<Fetched> {
    if update.remote.is_empty() {
        bail!("update.remote is empty; set update.remote to the remote to fetch");
    }
    if update.branch.is_empty() {
        bail!("update.branch is empty; set update.branch to the branch to build");
    }
    let fetched = git(
        &update.repo,
        &["fetch", "--quiet", &update.remote, &update.branch],
    )?;
    if !fetched.status.success() {
        bail!(
            "fetch {} {} in {} failed: {}",
            update.remote,
            update.branch,
            update.repo.display(),
            stderr_of(&fetched)
        );
    }
    // Land tags are the patch count. A remote with none must not fail the install.
    let _ = git(
        &update.repo,
        &[
            "fetch",
            "--quiet",
            &update.remote,
            "refs/tags/land/*:refs/tags/land/*",
        ],
    );
    let reference = format!("{}/{}", update.remote, update.branch);
    let sha = git_text(&update.repo, &["rev-parse", "--short=8", &reference])?;
    let installed = installed(&update.bin_dir).ok();
    let distance = installed
        .as_ref()
        .filter(|old| old.sha != sha)
        .and_then(|old| behind(&update.repo, &old.sha, &sha));
    Ok(Fetched {
        sha,
        installed,
        behind: distance,
    })
}

/// Resolves `sha` to a full commit sha and requires it to be an ancestor of `remote`/`branch` (whose short sha is `head`),
/// so `--sha` never builds a commit the update branch does not hold. Builds and installs nothing.
pub fn pinned(update: &Update, sha: &str, head: &str) -> Result<String> {
    let spec = format!("{sha}^{{commit}}");
    let resolved = git(&update.repo, &["rev-parse", "--verify", "--quiet", &spec])?;
    let full = String::from_utf8_lossy(&resolved.stdout).trim().to_string();
    if !resolved.status.success() || full.is_empty() {
        bail!(
            "{sha} does not resolve to a commit in {}; nothing was built or installed",
            update.repo.display()
        );
    }
    let reference = format!("{}/{}", update.remote, update.branch);
    let ancestor = git(&update.repo, &["merge-base", "--is-ancestor", &full, &reference])?;
    if !ancestor.status.success() {
        bail!("{full} is not an ancestor of {reference} ({head}); nothing was built or installed");
    }
    git_text(&update.repo, &["rev-parse", "--short=8", &full])
}

/// Runs the dist build of the installed binaries (`BINARIES`) in the update worktree, into the shared cargo
/// target. The commit's sha is embedded, so the installed binary reports what it was built from.
/// The build runs through the worktree's `tools/build-slot.sh` as holder `update` at high
/// priority, on `build.remote.machine` when the remote route is on, like every build; the
/// binaries come back into `update.target/dist`, where `install` reads them. The slot is released
/// before `install` copies anything. Incremental stays off, as in
/// the landing gate: the script defaults it on, and an installed binary is a plain dist build.
pub fn build(update: &Update, sha: &str, previous: &str) -> Result<()> {
    if update.build_script.is_empty() {
        bail!(
            "update.buildScript is empty: name the build-slot script `frank update` builds through"
        );
    }
    prepare_worktree(update, sha)?;
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    check_lock(update, &cargo, sha)?;
    let slot = update.worktree.join(&update.build_script);
    let mut command = Command::new(&slot);
    // env_remove: `frank update` IS the installer — build-slot.sh refuses holder `update` to a lane
    // (FRANK_LANE_DAEMON_SOCKET set on every lane tool process), so clear it or a lane-run update fails.
    // One persistent holder for all update builds: a per-sha holder mints a fresh remote
    // target dir every run, so every dist build recompiles ~400 dep crates cold
    // (builds.tsv 2026-11-22: six update-class builds at 1,995-2,599 s each). The sha is
    // still recorded by the build row; the holder only names the cache dir.
    command
        .arg("update")
        .arg(&cargo)
        .args(["build", "--profile", "dist", "--locked", "--timings"])
        .args(BUILD_PACKAGES.iter().flat_map(|package| ["-p", *package]))
        .current_dir(&update.worktree)
        .env_remove("FRANK_LANE_DAEMON_SOCKET")
        .env("BUILD_PRIORITY", "high")
        .env("CARGO_INCREMENTAL", "0")
        .env("CARGO_TARGET_DIR", &update.target)
        .env("FRANK_BUILD_SHA", sha)
        .env("FRANK_BUILD_PREV_SHA", previous)
        // frank update installs all of `BINARIES`, so the copy-back must not follow build.remote.copyBackBins.
        .env("BUILD_SLOT_COPY_BACK", BINARIES.join(" "));
    let started = Instant::now();
    let status = command
        .status()
        .with_context(|| format!("could not run {}", slot.display()))?;
    // A slow successful build keeps its report, copied out before drop_timings removes the dir. A
    // failed build keeps none. A keep error returns before the drop, so the report stays for a look.
    if status.success() && started.elapsed() > Duration::from_secs(update.timings_over_secs) {
        keep_timings(update, sha)?;
    }
    let dropped = drop_timings(update);
    if !status.success() {
        // The build's own failure is the error to report; a cleanup error is added to it as context.
        let failed = format!(
            "build failed: {} {cargo} build exited {}",
            update.build_script,
            describe(status)
        );
        return match dropped {
            Ok(()) => bail!(failed),
            Err(error) => Err(error.context(failed)),
        };
    }
    dropped
}

/// The report of a slow update build, copied beside the target before `drop_timings` removes the
/// target's copy of it.
fn keep_timings(update: &Update, sha: &str) -> Result<()> {
    let report = update
        .target
        .join("cargo-timings")
        .join("cargo-timing.html");
    if !report.is_file() {
        // A build that compiled nothing may write no report, and then there is nothing to keep.
        return Ok(());
    }
    let kept = update.target.with_file_name(format!(
        "{}-timing-{sha}.html",
        update
            .target
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
    ));
    fs::copy(&report, &kept)
        .with_context(|| format!("keep the cargo timings report in {}", kept.display()))?;
    Ok(())
}

/// Removes the cargo `--timings` reports the build left in the warm target. Cargo adds a dated
/// `cargo-timing-<stamp>-<hash>.html` per build and never removes an older one, so every install
/// would leave one more. A slow build's report is copied out by `keep_timings` before this runs.
fn drop_timings(update: &Update) -> Result<()> {
    let dir = update.target.join("cargo-timings");
    match fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("remove the cargo timings in {}", dir.display()))
        }
    }
}

/// Refuses a `Cargo.lock` that does not match the manifests at `sha`, before the build. The build runs
/// with `--locked`, which fails too, but only after a resolve and with no word on the dependency. So the
/// check names it: a `cargo metadata` rewrites the lock, the diff of that rewrite names each
/// edge it adds, and the committed lock is restored before the error is returned. Cargo's dry run does
/// not serve here: it names new packages but prints nothing for an edge to a package the lock holds.
/// Not `--offline`: cargo then fails on any crate the local cache lacks, though the lock is right.
fn check_lock(update: &Update, cargo: &str, sha: &str) -> Result<()> {
    let locked = Command::new(cargo)
        .args(["metadata", "--locked", "--format-version", "1"])
        .current_dir(&update.worktree)
        .stdout(Stdio::null())
        .output()
        .with_context(|| {
            format!(
                "could not run {cargo} metadata in {}",
                update.worktree.display()
            )
        })?;
    if locked.status.success() {
        return Ok(());
    }
    let reason = String::from_utf8_lossy(&locked.stderr)
        .lines()
        .next()
        .unwrap_or("cargo metadata --locked failed")
        .trim()
        .to_string();
    let rewrite = Command::new(cargo)
        .args(["metadata", "--format-version", "1"])
        .current_dir(&update.worktree)
        .stdout(Stdio::null())
        .output()
        .with_context(|| {
            format!(
                "could not run {cargo} metadata in {}",
                update.worktree.display()
            )
        })?;
    let would = if rewrite.status.success() {
        let lock = fs::read_to_string(update.worktree.join("Cargo.lock")).unwrap_or_default();
        let diff = git(
            &update.worktree,
            &["diff", "--unified=0", "--", "Cargo.lock"],
        )
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default();
        let added = lock_additions(&diff, &lock);
        if added.is_empty() {
            "cargo names no edge in the rewrite".to_string()
        } else {
            format!("the lock lacks: {}", added.join("; "))
        }
    } else {
        let why = String::from_utf8_lossy(&rewrite.stderr)
            .lines()
            .next()
            .unwrap_or("cargo failed")
            .trim()
            .to_string();
        format!("cargo could not rewrite the lock: {why}")
    };
    // The refusal leaves the worktree as the commit has it, so the rewritten lock goes back.
    let restore = match git(
        &update.worktree,
        &["checkout", "--quiet", "--", "Cargo.lock"],
    ) {
        Ok(out) if out.status.success() => String::new(),
        Ok(out) => format!(
            " The rewritten lock was not restored: git checkout failed: {}. The update worktree keeps it until the next update resets that worktree.",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .unwrap_or("no message")
                .trim()
        ),
        Err(e) => format!(
            " The rewritten lock was not restored: {e:#}. The update worktree keeps it until the next update resets that worktree."
        ),
    };
    bail!(
        "Cargo.lock in {} does not match its manifests at {sha}: {reason}. {would}. Commit the lock cargo writes for that commit; frank update builds with --locked.{restore}",
        update.worktree.display()
    )
}

/// The edges and packages a `git diff --unified=0` of `Cargo.lock` adds, as `<package> needs <dependency>`
/// or `adds package <name>`. A hunk header's new-side line number locates each added line in the rewritten
/// `lock`, and the package it belongs to is the last `name = ` line above it.
fn lock_additions(diff: &str, lock: &str) -> Vec<String> {
    let lines: Vec<&str> = lock.lines().collect();
    let mut added_lines = Vec::new();
    let mut next = 0usize;
    for line in diff.lines() {
        if line.starts_with("@@") {
            next = line
                .split_whitespace()
                .find_map(|span| span.strip_prefix('+'))
                .and_then(|span| span.split(',').next())
                .and_then(|number| number.parse().ok())
                .unwrap_or(0);
            continue;
        }
        if line.starts_with("+++") {
            continue;
        }
        if let Some(text) = line.strip_prefix('+') {
            added_lines.push((next, text.trim()));
            next += 1;
        }
    }
    added_lines
        .into_iter()
        .filter_map(|(number, text)| {
            if let Some(name) = text.strip_prefix("name = ") {
                return Some(format!("adds package {}", name.trim_matches('"')));
            }
            if !text.starts_with('"') {
                return None;
            }
            let owner = lines
                .get(..number.saturating_sub(1))?
                .iter()
                .rev()
                .find_map(|above| above.strip_prefix("name = "))
                .map(|name| name.trim_matches('"'))
                .unwrap_or("?");
            Some(format!(
                "{owner} needs {}",
                text.trim_end_matches(',').trim_matches('"')
            ))
        })
        .collect()
}

/// Stages the built binaries as a new generation under `.frank-install/generations/` and publishes it (`swap`), so
/// a failed stage leaves the live generation as it was. `<name>.prev` points at the generation a replacement displaces,
/// and only a live `frank-daemon` the daemon last published rotates into it, so the rollback target stays a build the
/// daemon ran. The generation also takes `update.installedScripts` into its `tools/`.
/// The replaced build is kept under builds/ and the newest update.keepBuilds of them stay.
/// Refuses, before any swap, a dist directory whose binaries are not stamped `built_sha`, the sha this run built.
/// Returns what the installed `frank` reports about itself.
pub fn install(update: &Update, built_sha: &str) -> Result<Installed> {
    let from = update.target.join("dist");
    for name in BINARIES {
        let built = from.join(name);
        if !built.is_file() {
            bail!(
                "{} is missing; the build did not produce {name}",
                built.display()
            );
        }
    }
    check_stamps(&from, built_sha)?;
    // Empty identity on macOS: ad hoc sign with a stable `--identifier` (sign_copy); rollback passes "" unchanged.
    let identity: &str = if update.sign_identity.is_empty() && cfg!(target_os = "macos") { "-" } else { &update.sign_identity };
    let new = swap(
        &update.bin_dir,
        &update.daemon_dir,
        update.keep_builds,
        &from,
        identity,
        Some((&update.worktree, &update.installed_scripts)),
    )?;
    if let Err(error) = seed_shipped(update) {
        eprintln!("frank: warning: {error:#}");
    }
    Ok(new)
}

/// Whether two build shas name the same commit: equal, or one a prefix of the other at least 8 characters long.
/// Git grows an abbreviation when 8 characters are ambiguous, so a prefix comparison keeps the published width
/// and still separates `47ac849ad` from `47ac849a8`.
fn same_build(a: &str, b: &str) -> bool {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    !short.is_empty() && (short == long || (short.len() >= 8 && long.starts_with(short)))
}

/// Refuses a build whose stamped binaries disagree on the build sha. frank, frank-daemon, frank-panel and
/// frank-chan are stamped from one tree, so each must print frank's sha; a binary that prints another sha
/// is a stale or foreign build and `swap` would install it beside the others. Each stamped sha must also equal
/// `built_sha`, the sha this run built: a dist directory left by an older build agrees with itself and
/// still is not what the run built. A binary that prints no sha is not stamped and is not compared. Runs before
/// `swap` copies anything, so a refusal leaves the install as it was.
fn check_stamps(from: &Path, built_sha: &str) -> Result<()> {
    let expected = version_sha(&from.join(KEPT_BINARIES[0])).map_err(anyhow::Error::msg)?;
    if !same_build(&expected, built_sha) {
        bail!(
            "{}: the dist directory holds {expected} but this run built {built_sha}; nothing was installed",
            KEPT_BINARIES[0]
        );
    }
    let mut mixed = Vec::new();
    for name in BINARIES {
        let Ok(line) = version_line(&from.join(name)) else {
            continue;
        };
        let Some(sha) = build_sha(&line) else {
            continue;
        };
        if sha != expected {
            mixed.push(format!("{name} {sha}"));
        }
    }
    if !mixed.is_empty() {
        bail!(
            "the build is mixed: frank is {expected} but these differ (name sha): {}; nothing was installed",
            mixed.join(", ")
        );
    }
    Ok(())
}

/// Runs the worktree's install script with `--seed-only` for update.binDir: it refreshes the installed
/// seed from the worktree's `assets/` and runs `frank init`, which copies the shipped seats, briefs and
/// base profile the agent directory lacks. The build is installed already, so a failure is a warning.
/// An empty `update.installScript` is a failure that names the key.
fn seed_shipped(update: &Update) -> Result<()> {
    if update.install_script.is_empty() {
        bail!(
            "update.installScript is empty, so the shipped seats were not seeded; set update.installScript to the install script"
        );
    }
    let script = update.worktree.join(&update.install_script);
    let out = Command::new("bash")
        .arg(&script)
        .arg("--seed-only")
        .arg("--prefix")
        .arg(&update.bin_dir)
        .current_dir(&update.worktree)
        .output()
        .with_context(|| format!("run {} --seed-only", script.display()))?;
    if !out.status.success() {
        bail!(
            "{} --seed-only failed: {}",
            script.display(),
            stderr_of(&out)
        );
    }
    Ok(())
}

/// Installs the binaries `from` holds as a new generation. `scripts` is the worktree and the files of it
/// (`update.installedScripts`) that go into the generation's `tools/`; `None` takes none. The generation is staged,
/// `NAME.prev` is pointed at the generation it displaces where `rotates_prev` allows, the generation is published as
/// `current`, and the entries follow it. Keeps the build it replaces when `keep_builds` is set, then prunes kept builds past that count.
fn swap(
    bin_dir: &Path,
    daemon_dir: &Path,
    keep_builds: usize,
    from: &Path,
    sign_identity: &str,
    scripts: Option<(&Path, &[String])>,
) -> Result<Installed> {
    fs::create_dir_all(bin_dir)
        .with_context(|| format!("create update.binDir {}", bin_dir.display()))?;
    // One writer per prefix: the lock is held from reading `current` through publish and the
    // generation prune `publish` runs, so two writers cannot prune each other's generation.
    // Held in `_writer_lock` until `swap` returns; `publish` and `convert_flat` take no lock, so
    // there is no re-acquire. `tools/install.sh` does not take it (see `WRITER_LOCK`).
    let _writer_lock = crate::generations::take_writer_lock(bin_dir)?;
    let generations = bin_dir
        .join(crate::generations::INSTALL_ROOT)
        .join(crate::generations::GENERATIONS_DIR);
    fs::create_dir_all(&generations)
        .with_context(|| format!("create {}", generations.display()))?;
    // Stage the candidate before converting a flat install: if staging fails, the flat
    // layout is untouched and still serving. stage_generation reads a flat install's trees
    // from bin_dir itself, and `previous` is read after the conversion below, so converting
    // late changes nothing the candidate holds.
    let convert_flat = crate::generations::current_generation(bin_dir).is_none()
        && crate::generations::is_flat_install(bin_dir);
    let id = crate::generations::generation_id();
    let staging = generations.join(format!(".{id}.new"));
    if let Err(error) =
        crate::generations::stage_generation(&staging, bin_dir, from, sign_identity, scripts)
    {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    if convert_flat {
        if let Err(error) = crate::generations::convert_flat(bin_dir, &[&staging]) {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
    }
    let previous = crate::generations::current_generation(bin_dir);
    if keep_builds > 0 {
        keep_replaced(bin_dir);
    }
    let generations_link = Path::new(crate::generations::INSTALL_ROOT)
        .join(crate::generations::GENERATIONS_DIR);
    for name in BINARIES {
        let live = bin_dir.join(name);
        if let Some(old) = previous.as_deref()
            && live.exists()
            && rotates_prev(daemon_dir, name, &live)
        {
            crate::generations::replace_link(
                &bin_dir.join(format!("{name}.prev")),
                &generations_link.join(old).join(name),
            )?;
        }
    }
    crate::generations::publish(bin_dir, &staging, &id, previous.as_deref(), &[])?;
    let new = installed(bin_dir)
        .with_context(|| format!("run {} --version", bin_dir.join("frank").display()))?;
    // The build now live is not kept: its directory would hold the same binaries as the live ones.
    if let Some(name) = kept_name(&new.line) {
        let dir = bin_dir.join(BUILDS_DIR).join(name);
        if dir.exists()
            && let Err(error) = fs::remove_dir_all(&dir)
        {
            eprintln!(
                "frank: warning: remove kept build {}: {error}",
                dir.display()
            );
        }
    }
    prune(bin_dir, keep_builds);
    Ok(new)
}

/// Installs the kept `build` through the same staged rename `install` uses, keeps the build it replaces,
/// and runs no scripts or capacity job. A kept build holds the binaries it was kept with; a build from before
/// a binary existed removes the installed one, since that build has none; the build it replaces keeps
/// its own. Signing is empty because the kept copies were signed when they were live.
pub fn rollback(dirs: &InstallDirs, build: &KeptBuild) -> Result<Installed> {
    swap(
        &dirs.bin_dir,
        &dirs.daemon_dir,
        dirs.keep_builds,
        &build.dir,
        "",
        None,
    )
}

/// How many times `staged_frank_runs` tries a staged frank the kernel answers ETXTBSY to, and the wait between tries.
const STAGED_RUN_TRIES: u32 = 50;
const STAGED_RUN_WAIT: Duration = Duration::from_millis(10);

/// Runs the staged frank's `--version`, so a build that does not run never reaches a rename. Another thread's
/// fork can hold the file this process has just written open for writing until its child execs, and execve
/// then fails with ETXTBSY for a moment, so only that error is retried.
pub(crate) fn staged_frank_runs(copy: &Path) -> Result<()> {
    let mut tries = 1;
    loop {
        match Command::new(copy)
            .arg("--version")
            .stdin(Stdio::null())
            .output()
        {
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => bail!(
                "the staged frank does not run: {} --version {}",
                copy.display(),
                describe(output.status)
            ),
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && tries < STAGED_RUN_TRIES =>
            {
                tries += 1;
                std::thread::sleep(STAGED_RUN_WAIT);
            }
            Err(error) => bail!(
                "the staged frank does not run: could not run {}: {error}",
                copy.display()
            ),
        }
    }
}

/// The `builds/` name a `frank <version> (<sha>)` line is kept under, `<version>-<sha>`. `None` when the
/// line has no version or sha, or one would not be a single path component.
fn kept_name(line: &str) -> Option<String> {
    let version = line.split_whitespace().nth(1)?;
    let sha = build_sha(line)?;
    if version.is_empty()
        || sha.is_empty()
        || version.contains('-')
        || version.contains('/')
        || sha.contains('/')
    {
        return None;
    }
    Some(format!("{version}-{sha}"))
}

/// Whether `dir` holds KEPT_BINARIES, which every kept build holds. This is what makes a directory a kept
/// build, for the listing, the prune and the live set `keep_replaced` keeps.
fn holds_kept_binaries(dir: &Path) -> bool {
    KEPT_BINARIES.iter().all(|name| dir.join(name).is_file())
}

/// Keeps the build `bin_dir` holds before an install replaces it, under `builds/<version>-<sha>/`, and writes
/// the time it was replaced into it (`REPLACED_AT`). The build is read from the generation `current` names, not
/// through the names in `bin_dir`: a peer `frank host update` moved from a flat bin dir keeps its old `assets`,
/// `pages` and `tools` there as real folders, which are not the live build's. An install with no `current` is read
/// from `bin_dir`. The binaries are copies, not hard links: a hard link shares
/// the live file's inode, so an in-place rewrite of the live binary (a codesign run) would break the kept build's
/// signature (#682; tests/lanes/scratch.sh `scratch_copy`). `fs::copy` is an APFS clone on macOS. Best effort: a
/// failure warns and never fails the install.
fn keep_replaced(bin_dir: &Path) {
    let live = match crate::generations::current_generation(bin_dir) {
        Some(id) => bin_dir
            .join(crate::generations::INSTALL_ROOT)
            .join(crate::generations::GENERATIONS_DIR)
            .join(id),
        None => bin_dir.to_path_buf(),
    };
    if !holds_kept_binaries(&live) {
        return;
    }
    let line = match version_line(&live.join("frank")) {
        Ok(line) => line,
        Err(error) => {
            eprintln!("frank: warning: the replaced build is not kept: {error}");
            return;
        }
    };
    let Some(name) = kept_name(&line) else {
        eprintln!(
            "frank: warning: the replaced build's version line is not a kept build name: {line}"
        );
        return;
    };
    // The daemon reloads on its own and replaces only frank-daemon, so the live set can hold two builds. Those
    // are not one build, and the name above describes only frank.
    if version_sha(&live.join("frank-daemon")).ok() != build_sha(&line) {
        eprintln!(
            "frank: warning: the replaced build is not kept: frank-daemon is not the build frank runs ({line})"
        );
        return;
    }
    let builds = bin_dir.join(BUILDS_DIR);
    let kept = builds.join(&name);
    if kept.exists() {
        return;
    }
    let staging = builds.join(format!(".{name}.{}.new", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        fs::create_dir_all(&builds)?;
        fs::create_dir(&staging)?;
        for binary in BINARIES
            .into_iter()
            .filter(|binary| live.join(binary).is_file())
        {
            fs::copy(live.join(binary), staging.join(binary))?;
        }
        // Trees are hard links with a copy as fallback: nothing rewrites an asset in place, so a shared inode is safe.
        for tree in crate::generations::TREES
            .into_iter()
            .filter(|tree| live.join(tree).is_dir())
        {
            crate::generations::copy_tree(
                &live.join(tree),
                &staging.join(tree),
                crate::generations::link_or_copy,
            )?;
        }
        fs::write(staging.join(REPLACED_AT), Local::now().to_rfc3339())?;
        fs::rename(&staging, &kept)
    })();
    if let Err(error) = result {
        eprintln!("frank: warning: the replaced build is not kept: {error}");
        let _ = fs::remove_dir_all(&staging);
    }
}

/// Removes the kept builds past the newest `keep_builds`. Only a directory that `holds_kept_binaries` is
/// counted or removed; every other entry under builds/ is left alone. Warnings only: a failed removal never
/// fails an install.
fn prune(bin_dir: &Path, keep_builds: usize) {
    match kept_builds(bin_dir) {
        Ok(builds) => {
            for build in builds.iter().skip(keep_builds) {
                if let Err(error) = fs::remove_dir_all(&build.dir) {
                    eprintln!(
                        "frank: warning: remove kept build {}: {error}",
                        build.dir.display()
                    );
                }
            }
        }
        Err(error) => eprintln!("frank: warning: {error:#}"),
    }
}

/// The build sha `activation.json` in `daemon_dir` names as the one the daemon last published. `None`
/// when the file is missing or unreadable.
fn daemon_build(daemon_dir: &Path) -> Option<String> {
    let text = fs::read_to_string(daemon_dir.join("activation.json")).ok()?;
    let record: serde_json::Value = serde_json::from_str(&text).ok()?;
    record.get("build")?.as_str().map(str::to_string)
}

/// Whether installing over `live` rotates `name` into its `.prev`. `frank-daemon.prev` is the rollback
/// target, so it must be the build the daemon last ran. A live `frank-daemon` the daemon has not published
/// was installed after the build it runs and waits for the reload exec: it never ran, so it must not
/// displace the `.prev`, and one whose sha cannot be read is not known to be the built the daemon ran. With no
/// `activation.json` no daemon has run from this dir, so it rotates. Any other binary always rotates.
fn rotates_prev(daemon_dir: &Path, name: &str, live: &Path) -> bool {
    if name != "frank-daemon" {
        return true;
    }
    match (daemon_build(daemon_dir), version_sha(live)) {
        (Some(ran), Ok(sha)) => ran == sha,
        (Some(_), Err(_)) => false,
        (None, _) => true,
    }
}

/// Signs a staged copy with `identity` as the binary `name`, then checks the signature strictly. The
/// identifier is `name`, not the staging file's name: codesign takes the identifier from the file name,
/// and the staging name carries the pid, so each install would get a new identifier (an earlier issue). The
/// approval macOS gives a file access (a removable volume, say) is keyed to the signature, and the
/// linker's ad-hoc signature is keyed to the build, so every install dropped it. Signing the copy keeps
/// a running daemon's binary unchanged, and a failed sign or check fails the install before any rename.
pub(crate) fn sign_copy(copy: &Path, identity: &str, name: &str) -> Result<()> {
    let signed = Command::new("codesign")
        .args(["--force", "--sign", identity, "--identifier", name])
        .arg(copy)
        .output()
        .with_context(|| format!("run codesign on {}", copy.display()))?;
    if !signed.status.success() {
        bail!("codesign --sign {identity} {}: {}", copy.display(), stderr_of(&signed));
    }
    let verified = Command::new("codesign")
        .args(["--verify", "--strict"])
        .arg(copy)
        .output()
        .with_context(|| format!("run codesign --verify on {}", copy.display()))?;
    if !verified.status.success() {
        bail!("codesign --verify --strict {}: {}", copy.display(), stderr_of(&verified));
    }
    Ok(())
}

/// The `frank` installed in `bin_dir`, from its `frank <version> (<sha>)` line.
pub fn installed(bin_dir: &Path) -> Result<Installed> {
    let binary = bin_dir.join("frank");
    let out = Command::new(&binary)
        .arg("--version")
        .output()
        .with_context(|| format!("could not run {}", binary.display()))?;
    if !out.status.success() {
        bail!("{} --version failed: {}", binary.display(), describe(out.status));
    }
    let line = String::from_utf8_lossy(&out.stdout);
    let line = line.trim();
    let sha = build_sha(line)
        .with_context(|| format!("{} --version printed no sha: {line}", binary.display()))?;
    Ok(Installed {
        line: line.to_string(),
        sha,
    })
}

/// The sha in the parentheses of a `frank <version> (<sha>)` line.
fn build_sha(line: &str) -> Option<String> {
    line.rsplit_once('(')
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .map(str::to_string)
}

/// The trimmed `frank <version> (<sha>)` line that the binary at `binary` prints from `--version`.
pub fn version_line(binary: &Path) -> Result<String, String> {
    let output = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("could not run {}: {error}", binary.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{} --version failed: {}",
            binary.display(),
            describe(output.status)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The build sha that the binary at `binary` reports from `--version`. The one reader of an
/// installed binary's build: the handover check and the start guard both go through it.
pub fn version_sha(binary: &Path) -> Result<String, String> {
    let line = version_line(binary)?;
    build_sha(&line).ok_or_else(|| format!("{} --version printed no build sha", binary.display()))
}

/// The `update.binDir` of the live agent dir, where the installed `frank` lives.
fn installed_bin_dir() -> Result<PathBuf, String> {
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys).map_err(|error| format!("load config: {error:#}"))?;
    let agent_dir = frank_config::app::process_agent_dir(&app).map_err(|error| format!("{error:#}"))?;
    let global_file = agent_dir.join(frank_settings::FILE);
    let loaded = frank_settings::load(&global_file, &global_file, false)
        .map_err(|error| format!("load {}: {error:#}", global_file.display()))?;
    resolve_under(
        &agent_dir,
        &frank_settings::gate::derived_value(&loaded.settings, "update.binDir"),
        "",
        "update.binDir",
    )
        .map_err(|error| format!("{error:#}"))
}

/// Leases the generation this process runs from, when it runs from the installed prefix, so
/// `prune_generations` keeps it while this pid lives. Best effort for the daemon's start: a
/// prefix the daemon does not run from, or one without generations yet, leases nothing, and a
/// failure warns instead of failing the start — the lease only ever spares a prune.
pub fn lease_running_generation() -> Result<Option<PathBuf>> {
    let exe = env::current_exe().context("find this process's binary")?;
    let bin_dir = installed_bin_dir().map_err(anyhow::Error::msg)?;
    crate::generations::lease_running_generation(&bin_dir, &exe)
}

/// The path to the installed binary twin: `<update.binDir>/<twin>`.
pub fn installed_path(twin: &str) -> Result<PathBuf, String> {
    Ok(installed_bin_dir()?.join(twin))
}

/// The build sha of the `frank` installed in `update.binDir`. `Ok(None)` when no installed binary
/// exists, as in a scratch HOME. The daemon's handover check compares the asking client's build
/// against this, because the installed build is what may replace the daemon, whether or not the
/// running daemon is already that build.
pub fn installed_client_build() -> Result<Option<String>, String> {
    let binary = installed_path("frank")?;
    if fs::canonicalize(&binary).is_err() {
        return Ok(None);
    }
    version_sha(&binary).map(Some)
}

/// Decides whether `action` may run from `exe` at `build`. Pure: the caller reads the files.
/// The guard applies only when `is_home_default`, the home-default agent dir. `installed` is the
/// twin in `update.binDir` with its build, `None` when it is missing, as in a scratch HOME.
/// `same_file` says the exe and the twin are one file.
pub fn check_installed(
    action: &str,
    exe: &Path,
    build: &str,
    installed: Option<(&Path, &str)>,
    same_file: bool,
    is_home_default: bool,
) -> Result<(), String> {
    let Some((installed_path, installed_build)) = installed.filter(|_| is_home_default) else {
        return Ok(());
    };
    if same_file && installed_build == build {
        return Ok(());
    }
    Err(format!(
        "refusing to {action}: this binary {} is build {build}, but the installed binary {} is build {installed_build}; only the installed binary may {action}, and `frank update` is the only path that replaces it",
        exe.display(),
        installed_path.display()
    ))
}

/// Whether `agent_dir` is the dir a command reaches with no override under this process's HOME.
fn is_home_default_dir(agent_dir: &Path) -> Result<bool, String> {
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys).map_err(|error| format!("load config: {error:#}"))?;
    // With no HOME there is no home-default dir: a FRANK_CODING_AGENT_DIR run is a scratch run.
    let Some(home) = env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
    else {
        return Ok(false);
    };
    let default =
        frank_config::app::agent_dir(&app, Some(&home), None).map_err(|error| format!("{error:#}"))?;
    Ok(default == agent_dir)
}

/// Refuses `action` unless this binary is the installed `twin` at the same build. an earlier issue: an old
/// scratch binary replaced the installed daemon at the live agent dir, so the daemon, its handover
/// and its start go through this check. The installed binary is `<update.binDir>/<twin>`,
/// `~/.local/bin` by default. The guard applies only to the home-default `agent_dir`: a scratch
/// agent dir is not the live daemon. A missing installed binary allows the run, because there is
/// nothing to compare against, as in a scratch HOME. This is not a security boundary: a process the
/// user runs can always signal the daemon directly.
pub fn ensure_installed_binary(
    action: &str,
    build: &str,
    twin: &str,
    agent_dir: &Path,
) -> Result<(), String> {
    let Ok(exe) = env::current_exe() else {
        return Ok(());
    };
    // A scratch agent dir never runs the installed twin, so a broken installed binary cannot block it.
    if !is_home_default_dir(agent_dir)? {
        return Ok(());
    }
    let installed = installed_path(twin)?;
    let installed_build = match fs::canonicalize(&installed) {
        Ok(_) => Some(
            version_sha(&installed).map_err(|error| format!("refusing to {action}: {error}"))?,
        ),
        Err(_) => None,
    };
    let same_file = matches!(
        (fs::canonicalize(&exe), fs::canonicalize(&installed)),
        (Ok(exe_real), Ok(installed_real)) if exe_real == installed_real
    );
    check_installed(
        action,
        &exe,
        build,
        installed_build
            .as_deref()
            .map(|sha| (installed.as_path(), sha)),
        same_file,
        true,
    )
}

/// Puts the detached worktree on `sha`, creating it the first time. A path that exists and is not
/// a worktree is refused rather than deleted. The worktree is Frank's own, so a local change in it (a
/// lock a cargo run rewrote, a file a build left) is discarded: the checkout is forced and untracked
/// files are removed. Ignored files stay, and so does the target when it sits inside the worktree.
pub(crate) fn prepare_worktree(update: &Update, sha: &str) -> Result<()> {
    if update.worktree.join(".git").exists() {
        let checked_out = git(
            &update.worktree,
            &["checkout", "--quiet", "--force", "--detach", sha],
        )?;
        if !checked_out.status.success() {
            bail!(
                "checkout {sha} in {} failed: {}",
                update.worktree.display(),
                stderr_of(&checked_out)
            );
        }
        let inside = update
            .target
            .strip_prefix(&update.worktree)
            .ok()
            .map(|path| path.to_string_lossy().into_owned())
            .filter(|path| !path.is_empty());
        // `keep_timings` writes `<target>-timing-<sha>.html` beside the target, so it is kept the same way.
        // Git reads `-e` as a glob, so the target's own `*`, `?`, `[` are backslash-escaped to match literally.
        let literal = |path: &str| path.replace('*', "\\*").replace('?', "\\?").replace('[', "\\[");
        let timings = inside.as_deref().map(|path| format!("{}-timing-*.html", literal(path)));
        let inside = inside.as_deref().map(literal);
        let mut clean = vec!["clean", "-fdq"];
        if let (Some(path), Some(timings)) = (inside.as_deref(), timings.as_deref()) {
            clean.extend(["-e", path, "-e", timings]);
        }
        let cleaned = git(&update.worktree, &clean)?;
        if !cleaned.status.success() {
            bail!(
                "clean {} failed: {}",
                update.worktree.display(),
                stderr_of(&cleaned)
            );
        }
        return Ok(());
    }
    if update.worktree.exists() {
        bail!(
            "update.worktreeDir {} exists and is not a git worktree",
            update.worktree.display()
        );
    }
    if let Some(parent) = update.worktree.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create worktree directory {}", parent.display()))?;
    }
    // A worktree registered for this path whose directory is gone blocks `worktree add`.
    let _ = git(&update.repo, &["worktree", "prune"]);
    let added = git(
        &update.repo,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &update.worktree.to_string_lossy(),
            sha,
        ],
    )?;
    if !added.status.success() {
        bail!(
            "add worktree {} failed: {}",
            update.worktree.display(),
            stderr_of(&added)
        );
    }
    Ok(())
}

/// The cargo target the build writes into: `update.targetDir` when it is set, then an explicitly
/// set `lanes.warmTargetDir`, then an explicitly set `lanes.targetDir`. A lanes key still at its
/// shipped value instead derives under `gate.home` when a home is set (see
/// [`frank_settings::gate::derived`]); that candidate is held, not taken, until both explicit
/// lanes keys have been considered, warm before target, and its error is likewise only
/// propagated then. An absolute override is used as written and a relative override is taken
/// under the update worktree; with no override and no home the target is `<worktree>/target`, so
/// `build` and `install` name one absolute directory that no other build holder writes.
fn target_dir(settings: &Settings, agent_dir: &Path, worktree: &Path) -> Result<PathBuf> {
    let update_target = settings.get::<UpdateSettings>().target_dir.trim();
    if !update_target.is_empty() {
        return resolve_under(worktree, update_target, "", "update.targetDir");
    }
    // A home-derived lanes key is held, not taken: an explicit value on either lanes key
    // outranks it, and its error surfaces only if it ends up the candidate used.
    let mut held: [Result<Option<PathBuf>>; 2] = [Ok(None), Ok(None)];
    for (slot, key) in held.iter_mut().zip(["lanes.warmTargetDir", "lanes.targetDir"]) {
        *slot = frank_settings::gate::derived(settings, agent_dir, key);
        if matches!(&*slot, Ok(None)) {
            let text = frank_settings::gate::derived_value(settings, key);
            if !text.trim().is_empty() {
                return resolve_under(worktree, text.trim(), "", key);
            }
        }
    }
    for candidate in held {
        if let Some(path) = candidate? {
            return Ok(path);
        }
    }
    Ok(worktree.join("target"))
}

fn behind(repo: &Path, installed: &str, sha: &str) -> Option<usize> {
    let range = format!("{installed}..{sha}");
    let out = git(repo, &["rev-list", "--count", &range]).ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn git(dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| format!("could not run git {} in {}", args.join(" "), dir.display()))
}

pub(crate) fn git_text(dir: &Path, args: &[&str]) -> Result<String> {
    let out = git(dir, args)?;
    if !out.status.success() {
        bail!(
            "git {} in {} failed: {}",
            args.join(" "),
            dir.display(),
            stderr_of(&out)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn stderr_of(out: &std::process::Output) -> String {
    let text = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if text.is_empty() {
        describe(out.status)
    } else {
        text
    }
}

fn describe(status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit {code}"),
        None => status.to_string(),
    }
}

/// The checkout and style a reload's change note is built from, when `update.repo` is set.
pub fn note_source_from_settings(settings: &Settings, agent_dir: &Path) -> Option<NoteSource> {
    let repo = settings.get::<UpdateSettings>().repo.clone();
    let repo = repo.trim();
    if repo.is_empty() {
        return None;
    }
    Some(NoteSource {
        repo: resolve_under(agent_dir, repo, "", "update.repo").ok()?,
        style: NoteStyle::from_settings(settings),
    })
}

/// Version and sha from `frank 0.1.1 (abc)` or `frank-daemon 0.1.1 (abc-dirty)`.
pub fn parse_version_line(line: &str) -> Option<(String, String)> {
    let version = line.split_whitespace().nth(1)?.to_string();
    let sha = line.rsplit_once('(')?.1.strip_suffix(')')?.trim();
    let sha = sha.strip_suffix("-dirty").unwrap_or(sha);
    if version.is_empty() || sha.is_empty() {
        None
    } else {
        Some((version, sha.to_string()))
    }
}

/// The sha after the arrow in `Frank updated OLD (a) → NEW (b)`. The target sha is on the FIRST
/// line of the note (the version line); the remaining lines are unit titles and commit subjects the startup filter ignores.
pub fn note_target_sha(line: &str) -> Option<&str> {
    let line = line.lines().next()?;
    let (_, after) = line.split_once('→')?;
    let sha = after.trim().rsplit_once('(')?.1.strip_suffix(')')?.trim();
    (!sha.is_empty()).then_some(sha)
}

/// `Frank updated 0.1.41 (abc) → 0.1.43 (def)`, then each unit landed in `new_sha` and not in
/// `old_sha`: its name, and under it the subjects of the commits its landing brought in.
pub fn change_note(
    source: &NoteSource,
    old_sha: &str,
    new_sha: &str,
    from_ver: &str,
    to_ver: &str,
) -> String {
    let old_sha = strip_dirty(old_sha);
    let new_sha = strip_dirty(new_sha);
    let mut lines = vec![format!(
        "Frank updated {from_ver} ({old_sha}) → {to_ver} ({new_sha})"
    )];
    lines.extend(render_units(
        &units_between(source, old_sha, new_sha),
        source.style.commits,
    ));
    lines.join("\n")
}

/// The file a reload leaves for each attached chat to print.
pub fn change_note_path(daemon_dir: &Path) -> PathBuf {
    daemon_dir.join("change-note")
}

/// One probe's outcome and the line it prints: `PASS <name> <detail>` or `FAIL <name> <detail>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub name: String,
    pub pass: bool,
    pub line: String,
}

fn probe_result(name: &str, pass: bool, detail: &str) -> ProbeResult {
    let word = if pass { "PASS" } else { "FAIL" };
    ProbeResult {
        name: name.to_string(),
        pass,
        line: format!("{word} {name} {detail}"),
    }
}

/// Runs the checks that answer at once after an install: `frank config show`, then the installed
/// `frank --version` against `built_sha`, the commit the run built. The probe script is not among them: `start_probe_script`
/// runs it detached. A check that cannot run is a FAIL, never an Err.
pub fn probes_after_install(update: &Update, built_sha: &str) -> Vec<ProbeResult> {
    vec![
        config_show_result(&update.bin_dir),
        version_result(&update.bin_dir, built_sha),
    ]
}

/// Starts `tools/probe.sh` for `names` as a detached job and returns at once, so `frank update` does not wait for
/// the probes (a turn probe builds a scripted pair on the build machine). Its stdout and stderr go to `out`, which
/// holds one `PASS`, `FAIL` or `SKIP` line per probe. Returns the probe's pid, which the caller records so the next
/// `frank update` waits for the probe before it touches the worktree, target or install; None when no probe runs: no names,
/// or no script.
pub fn start_probe_script(update: &Update, names: &[String], out: &Path) -> Result<Option<u32>> {
    if names.is_empty() || update.probe_script.is_empty() {
        return Ok(None);
    }
    let script = update.worktree.join(&update.probe_script);
    if let Some(dir) = out.parent() {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let file = fs::File::create(out).with_context(|| format!("create {}", out.display()))?;
    let copy = file.try_clone().with_context(|| format!("open {}", out.display()))?;
    let mut command = Command::new(&script);
    command
        .current_dir(&update.worktree)
        .arg("--bin")
        .arg(&update.bin_dir)
        .args(names)
        .env("CARGO_TARGET_DIR", &update.target)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(copy));
    // A new session, so the bash tool's group teardown (a landing runs `frank update`) cannot kill the probes.
    // SAFETY: `lead_session` touches only this child's session, before it execs.
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            frank_proc::process_groups::lead_session()?;
            Ok(())
        });
    }
    let child = command
        .spawn()
        .with_context(|| format!("start {}", script.display()))?;
    Ok(Some(child.id()))
}

fn config_show_result(bin_dir: &Path) -> ProbeResult {
    let binary = bin_dir.join("frank");
    match Command::new(&binary).args(["config", "show"]).output() {
        Ok(out) if out.status.success() => probe_result("config-show", true, "exit 0"),
        Ok(out) => {
            let first = String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            let detail = if first.is_empty() {
                describe(out.status)
            } else {
                format!("{} {first}", describe(out.status))
            };
            probe_result("config-show", false, &detail)
        }
        Err(error) => probe_result(
            "config-show",
            false,
            &format!("could not run {}: {error}", binary.display()),
        ),
    }
}

fn version_result(bin_dir: &Path, built_sha: &str) -> ProbeResult {
    let binary = bin_dir.join("frank");
    let out = match Command::new(&binary).arg("--version").output() {
        Ok(out) => out,
        Err(error) => {
            return probe_result(
                "version",
                false,
                &format!("could not run {}: {error}", binary.display()),
            );
        }
    };
    let line = String::from_utf8_lossy(&out.stdout);
    match parse_version_line(line.trim()) {
        Some((_, sha)) if same_build(&sha, built_sha) => probe_result("version", true, &sha),
        Some((_, sha)) => probe_result(
            "version",
            false,
            &format!("installed {sha}, this run built {built_sha}"),
        ),
        None => probe_result("version", false, line.trim()),
    }
}

/// The probe log beside the daemon's other files.
pub fn probes_log_path(daemon_dir: &Path) -> PathBuf {
    daemon_dir.join("probes-after-install.log")
}

/// Appends one `<ts> <sha> <line>` row per result to the probe log, `ts` in local time as in `builds.tsv`,
/// creating the file and its directory.
pub fn append_probe_log(path: &Path, sha: &str, results: &[ProbeResult]) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let ts = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S");
    for result in results {
        writeln!(file, "{ts} {sha} {}", result.line)
            .with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

pub fn write_change_note(daemon_dir: &Path, line: &str) -> std::io::Result<()> {
    let path = change_note_path(daemon_dir);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let staged = path.with_extension("note.staged");
    fs::write(&staged, format!("{line}\n"))?;
    fs::rename(&staged, &path)
}

pub fn read_change_note(daemon_dir: &Path) -> Option<String> {
    let text = fs::read_to_string(change_note_path(daemon_dir)).ok()?;
    let line = text.trim();
    if line.is_empty() {
        None
    } else {
        Some(line.to_string())
    }
}

/// Removes the note. A start that is not a reload, and a reload after its chats have rejoined,
/// call this so a later restart does not report an update that already happened.
pub fn clear_change_note(daemon_dir: &Path) -> std::io::Result<()> {
    match fs::remove_file(change_note_path(daemon_dir)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn strip_dirty(sha: &str) -> &str {
    sha.strip_suffix("-dirty").unwrap_or(sha)
}

/// A `land/*` tag in the range and the commit it sits on.
struct Landing {
    /// The tag name without its `land/` prefix.
    tag: String,
    commit: String,
}

/// One commit of the range as `git log` prints it.
struct Commit {
    sha: String,
    parents: Vec<String>,
    subject: String,
    /// Stems of the files this commit added under the naming directory.
    added: Vec<String>,
}

/// A unit as the note lists it: a title, and the subjects of its commits that the note shows.
struct Unit {
    title: String,
    subjects: Vec<String>,
}

/// The units landed in `new_sha` and not in `old_sha`, in the order master took them. A git
/// failure leaves the list empty, so the note is its version line alone.
fn units_between(source: &NoteSource, old_sha: &str, new_sha: &str) -> Vec<Unit> {
    let Some(landings) = land_tags(&source.repo, old_sha, new_sha) else {
        return Vec::new();
    };
    let Some(commits) = range_commits(&source.repo, old_sha, new_sha, &source.style.name_dir)
    else {
        return Vec::new();
    };
    name_units(&group_by_landing(&commits, landings), &source.style)
}

/// The `land/*` tags merged into `new_sha` and not into `old_sha`, each with the commit it sits on.
fn land_tags(repo: &Path, old_sha: &str, new_sha: &str) -> Option<Vec<Landing>> {
    let out = git(
        repo,
        &[
            "tag",
            "-l",
            "land/*",
            "--merged",
            new_sha,
            "--no-merged",
            old_sha,
            "--sort=creatordate",
            "--format=%(refname:strip=2)%09%(objectname)%09%(*objectname)",
        ],
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('\t');
                let tag = fields.next()?.strip_prefix("land/")?;
                let object = fields.next()?;
                let commit = fields
                    .next()
                    .filter(|peeled| !peeled.is_empty())
                    .unwrap_or(object);
                Some(Landing {
                    tag: tag.to_string(),
                    commit: commit.to_string(),
                })
            })
            .collect(),
    )
}

/// Every commit of `old_sha..new_sha`, parents before children, with the files it added under
/// `name_dir` when that is set.
fn range_commits(repo: &Path, old_sha: &str, new_sha: &str, name_dir: &str) -> Option<Vec<Commit>> {
    let range = format!("{old_sha}..{new_sha}");
    let mut args = vec![
        "log",
        "--topo-order",
        "--reverse",
        "--format=%x00%H%x1f%P%x1f%s",
    ];
    if !name_dir.is_empty() {
        args.extend(["--name-status", "--no-renames"]);
    }
    args.push(&range);
    let out = git(repo, &args).ok()?;
    if !out.status.success() {
        return None;
    }
    Some(parse_commits(
        &String::from_utf8_lossy(&out.stdout),
        name_dir,
    ))
}

/// Reads `git log` output made with the format above: a record per commit, opened by a NUL (git
/// refuses one in a commit message, so no subject holds it), its header line
/// `sha<US>parents<US>subject`, then its `--name-status` lines.
fn parse_commits(log: &str, name_dir: &str) -> Vec<Commit> {
    log.split('\0')
        .skip(1)
        .filter_map(|record| {
            let mut lines = record.lines();
            let mut head = lines.next()?.splitn(3, '\x1f');
            let sha = head.next()?.to_string();
            let parents = head
                .next()?
                .split_whitespace()
                .map(str::to_string)
                .collect();
            let subject = head.next()?.to_string();
            let added = lines
                .filter_map(|line| added_stem(line, name_dir))
                .collect();
            Some(Commit {
                sha,
                parents,
                subject,
                added,
            })
        })
        .collect()
}

/// The stem of the file one `--name-status` line says was added under `name_dir`. Not
/// `--diff-filter=A`: `git log` would then drop every commit that adds no file.
fn added_stem(line: &str, name_dir: &str) -> Option<String> {
    let path = line.strip_prefix("A\t")?;
    let file = Path::new(path).strip_prefix(name_dir).ok()?;
    Some(file.file_stem()?.to_str()?.to_string())
}

/// Each landing with the commits it brought into master, oldest first, in the order master took
/// the landings. `commits` is the range with parents before children, so a commit's place orders
/// it. A landing claims every commit reachable from its own that no earlier landing claimed, which
/// leaves out what master already held and what an earlier unit brought.
fn group_by_landing(
    commits: &[Commit],
    mut landings: Vec<Landing>,
) -> Vec<(Landing, Vec<&Commit>)> {
    let place: HashMap<&str, usize> = commits
        .iter()
        .enumerate()
        .map(|(at, commit)| (commit.sha.as_str(), at))
        .collect();
    landings.sort_by_key(|landing| {
        place
            .get(landing.commit.as_str())
            .copied()
            .unwrap_or(usize::MAX)
    });
    let mut claimed = vec![false; commits.len()];
    landings
        .into_iter()
        .map(|landing| {
            let mut brought = Vec::new();
            let mut pending: Vec<usize> = place
                .get(landing.commit.as_str())
                .copied()
                .into_iter()
                .collect();
            while let Some(at) = pending.pop() {
                if std::mem::replace(&mut claimed[at], true) {
                    continue;
                }
                brought.push(at);
                pending.extend(
                    commits[at]
                        .parents
                        .iter()
                        .filter_map(|parent| place.get(parent.as_str()).copied()),
                );
            }
            brought.sort_unstable();
            let brought = brought.into_iter().map(|at| &commits[at]).collect();
            (landing, brought)
        })
        .collect()
}

/// The units the note lists, one per base tag, in the order of their first landing. A landing
/// retried under `-2` joins the first and the two are named together, so a retry that adds no file
/// is not titled apart from the landing it follows. A merge commit is never listed, and neither is
/// a commit whose subject is empty or starts with a skipped prefix.
fn name_units(grouped: &[(Landing, Vec<&Commit>)], style: &NoteStyle) -> Vec<Unit> {
    let tags: Vec<&str> = grouped
        .iter()
        .map(|(landing, _)| landing.tag.as_str())
        .collect();
    let mut units: Vec<(&str, Vec<&Commit>)> = Vec::new();
    for (landing, brought) in grouped {
        let base = base_tag(&landing.tag, &tags);
        match units.iter_mut().find(|(name, _)| *name == base) {
            Some((_, commits)) => commits.extend(brought),
            None => units.push((base, brought.clone())),
        }
    }
    units
        .into_iter()
        .map(|(base, commits)| {
            let subjects: Vec<String> = commits
                .iter()
                .filter(|commit| commit.parents.len() < 2)
                .map(|commit| commit.subject.as_str())
                .filter(|subject| {
                    !subject.is_empty()
                        && !style
                            .skip_subjects
                            .iter()
                            .any(|prefix| subject.starts_with(prefix.as_str()))
                })
                .map(str::to_string)
                .collect();
            Unit {
                title: unit_title(base, &commits, &subjects),
                subjects,
            }
        })
        .collect()
}

/// The tag a landing counts under. A tag retried as `tui-mode-2` counts under `tui-mode` when that
/// tag is in the range too.
fn base_tag<'a>(tag: &'a str, tags: &[&str]) -> &'a str {
    match tag.rsplit_once('-') {
        Some((base, retry))
            if !retry.is_empty()
                && retry.chars().all(|ch| ch.is_ascii_digit())
                && tags.contains(&base) =>
        {
            base
        }
        _ => tag,
    }
}

/// The name a unit goes by. A tag without a `/` is its own title. A tag in a branch namespace, such
/// as a lane landing as `frank/lane/lane-example`, says nothing, so its id (the last segment) follows
/// a name taken from the unit's commits: the one file they added under the naming directory, else
/// the `name:` that every subject the note counts starts with, the ones behind `+N more` included.
fn unit_title(base: &str, commits: &[&Commit], subjects: &[String]) -> String {
    let Some((_, id)) = base.rsplit_once('/') else {
        return base.to_string();
    };
    let mut files = commits
        .iter()
        .flat_map(|commit| commit.added.iter().map(String::as_str))
        .collect::<BTreeSet<_>>()
        .into_iter();
    let name = match (files.next(), files.next()) {
        (Some(only), None) => Some(only),
        _ => shared_prefix(subjects),
    };
    match name {
        Some(name) => format!("{name} ({id})"),
        None => id.to_string(),
    }
}

/// The `name` that every subject starts with as `name: what changed`, when it is one word.
fn shared_prefix(subjects: &[String]) -> Option<&str> {
    let mut prefixes = subjects
        .iter()
        .map(|subject| subject.split_once(": ").map(|(name, _)| name));
    let first = prefixes.next()??;
    let one_word = !first.is_empty() && !first.contains(|ch: char| ch.is_whitespace() || ch == ',');
    (one_word && prefixes.all(|prefix| prefix == Some(first))).then_some(first)
}

/// The note's unit lines: each title, then at most `commits` subjects and a count of the rest.
fn render_units(units: &[Unit], commits: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for unit in units {
        lines.push(unit.title.clone());
        if commits == 0 {
            continue;
        }
        lines.extend(
            unit.subjects
                .iter()
                .take(commits)
                .map(|subject| format!("  {subject}")),
        );
        if unit.subjects.len() > commits {
            lines.push(format!("  +{} more", unit.subjects.len() - commits));
        }
    }
    lines
}


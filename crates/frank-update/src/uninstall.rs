//! `frank uninstall`: remove what Frank put on this machine and in the agent folder, keep the
//! person's own files, and print where those are. The daemon of this agent folder is stopped after
//! the confirmation and before anything is removed. The CLI supplies that stop (the `frank daemon
//! stop` path), because it is async and this crate cannot depend on the daemon-control crate.
//! `--purge` also removes the whole Frank home after a second confirmation.

use std::fs;
use std::future::Future;
use std::io::{self, IsTerminal};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use frank_loader::profile::{BASE_DIR, SKILLS_DIR};
use frank_loader::rules::RULES_DIR;
use frank_loader::seed::SHIPPED_DIR;
use frank_proc::process_table::{argv0_path, process_table};
use frank_rpc::daemon::{DaemonPaths, TOKEN_FILE, pause_marker, stop_marker};
use frank_settings::Settings;
use frank_settings::capacity::CapacitySettings;

use crate::update::{self, BINARIES};

/// The marker `tools/install.sh` writes into the bin dir. Its `source <checkout>` line names the checkout.
pub(crate) const INSTALL_MARKER: &str = ".frank-installed";
/// The folder `tools/install.sh` stages each install in, inside the bin dir. A link into it is Frank's.
const INSTALL_DIR: &str = ".frank-install";
/// The end of the PATH line `tools/install.sh` appends to a shell startup file.
const PATH_LINE_TAG: &str = "# added by frank tools/install.sh";
/// The shell startup files that may hold that PATH line.
const RC_FILES: [&str; 4] = [".zshrc", ".bashrc", ".bash_profile", ".profile"];
/// The launchd label and systemd unit of the daemon service, as `frank daemon install-service` writes
/// them (`crates/frank-daemon-control/src/daemon_service.rs`).
const DAEMON_LABEL: &str = "com.frank.daemon";
const DAEMON_UNIT: &str = "frank-daemon.service";
/// The daemon folder's record of daemon restarts.
const RESTARTS_FILE: &str = "restarts.tsv";
/// The prefix of a shipped principle skill's rule link in `rules/` (`crates/frank-loader/src/seed.rs`).
const PRINCIPLE_PREFIX: &str = "principle-";
/// The staging folders `frank init` leaves in the agent folder when a run is cut off.
const STAGE_PREFIX: &str = ".init-staging";
/// System roots a recorded bin dir inside of is never treated as this install's own, even if writable.
const SYSTEM_ROOTS: &str = "/bin /sbin /usr /System /Library /Applications";
/// Files under `data/` that Frank alone writes.
const DATA_FILES: [&str; 4] = [
    "installs.tsv",
    "capacity.tsv",
    "lane-classes.tsv",
    "chat-last-open",
];
/// Folders under `data/` that Frank alone writes.
const DATA_DIRS: [&str; 3] = ["balance", "cpu-users", "frank-land"];
/// Folders directly under the agent folder that Frank alone writes.
const STATE_DIRS: [&str; 3] = ["cache", "scratch", "state"];
/// Folders under the agent folder whose `.lock` files are Frank's, beside the files that are kept.
const LOCKED_DIRS: [&str; 3] = ["data", "memory", "sessions"];

/// What the removal does to one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Remove a file or a link. A link is removed itself, never what it points at.
    File,
    /// Remove a folder with everything in it. A link to a folder is removed as a link.
    Tree,
    /// Write this text to the file, which removes the lines the installer added.
    Rewrite(String),
}

/// One path the removal touches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub path: PathBuf,
    pub action: Action,
}

impl Item {
    fn file(path: PathBuf) -> Self {
        Self {
            path,
            action: Action::File,
        }
    }
}

/// A service manager job to stop before its file is removed, so it does not run a deleted script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unload {
    /// A launchd job by label.
    Launchd(String),
    /// A systemd user unit by name.
    Systemd(String),
}

/// An install path the removal leaves in place, and the reason it is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub path: PathBuf,
    pub why: String,
}

/// What `plan` found to remove, and what it keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    pub bin_dir: PathBuf,
    pub agent_dir: PathBuf,
    pub home: PathBuf,
    /// The checkout the installer recorded in `.frank-installed`, when that marker names one.
    pub source: Option<String>,
    pub items: Vec<Item>,
    pub unloads: Vec<Unload>,
    /// Install paths left in place, and why each is kept.
    pub kept_install: Vec<Kept>,
    /// Folders emptied bottom-up: every empty folder inside is removed too.
    pub empty_trees: Vec<PathBuf>,
    /// Folders removed only when empty, with no walk into them.
    pub empty_dirs: Vec<PathBuf>,
    /// The Frank home, with `--purge` and when it exists.
    pub purge: Option<PathBuf>,
}

impl Removal {
    fn is_empty(&self) -> bool {
        self.items.is_empty() && self.purge.is_none()
    }
}

/// Resolves the removal set from the settings in `agent_dir`, reading only. Nothing is removed here.
///
/// Bin dir (`update.binDir`): when it is a folder this user owns outside a system root, each installer
/// name, `NAME` and `NAME.prev` for every BINARIES entry, plus `assets`, `tools` and `launch-unit`, is
/// removed when it is a link into `.frank-install` or when the `.frank-installed` marker exists and it
/// is not a real folder; a real folder under one of those names is always kept (the installer
/// preserves a pre-existing folder and still writes the marker).
/// `.frank-install` is removed as a folder, and the marker itself with it. The seed folder
/// `share/frank` beside the recorded bin dir goes with it, and its `share` parent goes when empty. A
/// bin dir not owned by this user, or inside a system root, is kept, and kept install paths are printed.
///
/// Daemon: the socket (when a socket), the lock, startup lock, activation record, token, pause and stop markers,
/// restart record, log files and the `groups` folder of the daemon folder. Everything else there
/// stays. Launchd and systemd units of this install are removed when they name the bin dir.
///
/// Agent folder: each shipped file that is byte-identical to its non-empty record under `.shipped/`,
/// the `principle-*` rule links, `.shipped/`, `data/` files and folders Frank alone writes, the
/// `cache/` and `scratch/` folders, and `.init-staging*` leftovers. Shell startup files lose the
/// PATH line the installer added. Empty folders go bottom-up.
///
/// With `purge`, the Frank home is listed when it exists.
pub fn plan(settings: &Settings, agent_dir: &Path, purge: bool) -> Result<Removal> {
    let dirs = update::install_dirs(settings, agent_dir)?;
    let bin = dirs.bin_dir;
    let home = frank_settings::gate::home(settings, agent_dir)?;
    let user_home = std::env::var_os("HOME").map(PathBuf::from);
    let marker = bin.join(INSTALL_MARKER);
    let marked = optional_meta(&marker)?.is_some_and(|meta| meta.is_file());
    let source = if marked {
        read_text_optional(&marker)?.and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("source "))
                .map(|value| value.trim().trim_matches('"').to_owned())
        })
    } else {
        None
    };
    let owned_bin = owned_install_dir(&bin)?;
    let mut items = Vec::new();
    let mut unloads = Vec::new();
    let mut kept_install = Vec::new();
    let mut empty_trees = Vec::new();
    let mut empty_dirs = Vec::new();

    if owned_bin {
        for name in install_names() {
            let path = bin.join(&name);
            let Some(meta) = optional_meta(&path)? else {
                continue;
            };
            let ours = if meta.file_type().is_symlink() {
                marked || points_into_install(&path)?
            } else {
                meta.is_file() && marked
            };
            if ours {
                items.push(Item::file(path));
            }
        }
        let install_dir = bin.join(INSTALL_DIR);
        if is_real_dir(&install_dir)? {
            items.push(Item {
                path: install_dir,
                action: Action::Tree,
            });
        }
        if marked {
            items.push(Item::file(marker));
        }
    }

    // The installed seed's folder (`init.seedDir`'s default, without the last part) beside the
    // recorded bin dir.
    if owned_bin {
        let seed_path = bin.join(frank_settings::init::ROWS[0].default);
        if let Some(seed) = seed_path.parent() {
            let seed = seed.to_path_buf();
            if is_real_dir(&seed)? && !items.iter().any(|item| item.path == seed) {
                items.push(Item {
                    path: seed.clone(),
                    action: Action::Tree,
                });
            }
            if let Some(share) = seed.parent() {
                empty_dirs.push(share.to_path_buf());
            }
        }
    }

    let mut watched = install_names();
    watched.push(INSTALL_DIR.to_owned());
    watched.push(INSTALL_MARKER.to_owned());
    if !owned_bin {
        if optional_meta(&bin)?.is_some() {
            let mut found = false;
            for name in &watched {
                let path = bin.join(name);
                if optional_meta(&path)?.is_some() {
                    found = true;
                    kept_install.push(Kept {
                        path,
                        why: "not a directory this user owns, or inside a system directory: nothing there was removed".to_owned(),
                    });
                }
            }
            if !found {
                kept_install.push(Kept {
                    path: bin.clone(),
                    why: "not a directory this user owns, or inside a system directory: nothing there was removed".to_owned(),
                });
            }
        }
    } else {
        for name in &watched {
            let path = bin.join(name);
            if optional_meta(&path)?.is_some() && !items.iter().any(|item| item.path == path) {
                let why = if is_real_dir(&path)? {
                    "a real folder the installer did not make"
                } else {
                    "not this install's: no .frank-installed marker or .frank-install link proves it"
                };
                kept_install.push(Kept {
                    path,
                    why: why.to_owned(),
                });
            }
        }
    }
    let canonical_bin = bin.canonicalize().unwrap_or_else(|_| bin.to_path_buf());
    if let Some(running_dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        let canonical_running = running_dir
            .canonicalize()
            .unwrap_or_else(|_| running_dir.to_path_buf());
        if canonical_running != canonical_bin && !canonical_running.starts_with(&canonical_bin) {
            for name in &watched {
                let path = running_dir.join(name);
                if optional_meta(&path)?.is_some() {
                    kept_install.push(Kept {
                        path,
                        why: format!(
                            "outside update.binDir: this install's recorded dir is {}; set update.binDir to remove it",
                            bin.display()
                        ),
                    });
                }
            }
        }
    }

    // The daemon folder also holds the person's records (schedules, registered roots, lanes, the
    // inbox, job journals), so only the daemon's own runtime files and its logs go from it.
    let paths = DaemonPaths::new(dirs.daemon_dir);
    let socket = paths.socket();
    if optional_meta(&socket)?.is_some_and(|meta| meta.file_type().is_socket()) {
        items.push(Item::file(socket));
    }
    for path in [
        paths.lock(),
        paths.startup_lock(),
        paths.activation(),
        pause_marker(paths.dir()),
        stop_marker(paths.dir()),
        paths.dir().join(TOKEN_FILE),
        paths.dir().join(RESTARTS_FILE),
    ] {
        if optional_meta(&path)?.is_some() {
            items.push(Item::file(path));
        }
    }
    // A daemon folder configured outside the agent folder may hold other logs: only the daemon's own goes.
    let logs = if paths.dir().starts_with(agent_dir) {
        dir_entries(paths.dir())?
    } else {
        vec![paths.log()]
    };
    for path in logs {
        let log = path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            [".log", ".log.1", ".log.lock"]
                .iter()
                .any(|end| name.ends_with(end))
        });
        if log && is_real_file(&path)? {
            items.push(Item::file(path));
        }
    }
    let groups = paths.groups();
    if is_real_dir(&groups)? {
        items.push(Item {
            path: groups,
            action: Action::Tree,
        });
    }
    empty_dirs.push(paths.dir().to_path_buf());

    if let Some(user_home) = &user_home {
        let capacity_label = settings
            .get::<CapacitySettings>()
            .launch_agent_label
            .clone();
        let agents = user_home.join("Library/LaunchAgents");
        for label in [capacity_label, DAEMON_LABEL.to_owned()] {
            let plist = agents.join(format!("{label}.plist"));
            if points_into(&plist, &bin)? {
                items.push(Item::file(plist));
                unloads.push(Unload::Launchd(label));
            }
        }
        let unit = user_home.join(".config/systemd/user").join(DAEMON_UNIT);
        if points_into(&unit, &bin)? {
            items.push(Item::file(unit));
            unloads.push(Unload::Systemd(DAEMON_UNIT.to_owned()));
        }
        for rc in RC_FILES {
            let path = user_home.join(rc);
            let Some(text) = read_text_optional(&path)? else {
                continue;
            };
            let kept: String = text
                .split_inclusive('\n')
                .filter(|line| !line.trim_end().ends_with(PATH_LINE_TAG))
                .collect();
            if kept.len() != text.len() {
                items.push(Item {
                    path,
                    action: Action::Rewrite(kept),
                });
            }
        }
    }

    let agent = agent_dir;
    let shipped = agent.join(SHIPPED_DIR);
    if is_real_dir(&shipped)? {
        for record in files_under(&shipped)? {
            let rel = record.strip_prefix(&shipped).map_err(io::Error::other)?;
            let file = agent.join(rel);
            if is_real_file(&record)? && inside(agent, &file) && shipped_matches(&record, &file)? {
                items.push(Item::file(file));
            }
        }
        items.push(Item {
            path: shipped,
            action: Action::Tree,
        });
    }
    // Shipped files with no record (briefs, profiles) are Frank's while their bytes match the seed's.
    let seed = frank_settings::assets::seed_dir(settings)?;
    for shipped_file in files_under(&seed)? {
        let rel = shipped_file.strip_prefix(&seed).map_err(io::Error::other)?;
        let file = agent.join(rel);
        if is_real_file(&shipped_file)?
            && inside(agent, &file)
            && shipped_matches(&shipped_file, &file)?
            && !items.iter().any(|item| item.path == file)
        {
            items.push(Item::file(file));
        }
    }
    for dir in LOCKED_DIRS {
        for path in files_under(&agent.join(dir))? {
            if path.extension().is_some_and(|ext| ext == "lock") {
                items.push(Item::file(path));
            }
        }
    }
    for link in dir_entries(&agent.join(RULES_DIR))? {
        let name = link
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(stem) = name.strip_suffix(".md") else {
            continue;
        };
        if !stem.starts_with(PRINCIPLE_PREFIX) {
            continue;
        }
        let expected = Path::new("..")
            .join(BASE_DIR)
            .join(SKILLS_DIR)
            .join(stem)
            .join("SKILL.md");
        if fs::read_link(&link).is_ok_and(|target| target == expected) {
            items.push(Item::file(link));
        }
    }
    let data = agent.join("data");
    for file in DATA_FILES {
        let path = data.join(file);
        if optional_meta(&path)?.is_some() {
            items.push(Item::file(path));
        }
    }
    for dir in DATA_DIRS {
        let path = data.join(dir);
        if is_real_dir(&path)? {
            items.push(Item {
                path,
                action: Action::Tree,
            });
        }
    }
    for dir in STATE_DIRS {
        let path = agent.join(dir);
        if is_real_dir(&path)? {
            items.push(Item {
                path,
                action: Action::Tree,
            });
        }
    }
    for entry in dir_entries(agent)? {
        let staged = entry
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(STAGE_PREFIX));
        if staged && is_real_dir(&entry)? {
            items.push(Item {
                path: entry,
                action: Action::Tree,
            });
        }
    }
    empty_trees.push(agent.to_path_buf());

    let purge = if purge && optional_meta(&home)?.is_some() {
        Some(home.clone())
    } else {
        None
    };
    empty_dirs.push(home.clone());

    Ok(Removal {
        bin_dir: bin,
        agent_dir: agent.to_path_buf(),
        home,
        source,
        items,
        unloads,
        kept_install,
        empty_trees,
        empty_dirs,
        purge,
    })
}

/// One yes/no prompt on stderr, mirroring `crates/frank-daemon-control/src/daemon.rs`
/// (`confirm_stop`). Only `y` or `yes` accepts; EOF, a read error or any other answer declines.
fn confirm(question: &str) -> bool {
    eprint!("{question} [y/N] ");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim(), "y" | "yes")
}

/// `frank uninstall [--yes] [--purge]`.
///
/// Plans the removal, prints it, and asks once without `--yes` (stdin must be a terminal). The
/// daemon of this agent folder is stopped with `stop_daemon` after the confirmation and before any
/// removal; when that stop refuses, nothing is removed and the run returns 1. With `--purge`, a
/// second prompt needs a terminal even with `--yes`; declining it removes the rest and keeps the home,
/// returning 1. Returns 0 only when every listed path was removed and nothing was kept by choice.
pub async fn run(
    yes: bool,
    purge: bool,
    settings: &Settings,
    agent_dir: &Path,
    stop_daemon: impl Future<Output = bool>,
) -> Result<u8> {
    let removal = plan(settings, agent_dir, purge)?;
    if removal.is_empty() {
        println!("nothing to remove in {}", removal.bin_dir.display());
        print_kept_install(&removal);
        return Ok(0);
    }
    for item in &removal.items {
        match &item.action {
            Action::Rewrite(_) => println!("edit {}", item.path.display()),
            Action::File | Action::Tree => println!("remove {}", item.path.display()),
        }
    }
    if let Some(root) = &removal.purge {
        println!("remove {}", root.display());
    }
    println!(
        "the daemon of {} is stopped first",
        removal.agent_dir.display()
    );

    if !yes {
        if !std::io::stdin().is_terminal() {
            eprintln!(
                "stdin is not a terminal; run it in a terminal or pass --yes to remove; nothing was removed"
            );
            return Ok(1);
        }
        if !confirm("remove these?") {
            println!("nothing was removed");
            return Ok(1);
        }
    }
    let mut purge_confirmed = true;
    if let Some(root) = &removal.purge {
        if !std::io::stdin().is_terminal() {
            eprintln!("nothing was removed");
            return Ok(1);
        }
        let question = format!(
            "delete {} and everything in it (settings, sessions, keys)?",
            root.display()
        );
        if !confirm(&question) {
            purge_confirmed = false;
        }
    }
    if !stop_daemon.await {
        eprintln!(
            "frank: the daemon of {} is not stopped; nothing was removed",
            removal.agent_dir.display()
        );
        return Ok(1);
    }
    stop_panels(&removal.bin_dir);
    // Planned again: the stop writes its marker and releases the daemon's locks.
    let removal = plan(settings, agent_dir, purge)?;

    for unload in &removal.unloads {
        unload_service(unload);
    }
    let mut all_removed = true;
    for item in &removal.items {
        all_removed &= apply(item);
    }
    for dir in &removal.empty_trees {
        if let Err(error) = remove_empty_tree(dir) {
            eprintln!("frank: cannot clear {}: {error}", dir.display());
            all_removed = false;
        }
    }
    for dir in &removal.empty_dirs {
        if let Err(error) = remove_if_empty(dir) {
            eprintln!("frank: cannot remove {}: {error}", dir.display());
            all_removed = false;
        }
    }
    let mut purged = false;
    if let Some(root) = &removal.purge {
        if purge_confirmed {
            match fs::remove_dir_all(root) {
                Ok(()) => {
                    println!("removed {}", root.display());
                    purged = true;
                }
                Err(error) => {
                    eprintln!("frank: cannot remove {}: {error}", root.display());
                    all_removed = false;
                }
            }
        } else {
            println!("kept {}", root.display());
        }
    }
    if !purged {
        print_kept(&removal)?;
    } else {
        print_kept_install(&removal);
    }
    Ok(if all_removed && purge_confirmed { 0 } else { 1 })
}

/// `frank uninstall` for the CLI: [`run`] with a failure printed as `frank: <error>` and exit 1.
pub async fn run_cli(
    yes: bool,
    purge: bool,
    settings: &Settings,
    agent_dir: &Path,
    stop_daemon: impl Future<Output = bool>,
) -> u8 {
    run(yes, purge, settings, agent_dir, stop_daemon)
        .await
        .unwrap_or_else(|error| {
            eprintln!("frank: {error:#}");
            1
        })
}

/// Prints one `kept <path>: <why>` line for each install path left in place.
fn print_kept_install(removal: &Removal) {
    for kept in &removal.kept_install {
        println!("kept {}: {}", kept.path.display(), kept.why);
    }
}

/// Prints where the person's files are: the install paths left in place and why via
/// `print_kept_install`, then the names left in the agent folder, the source checkout the installer
/// recorded, and how to remove the home.
fn print_kept(removal: &Removal) -> io::Result<()> {
    print_kept_install(removal);
    if optional_meta(&removal.agent_dir)?.is_none() {
        return Ok(());
    }
    let mut names: Vec<String> = dir_entries(&removal.agent_dir)?
        .iter()
        .filter_map(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect();
    names.sort();
    println!(
        "Your files are kept in {}: {}",
        removal.agent_dir.display(),
        if names.is_empty() {
            "nothing else".to_owned()
        } else {
            names.join(", ")
        }
    );
    if let Some(source) = &removal.source {
        println!("The source checkout is {source}: delete it yourself if you no longer need it.");
    }
    println!(
        "To remove them too, delete {} yourself. `frank uninstall --purge` does that only while Frank is still installed.",
        removal.home.display()
    );
    Ok(())
}

/// Stops the side panel started from `bin`. It outlives `frank daemon stop`, and would write its log
/// back into the agent folder.
fn stop_panels(bin: &Path) {
    let resolved = bin.canonicalize().unwrap_or_else(|_| bin.to_path_buf());
    for entry in process_table() {
        let ours = entry.comm == "frank-panel"
            && argv0_path(entry.pid).is_some_and(|path| {
                let path = Path::new(&path);
                path.starts_with(bin) || path.starts_with(&resolved)
            });
        if ours {
            // SAFETY: kill takes no pointers.
            unsafe { libc::kill(entry.pid, libc::SIGTERM) };
        }
    }
}

/// Stops one service job. A job that is not loaded has nothing to stop, so its exit status is not
/// read: the file removal that follows is what takes effect.
fn unload_service(unload: &Unload) {
    let (program, args) = match unload {
        Unload::Launchd(label) => (
            "launchctl",
            vec!["bootout".to_owned(), format!("gui/{}/{label}", uid())],
        ),
        Unload::Systemd(unit) => (
            "systemctl",
            vec![
                "--user".to_owned(),
                "disable".to_owned(),
                "--now".to_owned(),
                unit.clone(),
            ],
        ),
    };
    if let Err(error) = Command::new(program).args(&args).output() {
        eprintln!("frank: cannot run {program}: {error}");
    }
}

/// The real user id, for the launchd domain `gui/<uid>`.
fn uid() -> u32 {
    // SAFETY: getuid reads no memory.
    unsafe { libc::getuid() }
}

/// The installer entry names under the bin dir: `NAME`, `NAME.prev`, `assets`, `tools` and `launch-unit`.
fn install_names() -> Vec<String> {
    BINARIES
        .iter()
        .flat_map(|name| [(*name).to_owned(), format!("{name}.prev")])
        .chain(["assets", "tools", "launch-unit"].map(str::to_owned))
        .collect()
}

/// Whether `bin` is a real folder (following links) owned by this user and outside `SYSTEM_ROOTS`.
fn owned_install_dir(bin: &Path) -> io::Result<bool> {
    let meta = match fs::metadata(bin) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(at(bin, error)),
    };
    if !meta.is_dir() || meta.uid() != uid() {
        return Ok(false);
    }
    let canonical = bin.canonicalize().unwrap_or_else(|_| bin.to_path_buf());
    Ok(!SYSTEM_ROOTS
        .split_whitespace()
        .any(|root| canonical.starts_with(Path::new(root))))
}

/// Removes one item, printing what it did, and returns false when it could not.
fn apply(item: &Item) -> bool {
    let result = match &item.action {
        Action::Rewrite(text) => fs::write(&item.path, text).map(|()| "edited"),
        Action::File | Action::Tree => remove_entry(&item.path).map(|()| "removed"),
    };
    match result {
        Ok(verb) => {
            println!("{verb} {}", item.path.display());
            true
        }
        Err(error) => {
            eprintln!("frank: cannot remove {}: {error}", item.path.display());
            false
        }
    }
}

/// Removes whatever sits at `path` without following a link. Nothing there is not an error.
fn remove_entry(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Removes every empty folder under `root`, bottom-up, and `root` itself when that leaves it empty.
/// Links are never entered.
fn remove_empty_tree(root: &Path) -> io::Result<()> {
    if !is_real_dir(root)? {
        return Ok(());
    }
    for entry in dir_entries(root)? {
        remove_empty_tree(&entry)?;
    }
    remove_if_empty(root)
}

/// Removes `dir` when it is a folder with nothing in it. Anything else is left alone.
fn remove_if_empty(dir: &Path) -> io::Result<()> {
    if is_real_dir(dir)? && dir_entries(dir)?.is_empty() {
        fs::remove_dir(dir).map_err(|error| at(dir, error))?;
    }
    Ok(())
}

/// Whether a shipped file in the agent folder is still the bytes its non-empty record holds. An empty
/// record marks a file the user edited, so it never matches.
fn shipped_matches(record: &Path, file: &Path) -> io::Result<bool> {
    let recorded = fs::read(record).map_err(|error| at(record, error))?;
    if recorded.is_empty() || !is_real_file(file)? {
        return Ok(false);
    }
    Ok(fs::read(file).map_err(|error| at(file, error))? == recorded)
}

/// Whether `file` sits in the agent folder itself, not behind a linked folder that leads out of it.
fn inside(agent: &Path, file: &Path) -> bool {
    let parent = file.parent().and_then(|parent| parent.canonicalize().ok());
    let agent = agent.canonicalize().ok();
    parent
        .zip(agent)
        .is_some_and(|(parent, agent)| parent.starts_with(agent))
}

/// Whether the file at `path` names the bin dir: a service file whose text carries that path.
fn points_into(path: &Path, bin: &Path) -> io::Result<bool> {
    Ok(read_text_optional(path)?.is_some_and(|text| text.contains(&*bin.to_string_lossy())))
}

/// Whether the symbolic link at `path` leads into the installer's `.frank-install` folder.
fn points_into_install(path: &Path) -> io::Result<bool> {
    let target = fs::read_link(path).map_err(|error| at(path, error))?;
    Ok(target
        .components()
        .any(|part| part.as_os_str() == INSTALL_DIR))
}

/// The metadata of `path` without following a link, or `None` when nothing is there.
fn optional_meta(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(at(path, error)),
    }
}

/// Whether `path` is a folder itself, not a link to one.
fn is_real_dir(path: &Path) -> io::Result<bool> {
    Ok(optional_meta(path)?.is_some_and(|meta| meta.is_dir()))
}

/// Whether `path` is a file itself, not a link to one.
fn is_real_file(path: &Path) -> io::Result<bool> {
    Ok(optional_meta(path)?.is_some_and(|meta| meta.is_file()))
}

/// The entries directly under `dir`, unsorted. A folder that is not there, or is not a folder, has none.
fn dir_entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    if !is_real_dir(dir)? {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir).map_err(|error| at(dir, error))? {
        paths.push(entry.map_err(|error| at(dir, error))?.path());
    }
    Ok(paths)
}

/// Every file under `root`, a link counted as a file and never entered.
fn files_under(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for path in dir_entries(root)? {
        if is_real_dir(&path)? {
            files.extend(files_under(&path)?);
        } else {
            files.push(path);
        }
    }
    Ok(files)
}

/// The text of the file at `path`, or `None` when nothing is there. A link to a file is read.
fn read_text_optional(path: &Path) -> io::Result<Option<String>> {
    if optional_meta(path)?.is_none() {
        return Ok(None);
    }
    fs::read_to_string(path)
        .map(Some)
        .map_err(|error| at(path, error))
}

/// The same error kind as `error`, with `path` named in its message.
fn at(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

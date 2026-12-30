// Source: none (new code)
//! The agent folder `frank host update` keeps the same on a peer. This machine stages what it sends in a private
//! folder: its roles, rules, texts, base, playbooks and skills, the active profile's folder, its settings keys whose
//! scope is agent, and its models.toml without accounts or credential commands. A key whose scope is agent is sent,
//! and a key whose scope is machine never is. The peer keeps a backup taken before the seed, merges what arrives into
//! its own files, keeps its own machine fields and every machine-scope key, then says what differs from the backup
//! and fast-forwards its checkout of the repository.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use frank_fmt::text::first_nonblank_line;
use frank_fs::durable_write::{create_dir_all_private, durable_write};
use frank_runtime::runtime::setup::Setup;
use frank_settings::remote::Machine;
use frank_settings::repos::{self, ReposSettings};
use frank_settings::update::UpdateSettings;
use frank_settings::{Loaded, toml};
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, TableLike, Value};

use super::update_plan::receive_script;
use super::{UpdatePlan, load_setup, run_remote};
use crate::daemon_out;

/// The folders of the agent dir this machine owns and sends whole.
const SHARED_DIRS: [&str; 6] = ["roles", "rules", "texts", "base", "playbooks", SKILLS_DIR];

/// The skills folder of the agent dir, `[skills] dirName` in app.toml. Only links that stay inside it are sent.
const SKILLS_DIR: &str = "skills";

/// The entries left out of every sent folder, at any depth: a repository's history and installed packages.
const SKIPPED_NAMES: [&str; 2] = [".git", "node_modules"];

/// The settings.toml marker: the agent-scope keys the sender left out because a dynamic value held them. The peer
/// keeps its own value for each. `defaultProvider` and `defaultModel` are one pair: kept together or not at all.
const KEEP_PEER: &str = "keepPeer";

/// The fields of a `[[models]]` row that belong to a machine, not to the model.
const MACHINE_ROW_KEYS: [&str; 3] = ["accounts", "credentialCommand", "baseUrl"];

/// The models file in the agent dir. `frank_ai` reads the same name, and this crate does not depend on it.
const MODELS_FILE: &str = "models.toml";

/// The profile a launch starts from when `activeProfile` is unset or empty. `frank_loader::profile::DEFAULT_PROFILE`
/// holds the same name, but this crate does not depend on that one.
const DEFAULT_PROFILE: &str = "default";

/// The file the sender writes last, so the peer can tell a whole archive from one cut short.
const MARKER: &str = ".host-update-complete";

/// The backups folder under the agent dir, and the prefix every backup folder's name starts with.
const BACKUPS_DIR: &str = "_backups";
const BACKUP_PREFIX: &str = "host-update-";

/// The folder under the peer's staging folder where a replaced folder waits until the update is done.
const ASIDE_DIR: &str = ".old";

/// The fast-forward of a checkout after a landing, which `frank host receive` runs for its own checkout, to the
/// update's build commit when `--update-source` and `--update-sha` give one.
const CHECKOUT_FF: &str = include_str!("../../../../tools/checkout-ff.sh");

/// What `frank host update` sends one peer, read once from this machine before any peer is touched.
pub(super) struct Outgoing {
    /// Shared settings from the explicit global layers, or `None` when there are no such layers.
    settings: Option<String>,
    /// models.toml with each `accounts` and `credentialCommand` on a row or gateway marked as an empty array, or `None`
    /// without the file.
    models: Option<String>,
    /// Each shared folder that exists here, by its name under the agent dir, with its canonical path so a link
    /// into it is recognised.
    folders: Vec<(String, PathBuf)>,
    /// The names the archive carries, the marker last.
    members: Vec<String>,
    /// This repository's origin, without a `user:token@`, or `None` when it has no origin.
    pub(super) repo_url: Option<String>,
}

impl Outgoing {
    /// Reads what is sent from the agent dir, projects the loaded global settings files, and finds the origin of
    /// the repository the current directory is in.
    pub(super) fn read(agent_dir: &Path, global_only: &Loaded) -> Result<Self, String> {
        let shared = global_only
            .portable_global_settings()
            .map_err(|error| format!("{error:#}"))?;
        let profile = shared
            .as_ref()
            .and_then(|shared| shared.values.get("activeProfile"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .filter(|name| plain_name(name))
            .unwrap_or(DEFAULT_PROFILE);
        let profile_folder = format!("profiles/{profile}");
        let settings = shared
            .map(|mut shared| {
                if !shared.keep_peer.is_empty() {
                    let ids: Vec<toml::Value> = shared
                        .keep_peer
                        .iter()
                        .map(|id| toml::Value::String(id.clone()))
                        .collect();
                    shared.values.insert(KEEP_PEER.to_owned(), toml::Value::Array(ids));
                }
                toml::to_string(&shared.values)
            })
            .transpose()
            .map_err(|error| format!("encoding shared settings: {error}"))?;
        let mut names: Vec<String> = SHARED_DIRS.iter().map(|dir| (*dir).to_owned()).collect();
        names.push(profile_folder);
        let mut folders = Vec::new();
        for name in names {
            let path = agent_dir.join(&name);
            if path.is_dir() {
                let root = fs::canonicalize(&path)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                folders.push((name, root));
            }
        }
        let models = match read_optional(&agent_dir.join(MODELS_FILE))? {
            Some(text) => {
                let doc = parse_models(&text, "the sender's models.toml")?;
                Some(mark_secrets(doc).to_string())
            }
            None => None,
        };
        let mut members: Vec<String> = folders.iter().map(|(name, _)| name.clone()).collect();
        if settings.is_some() {
            members.push(frank_settings::FILE.to_owned());
        }
        if models.is_some() {
            members.push(MODELS_FILE.to_owned());
        }
        members.push(MARKER.to_owned());
        let repo_url = Command::new("git")
            .args(["remote", "get-url", "origin"])
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .filter(|url| !url.is_empty())
            .map(|url| without_userinfo(&url));
        Ok(Self {
            settings,
            models,
            folders,
            members,
            repo_url,
        })
    }

    /// Writes what is sent into `dir`: the shared folders with their links kept as links, the reduced
    /// settings.toml, the models.toml without secrets, and the marker.
    pub(super) fn stage(&self, dir: &Path) -> Result<(), String> {
        let sent: Vec<Sent> = self
            .folders
            .iter()
            .map(|(name, root)| Sent {
                root: root.clone(),
                name: PathBuf::from(name),
            })
            .collect();
        for (name, root) in &self.folders {
            let target = dir.join(name);
            create_parent(&target)?;
            copy_dir(root, &target, &sent, dir)?;
        }
        if let Some(text) = &self.settings {
            write_text(&dir.join(frank_settings::FILE), text)?;
        }
        if let Some(text) = &self.models {
            write_text(&dir.join(MODELS_FILE), text)?;
        }
        write_text(&dir.join(MARKER), "")
    }

    /// The `tar` arguments that archive the staged folder `stage`. The links in it are archived as links (no `-h`).
    /// `frank host update --dry-run` prints these same arguments.
    pub(super) fn tar_args(&self, stage: &Path) -> Vec<String> {
        // `--no-xattrs` stops a Linux peer's tar warning about the macOS extended headers this archive carries.
        let mut args: Vec<String> = ["--no-xattrs", "-c", "-f", "-", "-C"]
            .map(str::to_owned)
            .into();
        args.push(stage.display().to_string());
        args.extend(self.members.iter().cloned());
        args
    }
}

/// A folder the sender sends, its canonical path in the agent dir and its name there.
struct Sent {
    root: PathBuf,
    name: PathBuf,
}

/// Sends this machine's agent folder to the peer, which keeps it with `frank host receive --backup`, and returns
/// the peer's output. It runs on every update, also when the peer already runs this build, after the peer's
/// backup and seed and before its daemon is reloaded, so the reloaded daemon reads the new files. The peer's
/// failure is reported in place of the tar's when both fail.
pub(super) fn send_agent_folder(
    row: &Machine,
    plan: &UpdatePlan<'_>,
    outgoing: &Outgoing,
    backup: &str,
    source: &str,
    commit: &str,
) -> Result<String, String> {
    let stage = scratch_dir()?;
    outgoing.stage(&stage.0)?;
    let mut tar = Command::new("tar")
        .args(outgoing.tar_args(&stage.0))
        .env("COPYFILE_DISABLE", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| format!("tar: {error}"))?;
    let stdin = tar.stdout.take().map(Stdio::from);
    let peer = run_remote(
        row,
        plan,
        &receive_script(row, plan, outgoing.repo_url.as_deref(), backup, source, commit),
        stdin,
    );
    let status = tar.wait().map_err(|error| format!("tar: {error}"))?;
    let lines = peer?;
    if !status.success() {
        return Err(format!("tar exited with {status}"));
    }
    Ok(lines)
}

/// `frank host backup`, run by `frank host update` before the seed: copies this agent dir's shared folders, its
/// profiles, settings.toml and models.toml into a new `_backups/host-update-<time>` folder, and prints that folder's
/// path. Only the agent dir is read, not the full setup: before the seed the settings may name roles that are not
/// copied yet (see `frank-update`'s init).
pub fn backup() -> ExitCode {
    let agent_dir = match frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)
        .and_then(|app| frank_config::app::process_agent_dir(&app))
    {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("frank: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let dir = match make_backup(&agent_dir) {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("frank: {error}");
            return ExitCode::FAILURE;
        }
    };
    // The removed keys leave the peer file here, after the backup that keeps them and before the seed, which
    // refuses them. Each removal is printed before the folder, which stays the last line: the update reads that one.
    match remove_removed_keys(&dir.to_string_lossy()) {
        Ok(lines) => daemon_out::code(
            lines
                .iter()
                .chain(std::iter::once(&dir.display().to_string()))
                .try_for_each(|line| daemon_out::line(line)),
            ExitCode::SUCCESS,
        ),
        Err(error) => {
            eprintln!("frank: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Makes a new backup folder under `agent_dir`'s `_backups`, owner-only and never an existing one, and copies
/// into it what `backed_names` lists that exists.
fn make_backup(agent_dir: &Path) -> Result<PathBuf, String> {
    let root = agent_dir.join(BACKUPS_DIR);
    create_dir_all_private(&root).map_err(|error| format!("{}: {error}", root.display()))?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let dir = root.join(format!("{BACKUP_PREFIX}{stamp}"));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|error| format!("{}: {error}", dir.display()))?;
    for name in backed_names() {
        let src = agent_dir.join(name);
        if fs::symlink_metadata(&src).is_ok() {
            copy_top(&src, &dir.join(name))?;
        }
    }
    Ok(dir)
}

/// `frank host receive --backup PATH [--repo-url URL] [--update-source PATH --update-sha SHA]`, run by `frank host
/// update` on the machine being updated. Keeps the agent folder sent on stdin, then reports what differs from the backup
/// `frank host backup` made before the seed, and removes that backup when nothing does. Then fast-forwards this
/// machine's checkout of `repo_url`, to the commit `update_sha` names under `update_source` when they are given. Its
/// lines go to stdout; a failure is `frank: ...` on stderr and exit 1. A transfer cut short changes nothing else.
///
/// The settings a removed key left behind come out before the load below, which refuses a settings.toml that still
/// holds one. The backup `frank host backup` made still holds them.
pub fn receive(
    trust_override: Option<bool>,
    repo_url: Option<&str>,
    backup: &str,
    update_source: Option<&str>,
    update_sha: Option<&str>,
) -> ExitCode {
    let removed = match remove_removed_keys(backup) {
        Ok(lines) => lines,
        Err(error) => {
            eprintln!("frank: {error}");
            return ExitCode::FAILURE;
        }
    };
    let setup = match load_setup(trust_override) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    match receive_agent_folder(&setup, repo_url, backup, update_source, update_sha) {
        Ok(lines) => daemon_out::code(
            removed
                .iter()
                .chain(lines.iter())
                .try_for_each(|line| daemon_out::line(line)),
            ExitCode::SUCCESS,
        ),
        Err(error) => {
            // The removal is already written: say so, so a failed transfer does not hide it.
            for line in &removed {
                eprintln!("frank: {line}");
            }
            eprintln!("frank: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Removes each settings key the program removed from this agent dir's settings.toml, and returns a line naming
/// each one. A file with none is left as it is.
fn remove_removed_keys(backup: &str) -> Result<Vec<String>, String> {
    // The agent dir from app.toml alone: loading the settings here would refuse the removed key.
    let agent_dir = frank_config::app::version_agent_dir(frank_theme::chat_theme::reject_moved_keys)
        .map_err(|error| format!("{error:#}"))?;
    // The backup must be checked before the peer file changes, so a bad backup changes nothing.
    checked_backup(&agent_dir, backup)?;
    let path = top_path(&agent_dir, frank_settings::FILE);
    let Some(text) = read_optional(&path)? else {
        return Ok(Vec::new());
    };
    let mut doc = parse_doc(&text, "the peer's settings.toml")?;
    let mut lines = Vec::new();
    for id in frank_settings::removed_key_ids() {
        let keys = settings_path(id);
        if let Some(item) = item_at(doc.as_table(), &keys) {
            lines.push(format!(
                "settings.toml: removed {id}, which this version no longer has: {}; the backup keeps it",
                item.to_string().split_whitespace().collect::<Vec<_>>().join(" ")
            ));
            remove_at(doc.as_table_mut(), &keys);
        }
    }
    if !lines.is_empty() {
        durable_write(&path, doc.to_string().as_bytes())
            .map_err(|error| format!("{}: {error:#}", path.display()))?;
    }
    Ok(lines)
}

/// Stages the archive, computes every merged file before anything changes, then moves each changed folder into
/// place (the old one waits in the stage until the end) and writes each changed file. Returns the output lines.
fn receive_agent_folder(
    setup: &Setup,
    repo_url: Option<&str>,
    backup: &str,
    update_source: Option<&str>,
    update_sha: Option<&str>,
) -> Result<Vec<String>, String> {
    let agent_dir = setup.agent_dir.as_path();
    let backup = checked_backup(agent_dir, backup)?;
    let stage_path = agent_dir.join(format!(".host-update-{}", std::process::id()));
    // A run that crashed after staging left this folder under the same pid: it is cleared, not reused.
    match remove_tree(&stage_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("{}: {error}", stage_path.display())),
    }
    fs::create_dir(&stage_path).map_err(|error| format!("{}: {error}", stage_path.display()))?;
    let stage = Scratch(stage_path);
    let tar = Command::new("tar")
        .args(["-x", "-f", "-", "-C"])
        .arg(&stage.0)
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("tar: {error}"))?;
    // tar stops at its end-of-archive marker; drain the rest so the sender's padding does not break the pipe.
    io::copy(&mut io::stdin(), &mut io::sink()).map_err(|error| format!("stdin: {error}"))?;
    if !tar.status.success() {
        let stderr = String::from_utf8_lossy(&tar.stderr);
        return Err(format!(
            "tar: {}",
            first_nonblank_line(&stderr).unwrap_or("failed")
        ));
    }
    if !stage.0.join(MARKER).is_file() {
        return Err("the agent folder arrived incomplete; none of it was applied".to_owned());
    }

    let peer_models = read_optional(&top_path(agent_dir, MODELS_FILE))?;
    let (models, left) = match read_optional(&stage.0.join(MODELS_FILE))? {
        Some(sent) => merge_models(peer_models.as_deref(), &sent)?,
        None => (None, BTreeSet::new()),
    };
    let mut notes = Vec::new();
    let settings = if let Some(sent) = read_optional(&stage.0.join(frank_settings::FILE))? {
        let nominal = agent_dir.join(frank_settings::FILE);
        let peer_layer =
            frank_settings::try_resolved_layer_path(&nominal).map_err(|error| error.to_string())?;
        if peer_layer != nominal {
            // A new settings.toml would hide every private setting in the active YAML file.
            let name = peer_layer.file_name().unwrap_or(peer_layer.as_os_str());
            notes.push(format!(
                "settings.toml: skipped settings transfer; peer uses {}",
                name.to_string_lossy()
            ));
            None
        } else {
            let path = top_path(agent_dir, frank_settings::FILE);
            let peer = read_optional(&path)?;
            // The models.toml the peer holds after this update: the merged text, or its own file when none came.
            let effective = models.as_deref().or(peer_models.as_deref());
            let (text, note) = merge_settings(agent_dir, peer.as_deref(), &sent, effective)?;
            notes.extend(note);
            (peer.as_deref() != Some(text.as_str())).then_some((path, text))
        }
    } else {
        None
    };
    let mut folders = Vec::new();
    for rel in
        staged_folders(&stage.0).map_err(|error| format!("{}: {error}", stage.0.display()))?
    {
        let peer = top_path(agent_dir, &rel);
        let same = same_entry(&stage.0.join(&rel), &peer)
            .map_err(|error| format!("{}: {error}", peer.display()))?;
        if !same {
            folders.push(rel);
        }
    }

    let aside_root = stage.0.join(ASIDE_DIR);
    for rel in folders {
        let peer_path = top_path(agent_dir, &rel);
        let staged_path = stage.0.join(&rel);
        let aside = aside_root.join(&rel);
        let had_peer = fs::symlink_metadata(&peer_path).is_ok();
        if had_peer {
            create_parent(&aside)?;
            rename(&peer_path, &aside)?;
        }
        create_parent(&peer_path)?;
        if let Err(error) = fs::rename(&staged_path, &peer_path) {
            if had_peer {
                let _ = fs::rename(&aside, &peer_path);
            }
            return Err(format!(
                "{} to {}: {error}",
                staged_path.display(),
                peer_path.display()
            ));
        }
    }
    if let Some((path, text)) = settings {
        durable_write(&path, text.as_bytes())
            .map_err(|error| format!("{}: {error:#}", path.display()))?;
    }
    if let Some(text) = &models
        && peer_models.as_deref() != Some(text.as_str())
    {
        let path = top_path(agent_dir, MODELS_FILE);
        durable_write(&path, text.as_bytes())
            .map_err(|error| format!("{}: {error:#}", path.display()))?;
    }

    // The backup holds what the peer had before the seed and this update, so a name that differs from it is
    // what this update and the seed changed, and a name the backup lacks is one this update added.
    let mut changed = Vec::new();
    for name in backed_names() {
        if !same_entry(&backup.join(name), &top_path(agent_dir, name))
            .map_err(|error| format!("{name}: {error}"))?
        {
            changed.push(name);
        }
    }
    let mut lines = vec![if changed.is_empty() {
        remove_tree(&backup).map_err(|error| format!("{}: {error}", backup.display()))?;
        "agent folder: already the same".to_owned()
    } else {
        format!(
            "agent folder: updated {}; backup {}",
            changed.join(", "),
            backup.display()
        )
    }];
    if !left.is_empty() {
        let providers: BTreeSet<&str> =
            left.iter().map(|(provider, _)| provider.as_str()).collect();
        lines.push(format!(
            "models.toml: left out rows for {}: this machine has no row for them to take a login from",
            providers.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    lines.extend(notes);
    if let Some(url) = repo_url {
        lines.extend(fast_forward_checkout(setup, url, update_source, update_sha)?);
    }
    Ok(lines)
}

/// The backup named by `--backup`, which must be a `host-update-` folder directly under the agent dir's `_backups`.
/// Only such a folder is ever removed by a receive.
fn checked_backup(agent_dir: &Path, backup: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(backup);
    let backups = agent_dir.join(BACKUPS_DIR);
    let direct = path.parent() == Some(backups.as_path());
    let named = path
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(BACKUP_PREFIX));
    if direct && named && path.is_dir() {
        Ok(path)
    } else {
        Err(format!(
            "{backup} is not a {BACKUP_PREFIX} folder under {}",
            backups.display()
        ))
    }
}

/// The names a backup holds and a receive compares: the shared folders, the profiles folder, settings.toml and
/// models.toml.
fn backed_names() -> Vec<&'static str> {
    SHARED_DIRS
        .iter()
        .copied()
        .chain(["profiles", frank_settings::FILE, MODELS_FILE])
        .collect()
}

/// A directory removed when the guard drops, on every path out of the function that made it.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

/// A new private directory under the system temp dir, removed when the guard drops.
fn scratch_dir() -> Result<Scratch, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let path =
        std::env::temp_dir().join(format!("frank-agent-sync-{}-{nanos}", std::process::id()));
    create_dir_all_private(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(Scratch(path))
}

/// Copies the folder `src` to `dst` for the sender, without the entries `SKIPPED_NAMES` lists. A link whose target
/// lies in one of the sent folders becomes a relative link to the same place in the stage. A link that resolves
/// elsewhere, or into a left-out entry, is copied as its content, and a dangling link is kept as it is. In the skills
/// folder a link is sent only when its target is sent in that folder too, and every other link is left out. File modes
/// are kept.
fn copy_dir(src: &Path, dst: &Path, sent: &[Sent], stage: &Path) -> Result<(), String> {
    fs::create_dir(dst).map_err(|error| format!("{}: {error}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|error| format!("{}: {error}", src.display()))? {
        let entry = entry.map_err(|error| format!("{}: {error}", src.display()))?;
        let name = entry.file_name();
        if skipped(&name) {
            continue;
        }
        copy_node(&entry.path(), &dst.join(name), sent, stage)?;
    }
    // The mode is set after the children, so a read-only folder still gets its files.
    let perms = fs::symlink_metadata(src)
        .map_err(|error| format!("{}: {error}", src.display()))?
        .permissions();
    fs::set_permissions(dst, perms).map_err(|error| format!("{}: {error}", dst.display()))
}

/// Whether an entry with this name is left out of the sent folders.
fn skipped(name: &OsStr) -> bool {
    SKIPPED_NAMES.iter().any(|skip| name == *skip)
}

/// One entry for the sender's stage: a link, a folder or a file.
fn copy_node(src: &Path, dst: &Path, sent: &[Sent], stage: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(src).map_err(|error| format!("{}: {error}", src.display()))?;
    if meta.file_type().is_symlink() {
        return copy_link(src, dst, sent, stage);
    }
    if meta.is_dir() {
        return copy_dir(src, dst, sent, stage);
    }
    fs::copy(src, dst)
        .map(|_| ())
        .map_err(|error| format!("{}: {error}", src.display()))
}

/// A link for the sender's stage: see `copy_dir`.
fn copy_link(src: &Path, dst: &Path, sent: &[Sent], stage: &Path) -> Result<(), String> {
    let in_skills = dst.starts_with(stage.join(SKILLS_DIR));
    let Ok(resolved) = fs::canonicalize(src) else {
        if in_skills {
            return Ok(());
        }
        let text = fs::read_link(src).map_err(|error| format!("{}: {error}", src.display()))?;
        return link_at(&text, dst);
    };
    let folders = sent
        .iter()
        .filter(|folder| !in_skills || folder.name == Path::new(SKILLS_DIR));
    if let Some(target) = sent_target(&resolved, folders, stage) {
        let parent = dst.parent().unwrap_or(stage);
        return link_at(&relative_to(parent, &target), dst);
    }
    if in_skills {
        return Ok(());
    }
    copy_node(&resolved, dst, sent, stage)
}

/// Where a resolved path lies in the stage, when it is inside one of `folders` and no skipped entry holds it.
fn sent_target<'a>(
    resolved: &Path,
    mut folders: impl Iterator<Item = &'a Sent>,
    stage: &Path,
) -> Option<PathBuf> {
    folders.find_map(|folder| {
        let rest = resolved.strip_prefix(&folder.root).ok()?;
        let left_out = rest.components().any(|part| skipped(part.as_os_str()));
        (!left_out).then(|| stage.join(&folder.name).join(rest))
    })
}

/// The relative path from the directory `from` to `to`, both absolute: `.` when they are the same.
fn relative_to(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    for part in &to[common..] {
        out.push(part.as_os_str());
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Copies a top-level entry of the agent dir for the backup. A link there is followed, so the backup holds the
/// content it resolves to: a dotfile setup links a whole folder or file. A dangling link is kept as a link.
fn copy_top(src: &Path, dst: &Path) -> Result<(), String> {
    match fs::canonicalize(src) {
        Ok(real) => copy_verbatim(&real, dst),
        Err(_) => copy_verbatim(src, dst),
    }
}

/// The path `rel` names under the agent dir, with a top-level link followed: a folder or file the agent dir links to
/// is read and written where it really is, so the link stays. A dangling link is used as it is.
fn top_path(agent_dir: &Path, rel: &str) -> PathBuf {
    let (first, rest) = rel.split_once('/').unwrap_or((rel, ""));
    let top = agent_dir.join(first);
    let root = match fs::symlink_metadata(&top) {
        Ok(meta) if meta.file_type().is_symlink() => fs::canonicalize(&top).unwrap_or(top),
        _ => top,
    };
    if rest.is_empty() {
        root
    } else {
        root.join(rest)
    }
}

/// Removes `path` and everything under it. A folder copied with a read-only mode is made owner-writable first, so
/// its files can be removed. Links are not followed.
fn remove_tree(path: &Path) -> io::Result<()> {
    make_writable(path)?;
    fs::remove_dir_all(path)
}

fn make_writable(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Ok(());
    }
    let mut perms = meta.permissions();
    perms.set_mode(perms.mode() | 0o700);
    fs::set_permissions(path, perms)?;
    for entry in fs::read_dir(path)? {
        make_writable(&entry?.path())?;
    }
    Ok(())
}

/// Copies `src` to `dst` exactly: a link is copied as the link it is, a folder recursively, with its mode kept. The
/// backup uses it.
fn copy_verbatim(src: &Path, dst: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(src).map_err(|error| format!("{}: {error}", src.display()))?;
    if meta.file_type().is_symlink() {
        let text = fs::read_link(src).map_err(|error| format!("{}: {error}", src.display()))?;
        return link_at(&text, dst);
    }
    if meta.is_dir() {
        fs::create_dir(dst).map_err(|error| format!("{}: {error}", dst.display()))?;
        for entry in fs::read_dir(src).map_err(|error| format!("{}: {error}", src.display()))? {
            let entry = entry.map_err(|error| format!("{}: {error}", src.display()))?;
            copy_verbatim(&entry.path(), &dst.join(entry.file_name()))?;
        }
        // The mode is set after the children, so a read-only folder still gets its files.
        return fs::set_permissions(dst, meta.permissions())
            .map_err(|error| format!("{}: {error}", dst.display()));
    }
    fs::copy(src, dst)
        .map(|_| ())
        .map_err(|error| format!("{}: {error}", src.display()))
}

fn link_at(text: &Path, dst: &Path) -> Result<(), String> {
    symlink(text, dst).map_err(|error| format!("{}: {error}", dst.display()))
}

/// Whether `a` and `b` are the same entry: two links with the same text, two folders with the same mode, names and
/// the same entries under them, or two files with the same mode and bytes. A link is never followed. A missing entry
/// is the same only as another missing one.
fn same_entry(a: &Path, b: &Path) -> io::Result<bool> {
    let (meta_a, meta_b) = match (optional_meta(a)?, optional_meta(b)?) {
        (None, None) => return Ok(true),
        (Some(meta_a), Some(meta_b)) => (meta_a, meta_b),
        _ => return Ok(false),
    };
    let (kind_a, kind_b) = (meta_a.file_type(), meta_b.file_type());
    if kind_a.is_symlink() && kind_b.is_symlink() {
        return Ok(fs::read_link(a)? == fs::read_link(b)?);
    }
    if kind_a.is_dir() && kind_b.is_dir() {
        if meta_a.permissions().mode() != meta_b.permissions().mode() {
            return Ok(false);
        }
        let names = |dir: &Path| -> io::Result<BTreeSet<OsString>> {
            fs::read_dir(dir)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect()
        };
        let names_a = names(a)?;
        if names_a != names(b)? {
            return Ok(false);
        }
        for name in &names_a {
            if !same_entry(&a.join(name), &b.join(name))? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    if kind_a.is_file() && kind_b.is_file() {
        if meta_a.permissions().mode() != meta_b.permissions().mode() {
            return Ok(false);
        }
        return Ok(fs::read(a)? == fs::read(b)?);
    }
    Ok(false)
}

/// The metadata of `path` without following a link, `None` when nothing is there.
fn optional_meta(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The staged folders, named as `SHARED_DIRS` and `profiles/<name>` are.
fn staged_folders(stage: &Path) -> io::Result<Vec<String>> {
    let mut folders: Vec<String> = SHARED_DIRS
        .iter()
        .filter(|dir| stage.join(dir).is_dir())
        .map(|dir| (*dir).to_owned())
        .collect();
    let profiles = stage.join("profiles");
    if profiles.is_dir() {
        for entry in fs::read_dir(&profiles)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                folders.push(format!("profiles/{}", entry.file_name().to_string_lossy()));
            }
        }
    }
    Ok(folders)
}

/// The peer's settings.toml with each shared key replaced by the sender's: a key the sender has takes the sender's
/// value, and a key the sender lacks is removed from the peer. Every other line of the peer's text stays as it is.
/// When every copied key already holds the sender's value, the peer's own text is returned: comments, key order and
/// table style are not a difference.
/// The default model and its `defaultProvider` are copied together, and only when the sender did not omit a
/// dynamic model key and the peer's catalog resolves the pair (`check_default_model`, over the `models` text the
/// peer will hold and the agent dir's relay rows). Otherwise both keep the peer's values, and the reason is returned.
fn merge_settings(
    agent_dir: &Path,
    peer: Option<&str>,
    sent: &str,
    models: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let sent_doc = parse_doc(sent, "the sender's settings.toml")?;
    let keep_peer: Vec<String> = sent_doc
        .get(KEEP_PEER)
        .and_then(Item::as_array)
        .map(|ids| ids.iter().filter_map(|id| id.as_str()).map(str::to_owned).collect())
        .unwrap_or_default();
    let shared = shared_part(&sent_doc);
    let mut doc = match peer {
        Some(text) => parse_doc(text, "the peer's settings.toml")?,
        None => DocumentMut::new(),
    };
    // The default model and the provider a bare id resolves under are one value: copied together, or not at all. The
    // peer keeps its pair exactly when there is a note saying why.
    let pair = ["defaultProvider", "defaultModel"];
    let note = if keep_peer.iter().any(|id| pair.contains(&id.as_str())) {
        // Omitted dynamic values are not absent settings: don't clear the pair or validate a substitute.
        Some("settings.toml: kept defaultProvider and defaultModel: sender's pair holds a dynamic value".to_owned())
    } else {
        let provider = shared.as_table().get("defaultProvider").and_then(Item::as_str);
        match shared.as_table().get("defaultModel").and_then(Item::as_str) {
            Some(model) if !model.is_empty() => {
                frank_settings::model_sets::check_default_model(models, agent_dir, provider, model)
                    .err()
                    .map(|reason| {
                        let value = doc
                            .as_table()
                            .get("defaultModel")
                            .and_then(Item::as_str)
                            .unwrap_or("unset");
                        format!("settings.toml: kept defaultModel {value}: {reason}")
                    })
            }
            _ => None,
        }
    };
    let copied: Vec<Vec<&str>> = frank_settings::agent_keys()
        .filter(|id| !pair.contains(id) && !keep_peer.iter().any(|kept| kept == *id))
        .chain(pair.into_iter().filter(|_| note.is_none()))
        .map(settings_path)
        .collect();
    if let Some(text) = peer {
        let peer_values = parse_values(text, "the peer's settings.toml")?;
        let sent_values = parse_values(sent, "the sender's settings.toml")?;
        if copied
            .iter()
            .all(|path| value_at(&peer_values, path) == value_at(&sent_values, path))
        {
            return Ok((text.to_owned(), note));
        }
    }
    for path in &copied {
        match item_at(shared.as_table(), path) {
            Some(item) => set_at(doc.as_table_mut(), path, item),
            None => remove_at(doc.as_table_mut(), path),
        }
    }
    Ok((doc.to_string(), note))
}

/// The models.toml the peer keeps, and the `(provider, id)` of each row it leaves out. It is the sender's document in
/// its order, where each `[[models]]` row takes its machine fields (`MACHINE_ROW_KEYS`) from the peer's row of the
/// same provider and id. Without that row, the login comes from the peer's first row of that provider which has one
/// (`has_login`): an overlay row with no login donates nothing. A row still marked after that (see `mark_secrets`)
/// has no login on this machine, and a row naming a gateway the merged `[gateways]` lacks cannot load: both are left
/// out. A peer row that no kept row replaces is kept after them, and the peer's other top-level keys are kept. With
/// no peer file and no rows left, there is no text to write. A merge over its own output gives the same text.
fn merge_models(
    peer: Option<&str>,
    sent: &str,
) -> Result<(Option<String>, BTreeSet<(String, String)>), String> {
    let peer_doc = match peer {
        Some(text) => parse_models(text, "the peer's models.toml")?,
        None => DocumentMut::new(),
    };
    let mut doc = parse_models(sent, "the sender's models.toml")?;
    let peer_rows: Vec<&Table> = models_rows(&peer_doc).unwrap_or_default();
    let peer_keys: Vec<Option<(String, String)>> =
        peer_rows.iter().map(|row| row_key(row)).collect();
    let sent_keys: Vec<Option<(String, String)>> = models_rows(&doc)
        .unwrap_or_default()
        .iter()
        .map(|row| row_key(row))
        .collect();

    let mut updates: Vec<(usize, &'static str, Option<Item>)> = Vec::new();
    for (index, key) in sent_keys.iter().enumerate() {
        let Some((provider, id)) = key else {
            continue;
        };
        let same = peer_keys.iter().position(|other| {
            other
                .as_ref()
                .is_some_and(|(p, i)| p == provider && i == id)
        });
        let by_login = || {
            peer_rows.iter().position(|row| {
                row.get("provider").and_then(Item::as_str) == Some(provider.as_str())
                    && has_login(row)
            })
        };
        let same_key = same.is_some();
        let Some(peer_index) = same.or_else(by_login) else {
            continue;
        };
        for field in MACHINE_ROW_KEYS {
            let mut item = peer_rows[peer_index].get(field);
            if field == "baseUrl" && !same_key && item.is_none() {
                // The login is another row's: this row takes the peer's own endpoint for the provider, never the
                // sender's, so the login is not sent to this machine's endpoint.
                item = peer_rows.iter().find_map(|row| {
                    (row.get("provider").and_then(Item::as_str) == Some(provider.as_str()))
                        .then(|| row.get(field))
                        .flatten()
                });
            }
            match item {
                Some(item) => updates.push((index, field, Some(item.clone()))),
                None if field != "baseUrl" || !same_key => updates.push((index, field, None)),
                None => {}
            }
        }
    }
    if let Some(rows) = doc
        .as_table_mut()
        .get_mut("models")
        .and_then(Item::as_array_of_tables_mut)
    {
        for (index, field, value) in updates {
            if let Some(row) = rows.get_mut(index) {
                match value {
                    Some(item) => put(row, field, item),
                    None => {
                        row.remove(field);
                    }
                }
            }
        }
    }
    let names = merge_gateways(&peer_doc, &mut doc);
    let mut kept = ArrayOfTables::new();
    let mut left = BTreeSet::new();
    for row in models_rows(&doc).unwrap_or_default() {
        let gateway_missing = row
            .get("gateway")
            .and_then(Item::as_str)
            .is_some_and(|name| !names.contains(name));
        if marked(row) || gateway_missing {
            if let Some(key) = row_key(row) {
                left.insert(key);
            }
        } else {
            kept.push(detached(row));
        }
    }
    let kept_keys: Vec<Option<(String, String)>> = kept.iter().map(row_key).collect();
    for (row, key) in peer_rows.iter().zip(&peer_keys) {
        if !kept_keys.contains(key) {
            kept.push(detached(row));
        }
    }
    if kept.is_empty() {
        if peer.is_none() {
            return Ok((None, left));
        }
        doc.as_table_mut().remove("models");
    } else {
        put(doc.as_table_mut(), "models", Item::ArrayOfTables(kept));
    }
    for (key, item) in peer_doc.as_table().iter() {
        if key != "models" && doc.as_table().get(key).is_none() {
            doc.as_table_mut().insert(key, detached_item(item));
        }
    }
    Ok((Some(doc.to_string()), left))
}

/// The `[gateways]` of the merged models.toml, and their names. Every peer entry is kept as it is. A sender entry
/// whose name the peer lacks is added unless it carries a mark (see `mark_secrets`): a marked entry cannot load
/// here, so it is left out, and so is each row that names it. The sender's table is replaced by the result, so no
/// mark reaches the file.
fn merge_gateways(peer: &DocumentMut, doc: &mut DocumentMut) -> BTreeSet<String> {
    let mut merged = match peer.as_table().get("gateways").and_then(Item::as_table) {
        Some(table) => detached(table),
        None => Table::new(),
    };
    if let Some(sent) = doc.as_table().get("gateways").and_then(Item::as_table) {
        for (name, item) in sent.iter() {
            let marked_entry = item.as_table_like().is_some_and(marked);
            if merged.get(name).is_none() && !marked_entry {
                merged.insert(name, detached_item(item));
            }
        }
    }
    let names: BTreeSet<String> = merged.iter().map(|(name, _)| name.to_owned()).collect();
    if merged.is_empty() {
        doc.as_table_mut().remove("gateways");
    } else {
        put(doc.as_table_mut(), "gateways", Item::Table(merged));
    }
    names
}

/// The models.toml a peer receives. Each `accounts` and `credentialCommand` on a `[[models]]` row or a `[gateways]`
/// entry becomes an empty array, so no account name or key command leaves this machine. The empty array is the
/// mark of a login the peer must take from its own row (see `merge_models`). `baseUrl` stays, since a row the peer
/// lacks needs it.
fn mark_secrets(mut doc: DocumentMut) -> DocumentMut {
    if let Some(rows) = doc
        .as_table_mut()
        .get_mut("models")
        .and_then(Item::as_array_of_tables_mut)
    {
        for index in 0..rows.len() {
            if let Some(row) = rows.get_mut(index) {
                mark(row);
            }
        }
    }
    let names: Vec<String> = doc
        .as_table()
        .get("gateways")
        .and_then(Item::as_table_like)
        .map(|gateways| gateways.iter().map(|(name, _)| name.to_owned()).collect())
        .unwrap_or_default();
    for name in names {
        if let Some(gateway) = doc
            .as_table_mut()
            .get_mut("gateways")
            .and_then(Item::as_table_like_mut)
            .and_then(|gateways| gateways.get_mut(&name))
            .and_then(Item::as_table_like_mut)
        {
            mark(gateway);
        }
    }
    doc
}

/// Replaces each login field `table` holds with an empty array: the mark. A field that holds nothing is removed, so
/// the peer is never told that a login is owed where there is none.
fn mark(table: &mut dyn TableLike) {
    for field in ["accounts", "credentialCommand"] {
        let holds = table.get(field).map(holds_login);
        match holds {
            Some(true) => put(table, field, Item::Value(Value::Array(Array::new()))),
            Some(false) => {
                table.remove(field);
            }
            None => {}
        }
    }
}

/// Whether a login field holds something: a non-empty array, or a non-empty string.
fn holds_login(item: &Item) -> bool {
    match item.as_array() {
        Some(array) => !array.is_empty(),
        None => item.as_str().is_none_or(|text| !text.is_empty()),
    }
}

/// Whether a row holds a login: an `accounts` or `credentialCommand` that holds something.
fn has_login(row: &Table) -> bool {
    ["accounts", "credentialCommand"]
        .iter()
        .any(|field| row.get(field).is_some_and(holds_login))
}

/// Parses a models.toml text. The catalog reads `models` as a list of tables and `gateways` as a table, and either
/// may be written inline (`models = [ {...} ]`). Both are turned into `[[models]]` rows and a `[gateways]` table
/// here, so the marks and the merge see every row and entry.
fn parse_models(text: &str, label: &str) -> Result<DocumentMut, String> {
    let mut doc = parse_doc(text, label)?;
    let inline_rows = matches!(
        doc.as_table().get("models"),
        Some(Item::Value(Value::Array(_)))
    );
    if inline_rows
        && let Some(Item::Value(Value::Array(array))) = doc.as_table_mut().remove("models")
    {
        let mut rows = ArrayOfTables::new();
        for value in array {
            let Value::InlineTable(row) = value else {
                return Err(format!("{label}: models must be tables"));
            };
            rows.push(row.into_table());
        }
        doc.as_table_mut()
            .insert("models", Item::ArrayOfTables(rows));
    }
    let inline_gateways = matches!(
        doc.as_table().get("gateways"),
        Some(Item::Value(Value::InlineTable(_)))
    );
    if inline_gateways
        && let Some(Item::Value(Value::InlineTable(gateways))) =
            doc.as_table_mut().remove("gateways")
    {
        doc.as_table_mut()
            .insert("gateways", Item::Table(gateways.into_table()));
    }
    Ok(doc)
}

/// Whether `table` carries a mark: a login field that is an empty array.
fn marked(table: &dyn TableLike) -> bool {
    ["accounts", "credentialCommand"].iter().any(|field| {
        table
            .get(field)
            .and_then(Item::as_array)
            .is_some_and(Array::is_empty)
    })
}

/// The `[[models]]` rows of a models document, `None` when it has none.
fn models_rows(doc: &DocumentMut) -> Option<Vec<&Table>> {
    doc.as_table()
        .get("models")
        .and_then(Item::as_array_of_tables)
        .map(|rows| rows.iter().collect())
}

/// The (provider, id) of a `[[models]]` row, `None` when either is missing or not a string.
fn row_key(row: &Table) -> Option<(String, String)> {
    Some((
        row.get("provider")?.as_str()?.to_owned(),
        row.get("id")?.as_str()?.to_owned(),
    ))
}

/// Keeps only the agent-scope keys of `doc`, the same keys the sender sends.
fn shared_part(doc: &DocumentMut) -> DocumentMut {
    let mut shared = DocumentMut::new();
    for id in frank_settings::agent_keys() {
        let path = settings_path(id);
        if let Some(item) = item_at(doc.as_table(), &path) {
            set_at(shared.as_table_mut(), &path, item);
        }
    }
    shared
}

/// Splits a shared key path for the receiver: `task.presets` is `task` then `presets`.
fn settings_path(id: &str) -> Vec<&str> {
    id.split('.').collect()
}

/// The value at `path` under `table`, following tables and inline tables.
fn item_at<'a>(table: &'a dyn TableLike, path: &[&str]) -> Option<&'a Item> {
    let (key, rest) = path.split_first()?;
    let item = table.get(key)?;
    if rest.is_empty() {
        Some(item)
    } else {
        item_at(item.as_table_like()?, rest)
    }
}

/// The semantic value at `path` under `table`, found as `item_at` finds the item.
fn value_at<'a>(table: &'a toml::Table, path: &[&str]) -> Option<&'a toml::Value> {
    let (key, rest) = path.split_first()?;
    let value = table.get(*key)?;
    if rest.is_empty() {
        Some(value)
    } else {
        value_at(value.as_table()?, rest)
    }
}

/// Puts `item` at `key` in `table`. An existing value is replaced in place, so its key keeps the comment above
/// it; `insert` would rebuild the key and drop that comment. A missing key is inserted. When a table with a header
/// replaces an inline table, the key's decor moves to that table: left on the key, the comment would be written
/// inside the header's brackets.
fn put(table: &mut dyn TableLike, key: &str, mut item: Item) {
    match table.get_key_value_mut(key) {
        Some((mut name, existing)) => {
            if let (Item::Value(Value::InlineTable(_)), Item::Table(new)) = (&*existing, &mut item)
            {
                *new.decor_mut() = std::mem::take(name.leaf_decor_mut());
            }
            *existing = item;
        }
        None => {
            table.insert(key, item);
        }
    }
}

/// Makes the value at `key` a regular table when it is an inline table, in place. A table put under an inline
/// table is dropped when the document is written, so `task = { presets = ... }` must become `[task]` first.
fn regular_table(table: &mut dyn TableLike, key: &str) {
    if let Some(inline) = table.get(key).and_then(Item::as_inline_table) {
        let regular = inline.clone().into_table();
        put(table, key, Item::Table(regular));
    }
}

/// Puts a copy of `item`, detached from its document, at `path` under `table`. A table on the way that is
/// missing is created implicit, so no header shows for a table that holds only a sub-table, and one that is an
/// inline table is made a regular table first.
fn set_at(table: &mut dyn TableLike, path: &[&str], item: &Item) {
    match path {
        [] => {}
        [key] => put(table, key, detached_item(item)),
        [key, rest @ ..] => {
            regular_table(table, key);
            if !table.get(key).is_some_and(Item::is_table_like) {
                let mut parent = Table::new();
                parent.set_implicit(true);
                put(table, key, Item::Table(parent));
            }
            if let Some(child) = table.get_mut(key).and_then(Item::as_table_like_mut) {
                set_at(child, rest, item);
            }
        }
    }
}

/// Removes the value at `path` under `table` when it is there. The tables it sits in stay, so `task.presets`
/// leaves the other keys of `[task]`.
fn remove_at(table: &mut dyn TableLike, path: &[&str]) {
    match path {
        [] => {}
        [key] => {
            table.remove(key);
        }
        [key, rest @ ..] => {
            if let Some(child) = table.get_mut(key).and_then(Item::as_table_like_mut) {
                remove_at(child, rest);
            }
        }
    }
}

/// A copy of `item` whose tables carry no document position. A table cloned from another document keeps the
/// position it had there, and the encoder sorts tables by position, so it would be written under the wrong
/// header.
fn detached_item(item: &Item) -> Item {
    match item {
        Item::Table(table) => Item::Table(detached(table)),
        Item::ArrayOfTables(rows) => {
            let mut copy = ArrayOfTables::new();
            for row in rows.iter() {
                copy.push(detached(row));
            }
            Item::ArrayOfTables(copy)
        }
        other => other.clone(),
    }
}

/// `table` rebuilt with no document position, recursively, keeping its keys, decor, and implicit and dotted flags.
fn detached(table: &Table) -> Table {
    let mut copy = Table::new();
    copy.set_implicit(table.is_implicit());
    copy.set_dotted(table.is_dotted());
    *copy.decor_mut() = table.decor().clone();
    for (key, item) in table.iter() {
        if let Some(formatted) = table.key(key) {
            copy.insert_formatted(formatted, detached_item(item));
        }
    }
    copy
}

/// The checkout of `repo_url` on this machine, fast-forwarded by tools/checkout-ff.sh, and its lines. The
/// candidates are the `[repos]` entry for the URL's repository first, then every other `[repos]` path (a
/// checkout may be keyed under an older URL of its repository), then `update.repo`. Each path is tried once, and
/// the first candidate that is a directory whose origin is that repository is the checkout. With `update_source` and
/// `update_sha`, the bare repository `frank host update` pushed the build commit to and the commit's full id, the
/// checkout moves to the commit `refs/frank/host-update/<update_sha>` holds and origin is not fetched. A failing
/// script is an error.
fn fast_forward_checkout(
    setup: &Setup,
    repo_url: &str,
    update_source: Option<&str>,
    update_sha: Option<&str>,
) -> Result<Vec<String>, String> {
    let settings = &setup.global_only.settings;
    let Some(wanted) = repos::identity(repo_url) else {
        return Ok(vec![no_checkout_line(repo_url)]);
    };
    let mapped = settings.get::<ReposSettings>();
    let listed = mapped
        .checkout(repo_url)
        .into_iter()
        .chain(mapped.paths())
        .map(Path::to_path_buf);
    let mut candidates: Vec<PathBuf> = Vec::new();
    for path in listed.chain(std::iter::once(PathBuf::from(
        &settings.get::<UpdateSettings>().repo,
    ))) {
        if !candidates.contains(&path) {
            candidates.push(path);
        }
    }
    let Some(path) = candidates
        .into_iter()
        .find(|path| path.is_dir() && origin_identity(path).as_deref() == Some(wanted.as_str()))
    else {
        return Ok(vec![no_checkout_line(repo_url)]);
    };
    let output = Command::new("bash")
        .arg("-c")
        .arg(CHECKOUT_FF)
        .arg("checkout-ff")
        .arg(&path)
        .arg(update_source.unwrap_or_default())
        .arg(update_sha.unwrap_or_default())
        .output()
        .map_err(|error| format!("checkout: {error}"))?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let said = first_nonblank_line(&stdout).unwrap_or("checkout failed");
        return Err(match first_nonblank_line(&stderr) {
            Some(detail) => format!("{said}: {detail}"),
            None => said.to_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect())
}

fn no_checkout_line(repo_url: &str) -> String {
    format!(
        "checkout: no checkout of {} among [repos] and update.repo on this machine",
        without_userinfo(repo_url)
    )
}

/// The identity of the origin of the checkout at `path`, `None` when it has no origin.
fn origin_identity(path: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["remote", "get-url", "origin"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    repos::identity(String::from_utf8_lossy(&output.stdout).trim())
}

/// `url` without the `user:token@` of its authority. A URL without a scheme is returned as it is.
fn without_userinfo(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let end = rest.find('/').unwrap_or(rest.len());
    match rest[..end].rsplit_once('@') {
        Some((_, host)) => format!("{scheme}://{host}{}", &rest[end..]),
        None => url.to_owned(),
    }
}

/// A profile name that names one folder: not empty, not `.` or `..`, and with no path separator.
fn plain_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\'])
}

/// The text of `path`, `None` when the file is missing.
fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// Writes `text` to `path`, replacing it.
fn write_text(path: &Path, text: &str) -> Result<(), String> {
    fs::write(path, text).map_err(|error| format!("{}: {error}", path.display()))
}

fn parse_doc(text: &str, label: &str) -> Result<DocumentMut, String> {
    text.parse::<DocumentMut>()
        .map_err(|error| format!("{label}: {error}"))
}

/// Parses a settings text into its values alone, without comments, key order or table style.
fn parse_values(text: &str, label: &str) -> Result<toml::Table, String> {
    toml::from_str(text).map_err(|error| format!("{label}: {error}"))
}

fn rename(from: &Path, to: &Path) -> Result<(), String> {
    fs::rename(from, to).map_err(|error| format!("{} to {}: {error}", from.display(), to.display()))
}

/// Creates the parent directory of `path`, when it has one.
fn create_parent(path: &Path) -> Result<(), String> {
    match path.parent() {
        Some(parent) => {
            fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))
        }
        None => Ok(()),
    }
}

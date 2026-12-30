//! The work volume `frank init --volume NAME` sets up on a Mac: an APFS volume in the home
//! container, quiet (no search indexing, no file-event log), with the projects, lanes and scratch
//! folders on it and `lanes.workspaceDir` pointed at the lanes folder. macOS refuses to create
//! `.fseventsd/no_log` on a normal mount, so the flag is written during a remount with `noowners`,
//! and the volume is mounted normally again straight after. A volume in use is not remounted: the
//! one command that sets the flag is printed instead.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use frank_proc::shell_quote;
use frank_settings::init::InitSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::panel::PanelSettings;
use frank_settings::Loaded;
use serde::Deserialize;
use serde::de::DeserializeOwned;

const NEVER_INDEX: &str = ".metadata_never_index";
const FSEVENTS_DIR: &str = ".fseventsd";
const NO_LOG: &str = "no_log";
const PROJECTS_KEY: &str = "panel.projectsFolders";

/// One volume of `diskutil apfs list -plist`.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Volume {
    name: String,
    device_identifier: String,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default)]
    file_vault: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ApfsList {
    containers: Vec<Container>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Container {
    volumes: Vec<Volume>,
}

/// The keys of `diskutil info -plist` this module reads. Either may be absent.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct DiskInfo {
    #[serde(rename = "APFSContainerReference")]
    container: Option<String>,
    mount_point: Option<String>,
}

/// The file-event log flag `<mount>/.fseventsd/no_log`: `Off` when it exists, `On` when it is
/// missing, `Unknown` when the folder's permissions hide it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventLog {
    Off,
    On,
    Unknown,
}

/// Sets up the work volume `name` and prints each step. `agent_dir` and `loaded` are the ones
/// `frank init` loaded.
pub fn set_up(name: &str, agent_dir: &Path, loaded: &Loaded) -> Result<()> {
    let settings = &loaded.settings;
    let folders = settings.get::<InitSettings>();
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let home_device = device_of(&home)?;
    let container = disk_info(&home_device)?.container.with_context(|| {
        format!(
            "{} is not on APFS, so {name} cannot go in its container",
            home.display()
        )
    })?;
    let volumes = list(&container)?;
    let home_name = Path::new(&home_device).file_name().and_then(|n| n.to_str());
    let home_vol = volumes
        .iter()
        .find(|v| Some(v.device_identifier.as_str()) == home_name);
    let mut changed = false;
    let (device, file_vault) = match named(&volumes, name)? {
        Some(volume) => (volume.device_identifier.clone(), volume.file_vault),
        None => {
            run(
                "diskutil",
                &["apfs", "addVolume", container.as_str(), "APFS", name],
                None,
            )?;
            let listed = list(&container)?;
            let volume = named(&listed, name)?.with_context(|| {
                format!("diskutil made {name}, but the container does not list it")
            })?;
            println!("created volume {name} ({})", volume.device_identifier);
            changed = true;
            (volume.device_identifier.clone(), volume.file_vault)
        }
    };
    let mut mount = match mount_point(&device)? {
        Some(path) => path,
        None => {
            run("diskutil", &["mount", device.as_str()], None)?;
            let path = mounted_at(&device)?;
            println!("mounted {}", path.display());
            changed = true;
            path
        }
    };
    let index_created = create_empty(&mount.join(NEVER_INDEX))?;
    let log = event_log(&mount)?;
    let mut pending = false;
    if index_created || log != EventLog::Off {
        match run("diskutil", &["unmount", device.as_str()], None) {
            Ok(_) => {
                let logged = remount_quietly(&device)?;
                if index_created {
                    println!("turned off search indexing");
                    changed = true;
                }
                if logged {
                    println!("turned off file-event logging");
                    changed = true;
                }
                mount = mounted_at(&device)?;
            }
            Err(error) => {
                pending = true;
                println!(
                    "{} is in use, so it was not remounted ({error:#}).",
                    mount.display()
                );
                if index_created {
                    println!("Search indexing goes off the next time the volume is mounted.");
                }
                let lead = match log {
                    EventLog::Off => None,
                    EventLog::On => Some("To turn off file-event logging, run this once"),
                    EventLog::Unknown => Some(
                        "Frank cannot see whether file-event logging is off; to turn it off and let Frank see it, run this once",
                    ),
                };
                if let Some(lead) = lead {
                    let folder = mount.join(FSEVENTS_DIR);
                    println!(
                        "{lead} (it takes effect the next time the volume is mounted): sudo touch {} && sudo chmod 711 {}",
                        shell_quote(&folder.join(NO_LOG).display().to_string()),
                        shell_quote(&folder.display().to_string())
                    );
                }
            }
        }
    }
    for folder in [
        &folders.volume_projects_dir,
        &folders.volume_lanes_dir,
        &folders.volume_scratch_dir,
    ] {
        let path = mount.join(folder);
        if !path.try_exists()? {
            fs::create_dir_all(&path).with_context(|| format!("make {}", path.display()))?;
            println!("made {}", path.display());
            changed = true;
        }
    }
    let projects = mount.join(&folders.volume_projects_dir);
    let current = settings.get::<LanesSettings>().workspace_dir.clone();
    let lanes_update = !agent_dir.join(&current).starts_with(&mount);
    let lanes = mount.join(&folders.volume_lanes_dir).display().to_string();
    let lanes_file = if lanes_update {
        Some(frank_settings::try_resolved_layer_path(&agent_dir.join(frank_settings::FILE))?)
    } else {
        None
    };
    let projects_update = planned_projects_root(loaded, agent_dir, &projects)?;
    if lanes_update || projects_update.is_some() {
        let mut validation_roots = loaded.settings.get::<PanelSettings>().projects_folders.clone();
        if projects_update.is_some() {
            validation_roots.push(projects.display().to_string());
        }
        let mut writes: BTreeMap<PathBuf, frank_settings::Edit> = BTreeMap::new();
        if let Some(file) = &lanes_file {
            writes
                .entry(file.clone())
                .or_default()
                .merge(frank_settings::value_edit("lanes.workspaceDir", &lanes)?);
        }
        if let Some((file, entries)) = &projects_update {
            writes
                .entry(file.clone())
                .or_default()
                .set_list(PROJECTS_KEY, entries);
        }
        for (file, edit) in &writes {
            frank_settings::save_scope_with_project_roots(file, edit, &validation_roots)
                .with_context(|| format!("write settings into {}", file.display()))?;
        }
    }
    if lanes_update {
        let was = if current.is_empty() {
            "not set"
        } else {
            current.as_str()
        };
        println!("lanes.workspaceDir = {lanes} (was {was})");
        println!(
            "A running daemon uses it after its next restart; existing worktrees stay where they are."
        );
        changed = true;
    }
    if projects_update.is_some() {
        println!("{PROJECTS_KEY} += {}", projects.display());
        changed = true;
    }
    println!("The volume shares the disk's free space; it adds none.");
    println!("Mac search (Spotlight) will not find files on it.");
    if home_vol.is_some_and(|v| v.file_vault) && !file_vault {
        println!(
            "FileVault protects the home volume but not {name}: its files can be read once the Mac has started, without the user's password."
        );
    }
    println!("Put projects in {}/<project>.", projects.display());
    if !changed && !pending {
        println!(
            "frank init --volume {name}: everything is already in place; nothing was changed."
        );
    }
    Ok(())
}

/// The winning settings file and its new raw `panel.projectsFolders` entries when the volume's
/// projects folder is not already an equivalent root, else `None`. Existing entries are read as
/// the file writes them, so raw forms such as `$HOME/legacy` and `~/legacy` stay as they are. The
/// duplicate check uses the launch-resolved list, so a dynamic entry is not run again. On the safe
/// floor the settings files are not read, so the write is skipped rather than clobbering roots it
/// cannot see.
fn planned_projects_root(
    loaded: &Loaded,
    agent_dir: &Path,
    projects: &Path,
) -> Result<Option<(PathBuf, Vec<String>)>> {
    if frank_settings::safe::active() {
        println!(
            "panel.projectsFolders was not changed: the safe floor reads built-in defaults, so existing project roots cannot be preserved."
        );
        return Ok(None);
    }
    let global = agent_dir.join(frank_settings::FILE);
    let target = loaded
        .write_path(PROJECTS_KEY, &global)
        .map_err(anyhow::Error::msg)?;
    let target = frank_settings::try_resolved_layer_path(target)
        .with_context(|| format!("resolve the settings file for {PROJECTS_KEY}"))?;
    let roots = &loaded.settings.get::<PanelSettings>().projects_folders;
    if roots.iter().any(|root| same_root(root, projects)) {
        return Ok(None);
    }
    let mut entries = frank_settings::raw_string_list(&target, PROJECTS_KEY)?;
    entries.push(projects.display().to_string());
    Ok(Some((target, entries)))
}

/// Whether `resolved`, a `panel.projectsFolders` entry as the load resolved it, names `root`. A
/// leading `~/` expands as the projects scan reads it, and the paths compare lexically and after
/// resolving symlinks when they exist.
fn same_root(resolved: &str, root: &Path) -> bool {
    let Ok(path) = frank_fs::path_utils::expand_tilde(resolved) else {
        return false;
    };
    let path = frank_fs::path_utils::lexical_normalize(&path);
    let root = frank_fs::path_utils::lexical_normalize(root);
    path == root
        || path
            .canonicalize()
            .ok()
            .zip(root.canonicalize().ok())
            .is_some_and(|(path, root)| path == root)
}

/// Mounts `device` with ownership ignored, creates the file-event log flag, then mounts it
/// normally again, even when the write failed. Returns whether the flag was created.
fn remount_quietly(device: &str) -> Result<bool> {
    let quiet = run(
        "diskutil",
        &["mount", "-mountOptions", "noowners,nobrowse", device],
        None,
    );
    let mounted_quiet = quiet.is_ok();
    let written = quiet.and_then(|_| write_event_log_flag(device));
    let unmounted = if mounted_quiet {
        run("diskutil", &["unmount", device], None)
    } else {
        Ok(Vec::new())
    };
    let restored = unmounted.and_then(|_| run("diskutil", &["mount", device], None));
    restored.with_context(|| {
        format!("{device} is not back on its normal mount: run diskutil unmount {device}, then diskutil mount {device}")
    })?;
    written
}

/// Makes `.fseventsd` on the volume mounted at `device` when it is missing, creates `no_log` in
/// it when it is missing, and sets the folder to 711, which lets a later run read the flag.
fn write_event_log_flag(device: &str) -> Result<bool> {
    let folder = mounted_at(device)?.join(FSEVENTS_DIR);
    fs::create_dir_all(&folder).with_context(|| format!("make {}", folder.display()))?;
    let created = create_empty(&folder.join(NO_LOG))?;
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o711))
        .with_context(|| format!("set the mode of {}", folder.display()))?;
    Ok(created)
}

/// Reads the file-event log flag under the volume mounted at `mount`.
fn event_log(mount: &Path) -> Result<EventLog> {
    let flag = mount.join(FSEVENTS_DIR).join(NO_LOG);
    match fs::metadata(&flag) {
        Ok(_) => Ok(EventLog::Off),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(EventLog::On),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => Ok(EventLog::Unknown),
        Err(error) => Err(error).with_context(|| format!("read {}", flag.display())),
    }
}

/// Creates the empty file `path` and returns true, or false when it exists. Never truncates.
fn create_empty(path: &Path) -> Result<bool> {
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error).with_context(|| format!("create {}", path.display())),
    }
}

/// The volume named `name` among `volumes`, or `None`. A name held by more than one volume, or by
/// a macOS system volume (one with roles), is an error.
fn named<'a>(volumes: &'a [Volume], name: &str) -> Result<Option<&'a Volume>> {
    let found: Vec<&Volume> = volumes
        .iter()
        .filter(|volume| volume.name == name)
        .collect();
    let devices: Vec<&str> = found
        .iter()
        .map(|volume| volume.device_identifier.as_str())
        .collect();
    match found.as_slice() {
        [] => Ok(None),
        [one] if one.roles.is_empty() => Ok(Some(*one)),
        [one] => bail!(
            "{name} is a macOS system volume ({}), choose another name",
            one.device_identifier
        ),
        _ => bail!(
            "more than one volume is named {name}: {}",
            devices.join(", ")
        ),
    }
}

/// The volumes of `container`, from `diskutil apfs list -plist`.
fn list(container: &str) -> Result<Vec<Volume>> {
    let listed: ApfsList = diskutil_plist(&["apfs", "list", "-plist", container])?;
    Ok(listed
        .containers
        .into_iter()
        .flat_map(|c| c.volumes)
        .collect())
}

fn disk_info(device: &str) -> Result<DiskInfo> {
    diskutil_plist(&["info", "-plist", device])
}

/// The mount point of `device`, or `None` when it is not mounted.
fn mount_point(device: &str) -> Result<Option<PathBuf>> {
    Ok(disk_info(device)?
        .mount_point
        .filter(|path| !path.is_empty())
        .map(PathBuf::from))
}

/// The mount point of `device`, which must be mounted.
fn mounted_at(device: &str) -> Result<PathBuf> {
    mount_point(device)?.with_context(|| format!("{device} is not mounted"))
}

/// The device the folder `path` is on: the first column of the last line of `df -P`, which
/// follows symlinks.
fn device_of(path: &Path) -> Result<String> {
    let folder = path.to_string_lossy().into_owned();
    let out = run("df", &["-P", folder.as_str()], None)?;
    String::from_utf8_lossy(&out)
        .lines()
        .last()
        .and_then(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .with_context(|| format!("df printed no device for {}", path.display()))
}

/// Runs `diskutil args` and reads its plist as JSON, converted by `plutil`.
fn diskutil_plist<T: DeserializeOwned>(args: &[&str]) -> Result<T> {
    let plist = run("diskutil", args, None)?;
    let json = run(
        "plutil",
        &["-convert", "json", "-o", "-", "-"],
        Some(&plist),
    )?;
    serde_json::from_slice(&json)
        .with_context(|| format!("read the plist of diskutil {}", args.join(" ")))
}

/// Runs `program args` and returns its stdout. `input` is fed to its stdin; without it stdin is
/// null. A non-zero exit is an error that names the command line and its output.
fn run(program: &str, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>> {
    let line = format!("{program} {}", args.join(" "));
    let stdin = input.map_or(Stdio::null(), |_| Stdio::piped());
    let mut child = Command::new(program)
        .args(args)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("run {line}"))?;
    if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin
            .write_all(bytes)
            .with_context(|| format!("feed {line}"))?;
    }
    let out = child
        .wait_with_output()
        .with_context(|| format!("wait for {line}"))?;
    if !out.status.success() {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        bail!("{line} failed ({}): {}", out.status, text.trim());
    }
    Ok(out.stdout)
}

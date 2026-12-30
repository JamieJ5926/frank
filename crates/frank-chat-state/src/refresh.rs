//! Binary refresh in the chat screen (layer: frank-chat-state, the chat screen). `/restart` keeps its
//! state in the chat loop and uses `gate`, `probe_version`, `exec_argv` and `exec_replacement`.
//! The `reloadBinary` watcher is `Watch`: it polls the installed `frank` and reports a changed
//! fingerprint once. The loop asks the new file its version with `probe_version`, compares its
//! `version_sha` with the running build, and carries the chat state over the exec in the snapshot
//! file that `write_snapshot` and `take_snapshot` move through `snapshot_dir`, and `pending` tells a
//! start whether a refresh left one for it. The chat loop owns
//! the transitions; `Watch` only reports what it sees.
//! The state machine is written on `docs/extensions.md`. Chat only: print, json and rpc modes
//! never refresh.
//! Sources: old Frank `crates/frank_chat/src/self_reload.rs:29-61,92-134,172-186` for the watch,
//! the probe and the snapshot file, and jcode `crates/jcode-tui/src/tui/app/state_ui.rs:232-254`
//! for the state carried over the exec.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::state::ChatState;
use crate::state::composer::{Message, Picture};
use anyhow::Context;
use frank_runtime::runtime::setup::Setup;
use frank_settings::daemon::{DaemonSettings, parse_malloc_env};
use frank_mcp::supervisor::Fingerprint;
use frank_types::ImageContent;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The side panel's state when the chat restarted: its mode, the column's selected tab, and the HUD's selected tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelSnapshot {
    /// The panel's mode (`PanelMode::arm`: off, min, dock, pop).
    pub mode: String,
    /// The column's selected tab id.
    pub tab: String,
    /// The HUD's selected tab index.
    pub hud_tab: usize,
    /// The column's painted tab label (`Units`, `Devices`, ...) when the column paints, so a column-only
    /// tab (Proxy, Gates, Units, IRC), which has no `tab` id, comes back too. `None` in the HUD.
    #[serde(default)]
    pub column: Option<String>,
    /// The ids the chat reached outside `panel.tabs`, built-in or column-only. Only these come back pinned into
    /// the column, so a tab `panel.tabs` removed is not pinned back by a restart. Empty in an older snapshot.
    #[serde(default)]
    pub reached: Vec<String>,
    /// The docked column's width the user dragged to, restored in every mode (saved as `dockCols`). `None` until a drag sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dock_cols: Option<u16>,
}

/// The active `/loop` when the chat restarted. Times are wall-clock milliseconds, since a monotonic
/// time means nothing to the replacement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopSnapshot {
    /// The text each run sends.
    pub prompt: String,
    /// The interval between runs.
    pub every_ms: u64,
    /// The runs made so far.
    pub runs: u64,
    /// When the next run is due. A time already past is one run due, however long ago.
    pub next_at_ms: u64,
    /// The run cap the loop started under, `0` for none.
    pub max_runs: u64,
    /// The duration cap the loop started under.
    pub max_duration_ms: Option<u64>,
    /// When that duration cap ends the loop.
    pub ends_at_ms: Option<u64>,
}

/// The chat state a refresh carries over the exec. It is written to `refresh/<key>.json` in the
/// agent scratch directory by `write_snapshot`, where `<key>` is `snapshot_key` of the session file.
/// `take_snapshot` reads it once on resume and deletes it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// The sha of the build that wrote the snapshot. A snapshot written before the field existed
    /// reads as empty, so an upgrade across builds still prints the new build's changelog.
    #[serde(default)]
    pub build_sha: String,
    /// The sha of the newest entry of the changelog embedded in the build that wrote the snapshot.
    /// A snapshot written before the field existed has none, and the replacement prints the newest day.
    #[serde(default)]
    pub changelog_sha: Option<String>,
    /// The sha of every changelog entry that page had, in page order. The page is ordered by commit
    /// date, so a branch landing later adds entries below the newest one, and this list tells them apart.
    #[serde(default)]
    pub changelog_shas: Vec<String>,
    /// The session id the snapshot was written under, kept for the record. The lookup key is the
    /// session file's stem (`snapshot_key`), not this id: a chat with no message yet has no id on disk.
    pub session: String,
    /// Follow-up messages queued while a reply ran, in order.
    pub follow_ups: Vec<Message>,
    /// Steering messages queued while a reply ran, in order.
    pub steers: Vec<Message>,
    /// The input the user has typed and not sent.
    pub draft: Message,
    /// Whether the transcript view was following the end. A view pinned to the end and a view at
    /// the very top both have scroll offset 0, so this flag is what tells them apart. A snapshot
    /// written before the field existed has none, and reads as following.
    #[serde(default = "following")]
    pub follow: bool,
    /// The transcript's scroll offset, read only when `follow` is false.
    pub scroll: u32,
    /// When the snapshot was written, `saved_at_ms`.
    pub saved_at_ms: u64,
    /// The side panel's mode and tab when the chat restarted, so the replacement opens the panel where it was.
    /// A snapshot written before the field existed has none, and the panel opens at `panel.startMode`.
    #[serde(default)]
    pub panel: Option<PanelSnapshot>,
    /// The active `/loop`, so the replacement goes on with it. `None` when none runs, as after
    /// `/loop stop`, and in a snapshot written before the field existed.
    #[serde(default)]
    pub active_loop: Option<LoopSnapshot>,
}

/// A `Message` in the snapshot file. One with no picture is a plain string, which is also all that
/// an older build wrote and all it can read: a snapshot that holds a picture fails its parse.
#[derive(Serialize)]
#[serde(untagged)]
enum Written<'a> {
    Text(String),
    Pictured {
        text: String,
        pictures: Vec<WrittenPicture<'a>>,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WrittenPicture<'a> {
    number: usize,
    data: &'a str,
    mime_type: &'a str,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Loaded {
    Text(String),
    Pictured {
        text: String,
        pictures: Vec<LoadedPicture>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoadedPicture {
    number: usize,
    data: String,
    mime_type: String,
}

impl Serialize for Message {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let text = self.text();
        if self.pictures.is_empty() {
            return Written::Text(text).serialize(serializer);
        }
        let pictures = self
            .pictures
            .iter()
            .map(|picture| WrittenPicture {
                number: picture.number,
                data: &picture.image.data,
                mime_type: &picture.image.mime_type,
            })
            .collect();
        Written::Pictured { text, pictures }.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (text, pictures) = match Loaded::deserialize(deserializer)? {
            Loaded::Text(text) => (text, Vec::new()),
            Loaded::Pictured { text, pictures } => (text, pictures),
        };
        Ok(Message {
            lines: text.split('\n').map(str::to_owned).collect(),
            pictures: pictures
                .into_iter()
                .map(|picture| Picture {
                    number: picture.number,
                    image: Arc::new(ImageContent {
                        data: picture.data,
                        mime_type: picture.mime_type,
                    }),
                })
                .collect(),
        })
    }
}

/// Fills `snapshot` with the chat's unsent messages and writes it. The draft is the one parked
/// under a `/tree` prompt when one is open, so the prompt's own text is dropped. The queued rows
/// are this chat's own, each with its pictures: the daemon keeps every other client's across the
/// refresh.
pub fn write_chat_snapshot(
    state: &mut ChatState,
    dir: &Path,
    key: &str,
    mut snapshot: Snapshot,
) -> Result<(), String> {
    state.edit_draft(|state| {
        snapshot.draft = Message {
            lines: state
                .input
                .expanded()
                .split('\n')
                .map(str::to_owned)
                .collect(),
            pictures: state.input.pictures.clone(),
        };
        snapshot.draft.retain_shown();
    });
    (snapshot.steers, snapshot.follow_ups) = state.own_messages();
    write_snapshot(dir, key, &snapshot)
}

/// The `follow` of a snapshot written before the field existed: the view followed the end.
fn following() -> bool {
    true
}

/// The number of this chat's background jobs that are still running: `Some` while it is above zero.
pub fn gate(running_jobs: usize) -> Option<u32> {
    if running_jobs == 0 {
        return None;
    }
    Some(u32::try_from(running_jobs).unwrap_or(u32::MAX))
}

/// What the replacement process resumes: the session to reopen and the model and level the
/// chat is on now.
pub struct Resume<'a> {
    /// The session file, or the id of an unsaved chat the daemon holds.
    pub session: &'a Path,
    /// `provider/id`, or `None` when the chat runs a chain. The replacement then starts on the
    /// chain again, with no `--model`.
    pub model: Option<&'a str>,
    /// `ThinkingLevel::name()`.
    pub thinking: &'a str,
    /// Whether plan mode is on in the chat now, so a restart does not fall back to the launch
    /// `--plan`.
    pub plan: bool,
    /// Whether advisor mode is on in the chat now, so a restart does not fall back to the launch `--advisor`.
    pub advisor: bool,
}

/// The flags that take a value, and that `exec_argv` drops with it. `--name` is one, so a
/// restarted run does not append the name again. `--session-id` is one too: clap refuses it with
/// the `--session` that `exec_argv` appends, so the replacement would exit at argument parse.
const DROPPED_VALUE_FLAGS: [&str; 7] = [
    "--session",
    "--session-id",
    "--fork",
    "--name",
    "--model",
    "--provider",
    "--thinking",
];

/// The flags with no value that `exec_argv` drops. The live state decides `--plan` and `--advisor`.
/// Clap refuses `--no-session` with the `--session` that `exec_argv` appends.
const DROPPED_FLAGS: [&str; 3] = ["--plan", "--advisor", "--no-session"];

/// argv for the replacement process. `args` are the original arguments after the program name.
/// Drops the session selection (`-c`, `--continue`, `-r`, `--resume`, and short clusters `-ca`,
/// `-ac`, `-ra`, `-ar`; `--session VALUE`, `--session=VALUE`,
/// `--session-id VALUE`, `--session-id=VALUE`, `--fork VALUE`, `--fork=VALUE`) and the model and level flags (`--model`, `--provider`,
/// `--thinking`, each with its value, in both the separate and the `=` form), `--no-session`, and `--plan` and
/// `--advisor`, so the live state decides them, and appends `--plan` when `resume.plan`,
/// `--advisor` when `resume.advisor`, `--model <resume.model>` when it is `Some`,
/// `--thinking <resume.thinking>` and `--session <resume.session>` in that order, inserted before
/// a `--` end-of-options marker when the original arguments carry one.
/// An argument that is not UTF-8 is kept as it is.
pub fn exec_argv(mut args: impl Iterator<Item = OsString>, resume: &Resume<'_>) -> Vec<OsString> {
    let mut argv = Vec::new();
    let mut end = None;
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str() else {
            argv.push(arg);
            continue;
        };
        if text == "--" {
            end = Some(argv.len());
            argv.push(arg);
            argv.extend(args);
            break;
        }
        match text.split_once('=') {
            Some((name, _)) if DROPPED_VALUE_FLAGS.contains(&name) => {}
            Some(_) => argv.push(arg),
            None if DROPPED_VALUE_FLAGS.contains(&text) => {
                args.next();
            }
            None if DROPPED_FLAGS.contains(&text) => {}
            None if matches!(text, "-c" | "--continue" | "-r" | "--resume") => {}
            None if text.len() >= 3
                && text.starts_with('-')
                && !text.starts_with("--")
                && text[1..].bytes().all(|flag| matches!(flag, b'a' | b'c' | b'r')) =>
            {
                if text.contains('a') {
                    argv.push("-a".into());
                }
            }
            None => argv.push(arg),
        }
    }
    let tail = argv.split_off(end.unwrap_or(argv.len()));
    if resume.plan {
        argv.push("--plan".into());
    }
    if resume.advisor {
        argv.push("--advisor".into());
    }
    if let Some(model) = resume.model {
        argv.push("--model".into());
        argv.push(model.into());
    }
    argv.push("--thinking".into());
    argv.push(resume.thinking.into());
    argv.push("--session".into());
    argv.push(resume.session.as_os_str().to_owned());
    argv.extend(tail);
    argv
}

/// Runs `exe --version --verbose` with a 5 s deadline and returns its first stdout line, which must
/// start with `frank `. Two words because a lone `--version` reads no settings, so it would pass a
/// build that refuses them. `Err(reason)` when it cannot start, times out, exits non-zero, or prints another line.
pub fn probe_version(exe: &Path) -> Result<String, String> {
    const DEADLINE: Duration = Duration::from_secs(5);
    let mut child = Command::new(exe)
        .args(["--version", "--verbose"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", exe.display()))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = String::new();
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stdout.take() {
                    let _ = pipe.read_to_string(&mut stdout);
                }
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                if !status.success() {
                    return Err(format!(
                        "{} --version --verbose exited {status}: {}",
                        exe.display(),
                        stderr.trim()
                    ));
                }
                let first = stdout.lines().next().unwrap_or("");
                if !first.starts_with("frank ") {
                    return Err(format!(
                        "{} --version --verbose printed {first:?}, not a frank version line",
                        exe.display()
                    ));
                }
                return Ok(first.to_owned());
            }
            Ok(None) if started.elapsed() < DEADLINE => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} --version --verbose timed out", exe.display()));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} --version --verbose wait failed: {error}", exe.display()));
            }
        }
    }
}

/// The `<sha>` of a `frank <version> (<sha>)` line, `None` for any other line.
pub fn version_sha(line: &str) -> Option<&str> {
    let (_, sha) = line.strip_prefix("frank ")?.split_once(" (")?;
    let sha = sha.strip_suffix(')')?;
    (!sha.is_empty()).then_some(sha)
}

/// Replaces this process with `exe`. Returns only on failure.
pub fn exec_replacement(exe: &Path, argv: &[OsString]) -> std::io::Error {
    exec_replacement_with_env(exe, argv, &[])
}

/// Re-execs this process with the `daemon.mallocEnv` entries its environment lacks, so the chat, the
/// panel and tabs run with the same libmalloc knobs as the daemon. libmalloc reads them at process
/// start, so a process that is already running cannot set them. A name already set is never
/// overwritten, and an exec keeps the pid. Returns only when nothing is missing. The chat, `frank
/// panel` and `frank --tab` call it before their own settings load prints, so the exec'd process is
/// the one that prints the warnings.
///
/// The daemon is spawned from the global layer with the profile and run overrides laid over it
/// (`Setup::layer`), so the list is read from that same layer.
pub fn reexec_with_malloc_env(trust_override: Option<bool>) -> anyhow::Result<()> {
    reexec_with_malloc_env_before(trust_override, || {})
}

/// `reexec_with_malloc_env`, which runs `before_exec` right before the exec, and only when an exec is
/// about to happen. A caller that holds the tty in a mode the exec'd process must not inherit undoes it
/// there; when nothing is missing, or the settings cannot be read, the caller keeps it.
pub fn reexec_with_malloc_env_before(
    trust_override: Option<bool>,
    before_exec: impl FnOnce(),
) -> anyhow::Result<()> {
    let setup = Setup::load_quiet_in(std::env::current_dir()?, trust_override)?;
    let entries = parse_malloc_env(
        &setup
            .global_only
            .settings
            .get::<DaemonSettings>()
            .malloc_env,
    )
    .map_err(anyhow::Error::msg)?;
    let missing: Vec<(String, String)> = entries
        .into_iter()
        .filter(|(name, _)| std::env::var_os(name).is_none())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    before_exec();
    let error = exec_replacement_with_env(&exe, &argv, &missing);
    Err(error).context("re-exec the chat, panel or tab with daemon.mallocEnv")
}

/// Replaces this process with `exe`, with `env` set on top of the inherited environment. Returns
/// only on failure.
pub fn exec_replacement_with_env(
    exe: &Path,
    argv: &[OsString],
    env: &[(String, String)],
) -> std::io::Error {
    use std::os::unix::process::CommandExt;
    Command::new(exe)
        .args(argv)
        .envs(env.iter().map(|(name, value)| (name, value)))
        .exec()
}

/// Watches the installed binary for a rewrite. `base` is the fingerprint of the build the chat runs
/// or last accepted; `seen` is a changed fingerprint the loop has neither accepted nor retried.
pub struct Watch {
    exe: PathBuf,
    base: Fingerprint,
    seen: Option<Fingerprint>,
}

impl Watch {
    /// Watches `exe` from its current fingerprint. `None` when the file cannot be read.
    pub fn start(exe: PathBuf) -> Option<Watch> {
        let base = Fingerprint::of(&exe)?;
        Some(Watch {
            exe,
            base,
            seen: None,
        })
    }

    pub fn exe(&self) -> &Path {
        &self.exe
    }

    /// The new fingerprint, returned once when the file differs from the base. `None` while a
    /// changed fingerprint is pending, and when the file cannot be read.
    pub fn observe(&mut self) -> Option<Fingerprint> {
        if self.seen.is_some() {
            return None;
        }
        let now = Fingerprint::of(&self.exe)?;
        if now == self.base {
            return None;
        }
        self.seen = Some(now);
        Some(now)
    }

    /// Makes the pending fingerprint the base before an exec, so a failed exec does not retry the
    /// same build.
    pub fn accept(&mut self) {
        if let Some(seen) = self.seen.take() {
            self.base = seen;
        }
    }

    /// Drops the pending fingerprint after a failed probe, so the next `observe` reads the file again.
    pub fn retry(&mut self) {
        self.seen = None;
    }

    /// Whether the file at the watched path still has the accepted fingerprint. `false` when it cannot be read.
    pub fn unchanged(&self) -> bool {
        Fingerprint::of(&self.exe) == Some(self.base)
    }
}

/// The directory the snapshot file lives in: `refresh` under the agent scratch directory.
pub fn snapshot_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("scratch").join("refresh")
}

/// The snapshot file's name for a session file: the file's stem, `None` when it has none.
/// The session file path is what the replacement is given in `--session`, so the name matches
/// across the exec even when the file did not exist yet and the replacement opens a new id.
pub fn snapshot_key(session_file: &Path) -> Option<String> {
    session_file.file_stem()?.to_str().map(str::to_owned)
}

fn snapshot_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.json"))
}

/// Whether a refresh left a snapshot for `key` that the chat has not read yet, which is how a start knows a refresh made it.
pub fn pending(dir: &Path, key: &str) -> bool {
    snapshot_path(dir, key).is_file()
}

/// Writes `snapshot` to `<dir>/<key>.json` through a temp file in `dir` and a rename, so a
/// reader never sees a half-written file. `key` comes from `snapshot_key`.
pub fn write_snapshot(dir: &Path, key: &str, snapshot: &Snapshot) -> Result<(), String> {
    if key.chars().any(std::path::is_separator) {
        return Err(format!("snapshot key {key:?} contains a path separator"));
    }
    let text = serde_json::to_string(snapshot)
        .map_err(|error| format!("cannot encode the snapshot: {error}"))?;
    // The snapshot holds the unsent draft and the queued messages, so only the user may read it.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    let path = snapshot_path(dir, key);
    let temp = dir.join(format!("{key}.json.tmp"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temp)
        .map_err(|error| format!("cannot write {}: {error}", temp.display()))?;
    file.write_all(text.as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", temp.display()))
        .and_then(|()| {
            std::fs::rename(&temp, &path)
                .map_err(|error| format!("cannot move {} into place: {error}", path.display()))
        })
        // A half-written snapshot holds pictures and nothing reads it.
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temp);
        })
}

/// Reads and deletes `<dir>/<key>.json`. `None` when the file is missing, unreadable or malformed.
/// `Snapshot::session` is not compared: it records the id the snapshot was written under.
pub fn take_snapshot(dir: &Path, key: &str) -> Option<Snapshot> {
    let path = snapshot_path(dir, key);
    let text = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    serde_json::from_str(&text).ok()
}

/// The side panel's saved state beside a session file: `<stem>.panel.json`, the same sidecar shape the
/// todo list uses (`frank_session::session::todo::sidecar_path`). It is written when the mode or tab
/// changes, and a process that reopens the session (`-c`, `--session`, `--resume`) reads it at start.
pub fn panel_prefs_path(session: &Path) -> PathBuf {
    session.with_extension("panel.json")
}

/// Writes the panel state beside `session`, atomically. The state holds a mode word, tab ids and a
/// label, no path, so the session stays portable (AGENTS.md rule 12). It is saved on the chat's main
/// thread at every tab switch and is not flushed: a power loss can leave it empty, partial or
/// missing, and the chat then opens the default panel.
pub fn write_panel_prefs(session: &Path, panel: &PanelSnapshot) -> Result<(), String> {
    let bytes = serde_json::to_vec(panel)
        .map_err(|error| format!("cannot encode the panel state: {error}"))?;
    frank_fs::durable_write::atomic_replace_private(&panel_prefs_path(session), &bytes)
        .map_err(|error| format!("cannot write the panel state: {error:#}"))
}

/// The panel state beside `session`: `Ok(None)` when the session has none, and an error when the
/// sidecar cannot be read or does not parse, so the chat can say so instead of opening the default.
pub fn read_panel_prefs(session: &Path) -> Result<Option<PanelSnapshot>, String> {
    let path = panel_prefs_path(session);
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    serde_json::from_slice(&raw)
        .map(Some)
        .map_err(|error| format!("cannot parse {}: {error}", path.display()))
}


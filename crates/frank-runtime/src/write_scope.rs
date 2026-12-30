//! The write gate of a run: the lane's commit flag and the path scope of a seat's `write(glob)` entry.

use std::collections::BTreeMap;
use std::ffi::OsStr;
#[cfg(target_os = "macos")]
use std::ffi::{CStr, c_char};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use frank_loader::Seat;
use frank_extensions::extension::KernelWrap;
use frank_loader::tool_scope::{unmapped_write_notice, unmapped_write_root};
use frank_settings::Settings;
use frank_settings::eval::EvalSettings;
use frank_settings::gate::GateSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::sandbox::SandboxSettings;
use frank_settings::tools::ToolsSettings;
use frank_tool_trait::reader_role::writes_only_run_dir;
use frank_types::ToolName;

use crate::runtime::setup::{self, Setup};

/// What a run may write. Carried in the `write` argument of `Setup::definitions`, so callers pass
/// `Default::default()` for no gate. `lane_can_write` is `None` for a chat that is not a lane, else
/// whether the lane may commit. `seat_scope` confines the sandbox's writes to its directories.
/// `scratch_root` is the directory a scratch-write seat's bash may write under when `gate.scratchRoot`
/// names an absolute root: the lane's own `<lane folder>/tmp` in a lane, else `gate.scratchRoot`;
/// see [`scratch_write_root`].
#[derive(Default)]
pub struct WriteGate {
    /// Whether this lane's parent owns its gate, so its `READY` yield is a handoff. Carried
    /// here because this struct already rides the lane's commit flag to `Setup::definitions`;
    /// the strict default is `false` for a chat and for callers that name no lane.
    pub gate_handoff: bool,
    pub lane_can_write: Option<bool>,
    pub seat_scope: Option<Vec<PathBuf>>,
    pub scratch_root: Option<PathBuf>,
    /// The lane's own folder for a lane run's sandbox, `None` outside a lane. A scratch-write
    /// seat's `scratch_root` is `<lane folder>/tmp` inside it.
    pub lane_folder: Option<PathBuf>,
    /// Whether this run's bash may listen on any address of this host and connect to any TCP
    /// service on it: its seat is on `lanes.loopbackListenSeats`, empty by default. `setup` also
    /// grants it to a `project` run, whatever its seat.
    pub loopback: bool,
    /// The user's protected paths (`DenyPolicy::user_protected`), which the sandbox keeps in every mode.
    pub kept: Vec<PathBuf>,
    /// Whether the effective approval mode is `project` or `always-ask`, so the sandbox takes the run's release.
    pub project: bool,
    /// Whether this run is a result check's box: its lane was spawned as one, see [`box_available`]. Carried by the
    /// lane, never read from a file in the working directory.
    pub result_check_box: bool,
    /// The commit the lane's worktree started at, `None` for a shared checkout or a run that is not a lane.
    pub start_head: Option<String>,
}

/// How a result check's box confines its commands on this machine: the seatbelt on macOS, bubblewrap where it runs,
/// and otherwise Landlock, which the kernel applies to each bash command with no helper binary.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BoxKind {
    Seatbelt,
    Bubblewrap,
    Landlock,
}

/// The box this process can apply, probed once. `None` when neither bubblewrap nor Landlock works here.
fn box_kind() -> Option<BoxKind> {
    static KIND: std::sync::OnceLock<Option<BoxKind>> = std::sync::OnceLock::new();
    *KIND.get_or_init(|| {
        if cfg!(target_os = "macos") {
            Some(BoxKind::Seatbelt)
        } else if frank_sandbox::bubblewrap_works() {
            Some(BoxKind::Bubblewrap)
        } else if frank_sandbox::landlock_works() {
            Some(BoxKind::Landlock)
        } else {
            None
        }
    })
}

/// Whether a result check's box can be applied here. Without one the check runs with the person's approvals, not
/// unboxed and unasked.
pub fn box_available() -> bool {
    box_kind().is_some()
}

/// Whether the box a result check gets here is the Landlock one, which denies every local address too, so a page the
/// check serves on localhost cannot be opened.
pub fn box_is_landlock() -> bool {
    box_kind() == Some(BoxKind::Landlock)
}

/// The folder a result check's box writes its temp files in: a sibling of the check's copy of the project, so the
/// check's cleanup removes it with the copy. `None` when the copy has no parent folder.
pub(crate) fn check_temp_dir(copy: &Path) -> Option<PathBuf> {
    copy.parent().map(|dir| dir.join(CHECK_TEMP_DIR))
}

/// The name of the check's temp folder beside its copy (`check_temp_dir`).
const CHECK_TEMP_DIR: &str = "tmp";

/// The scratch folder of `seat` when `seat` is on `lanes.scratchWriteSeats` and the global
/// `gate.scratchRoot` expands to an absolute path, else `None`. An empty or relative root gives
/// `None` (a leading `~` expands), read from `global_settings` only so a project-layer root does
/// not widen the allowance. Once eligible, in a lane (`lane_folder` is `Some`) the root is the
/// lane's own `<lane folder>/tmp`; outside a lane it is `gate.scratchRoot` itself. Scoped write
/// (`scratch` in `resolve_write_scope`) and `FRANK_SCRATCH` name `<lane folder>/tmp` independently.
pub fn scratch_write_root(
    settings: &Settings,
    global_settings: &Settings,
    seat: Option<&str>,
    lane_folder: Option<&Path>,
) -> Option<PathBuf> {
    seat.filter(|name| {
        settings
            .get::<LanesSettings>()
            .scratch_write_seats
            .iter()
            .any(|candidate| candidate == name)
    })
    .and_then(|_| {
        let raw = global_settings.get::<GateSettings>().scratch_root.trim().to_owned();
        let expanded = frank_fs::path_utils::expand_tilde(&raw).ok()?;
        if !expanded.is_absolute() {
            return None;
        }
        Some(match lane_folder {
            Some(folder) => folder.join("tmp"),
            None => expanded,
        })
    })
}

/// The sandbox mode of a result check's box: seatbelt's workspace-write on macOS, bubblewrap otherwise. A Landlock
/// box is bubblewrap's write scope with the kernel applying it (`Sandbox::with_landlock`).
fn box_mode() -> frank_sandbox::SandboxMode {
    match box_kind() {
        Some(BoxKind::Seatbelt) => frank_sandbox::SandboxMode::WorkspaceWrite,
        Some(BoxKind::Bubblewrap | BoxKind::Landlock) | None => frank_sandbox::SandboxMode::Bubblewrap,
    }
}

/// The folder lane worktrees are made in: `lanes.workspaceDir` under the agent folder (an absolute one
/// replaces it), or `lanes` under the agent folder when that is empty. The deny policy's `{lanesDir}` root
/// reads the same folder.
pub(crate) fn lanes_dir(settings: &Settings, agent_dir: &Path) -> PathBuf {
    let lanes = settings.get::<LanesSettings>();
    if lanes.workspace_dir.is_empty() {
        agent_dir.join("lanes")
    } else {
        agent_dir.join(&lanes.workspace_dir)
    }
}

/// The lane's own folder: `daemon_folder` (the daemon's `LaneWorkspace::lane_dir()`) when the
/// daemon passed one, else the parent of a `<lane folder>/wt` cwd whose name is `lane_id` (which
/// keeps a lane resumed under an older workspace root on its actual folder), else the configured
/// lanes workspace root joined with `lane_id`. Main chat (`lane_id` None) gets `None`; a shared
/// helper with no `daemon_folder` in its parent's `wt` has the parent's lane id as parent folder
/// name, so it falls back to its own folder.
pub(crate) fn lane_folder(
    settings: &Settings,
    agent_dir: &Path,
    cwd: &Path,
    lane_id: Option<&str>,
    daemon_folder: Option<&Path>,
) -> Option<PathBuf> {
    let lane_id = lane_id?;
    if let Some(folder) = daemon_folder {
        return Some(folder.to_path_buf());
    }
    if cwd.file_name() == Some(OsStr::new("wt"))
        && let Some(parent) = cwd.parent()
        && parent.file_name().is_some_and(|name| name == OsStr::new(lane_id))
    {
        return Some(parent.to_path_buf());
    }
    Some(lanes_dir(settings, agent_dir).join(lane_id))
}

/// Grants `lane_folder` to `sandbox` unless this is a scratch-write seat (whose exact roots stay
/// its scratch root alone) or a result check's box.
fn with_lane_root(
    sandbox: frank_sandbox::Sandbox,
    lane_folder: Option<&Path>,
    scratch_root: Option<&Path>,
    result_check_box: bool,
) -> frank_sandbox::Sandbox {
    match lane_folder.filter(|_| scratch_root.is_none() && !result_check_box) {
        Some(folder) => sandbox.with_lane_write_root(folder),
        None => sandbox,
    }
}

/// The sandbox a run's bash calls go through. A scratch-write seat (`scratch_root` set) writes only
/// under that root (on macOS the user temp dir too), whatever `sandbox.mode` says, apart from the git
/// grant, job files and known limit below; a result check's box (`result_check_box`) writes only
/// its copy and that root, with no network endpoint; any other run follows the `sandbox` settings.
/// `seat_scope` then narrows either one to the seat's write directories. A lane's sandbox also
/// grants its linked worktree's common git dir (`in_lane`), so its `git fetch` and `git worktree`
/// can write the repo metadata; a chat outside a lane gets no such grant, and neither does a
/// scratch-write seat off macOS unless it is a result check. A lane whose cwd is a
/// linked worktree also refuses writes into the main checkout outside its own worktree. `loopback`
/// lets either sandbox listen and connect on this host's TCP ports (`Sandbox::with_loopback`); a
/// result check's box always has it, so a page it serves on localhost can be fetched.
/// A background job (a named service too) also writes its own exit file and capture file in the job capture dir.
/// Known limit: a Landlock box does not restrict chmod or utime, so both work on files outside its write roots.
pub fn bash_sandbox(
    scratch_root: Option<&Path>,
    seat_scope: Option<Vec<PathBuf>>,
    in_lane: bool,
    loopback: bool,
    result_check_box: bool,
    settings: &Settings,
    cwd: &Path,
    lane_folder: Option<&Path>,
) -> Result<frank_sandbox::Sandbox> {
    let mode = if result_check_box || scratch_root.is_some() {
        box_mode()
    } else {
        settings.get::<SandboxSettings>().mode
    };
    let mut sandbox = run_sandbox(mode, scratch_root, settings, cwd, result_check_box)?
        .with_write_scope(seat_scope);
    // A result check's box stays confined to its copy and its own temp dir, never the shared temp folder.
    if !result_check_box {
        sandbox = sandbox.with_temp_scratch(frank_tool_trait::temp_scope::in_temp_scratch);
    }
    let mut sandbox = with_lane_root(sandbox, lane_folder, scratch_root, result_check_box);
    if (result_check_box || scratch_root.is_some()) && box_is_landlock() {
        sandbox = sandbox.with_landlock();
    }
    if loopback || result_check_box {
        sandbox = sandbox.with_loopback();
    }
    Ok(if in_lane {
        // Off macOS a scratch seat gets no shared git common dir, so its box grants no write to the shared refs
        // and objects; the doc above names what else it can still change.
        if scratch_root.is_none() || result_check_box || box_kind() == Some(BoxKind::Seatbelt) {
            sandbox = sandbox.with_git_common_dir(cwd);
        }
        sandbox.with_main_checkout_refused(cwd)
    } else {
        sandbox
    })
}

/// The per-user temp dir macOS reports, the value `getconf DARWIN_USER_TEMP_DIR` prints. `mktemp -d`
/// writes there whatever `TMPDIR` says. `None` when `confstr` reports no usable path.
#[cfg(target_os = "macos")]
fn darwin_user_temp_dir() -> Option<PathBuf> {
    /// `_CS_DARWIN_USER_TEMP_DIR` from macOS `<unistd.h>`.
    const CS_DARWIN_USER_TEMP_DIR: i32 = 65537;
    unsafe extern "C" {
        fn confstr(name: i32, buf: *mut c_char, len: usize) -> usize;
    }
    // 1024 is `PATH_MAX` on macOS.
    let mut buf = [0u8; 1024];
    // SAFETY: `confstr` writes at most `buf.len()` bytes into `buf` and NUL-terminates them.
    let len = unsafe { confstr(CS_DARWIN_USER_TEMP_DIR, buf.as_mut_ptr().cast(), buf.len()) };
    if len == 0 || len > buf.len() {
        return None;
    }
    CStr::from_bytes_until_nul(&buf)
        .ok()?
        .to_str()
        .ok()
        .map(PathBuf::from)
}

/// Off macOS there is no darwin user temp dir to grant.
#[cfg(not(target_os = "macos"))]
fn darwin_user_temp_dir() -> Option<PathBuf> {
    None
}

/// The sandbox of `mode` over `cwd`, with the scratch root's exact write grant and temp dirs when
/// `scratch_root` is set, else a result check's box (no endpoint, no settings write roots) or the
/// `sandbox` settings' network endpoints and write roots, plus the darwin user temp dir in workspace-write.
fn run_sandbox(
    mode: frank_sandbox::SandboxMode,
    scratch_root: Option<&Path>,
    settings: &Settings,
    cwd: &Path,
    result_check_box: bool,
) -> Result<frank_sandbox::Sandbox> {
    let sandbox_settings = settings.get::<SandboxSettings>();
    // xcrun writes its xcrun_db cache and `mktemp -d` makes its dirs in the darwin user temp dir even
    // when `TMPDIR` names another folder. clang follows `TMPDIR`: a normal macOS process has it set to
    // this dir; a lane has its own folder, where clang fails unless that folder is a write root. clang's
    // temp objects are named after source files, so no file-name allowlist covers them.
    // It is granted as a file-only root: no unix sockets and no write/edit tool access.
    let user_temp = darwin_user_temp_dir().into_iter().collect::<Vec<_>>();
    let sandbox = match scratch_root {
        Some(root) => {
            // The temp dirs a shell and its tools use sit under the root, the only place this
            // sandbox lets a write land, so `TMPDIR` and the verifier's own dirs point there.
            let [tmp, tmux, kit] = ["tmp", "tmux", "verify-kit"].map(|name| root.join(name));
            for dir in [root, tmp.as_path(), tmux.as_path(), kit.as_path()] {
                std::fs::create_dir_all(dir)
                    .map_err(|error| anyhow::anyhow!("gate.scratchRoot {}: {error}", dir.display()))?;
            }
            // A result check's box also writes its copy, where its build outputs and test caches go; the real project is never a root.
            let write_roots = if result_check_box {
                vec![root.to_path_buf(), cwd.to_path_buf()]
            } else {
                vec![root.to_path_buf()]
            };
            frank_sandbox::Sandbox::new(mode, cwd, &[], sandbox_settings.rewrite_ps)
                .with_exact_write_roots(&write_roots)?
                .with_file_write_roots(&user_temp)?
                .with_env(vec![
                    ("TMPDIR".to_owned(), tmp.to_string_lossy().into_owned()),
                    ("TMUX_TMPDIR".to_owned(), tmux.to_string_lossy().into_owned()),
                    ("VERIFY_KIT_ROOT".to_owned(), kit.to_string_lossy().into_owned()),
                ])
        }
        None if result_check_box => {
            let sandbox = frank_sandbox::Sandbox::new(mode, cwd, &[], sandbox_settings.rewrite_ps);
            if mode == frank_sandbox::SandboxMode::Bubblewrap {
                // The box writes only the copy and nothing else, so its temp dir is the check's own folder, which the
                // box writes and exports as TMPDIR, TMP and TEMP. Off the box `/tmp` is read-only.
                let temp = check_temp_dir(cwd).ok_or_else(|| {
                    anyhow::anyhow!("the check's copy {} has no folder beside it for temp files", cwd.display())
                })?;
                let value = temp.to_string_lossy().into_owned();
                sandbox.with_file_write_roots(std::slice::from_ref(&temp))?.with_env(vec![
                    ("TMPDIR".to_owned(), value.clone()),
                    ("TMP".to_owned(), value.clone()),
                    ("TEMP".to_owned(), value),
                ])
            } else {
                sandbox.with_temp_write_roots(if mode == frank_sandbox::SandboxMode::WorkspaceWrite {
                    &user_temp
                } else {
                    &[]
                })?
            }
        }
        None => frank_sandbox::Sandbox::new(
            mode,
            cwd,
            &sandbox_settings.network_endpoints,
            sandbox_settings.rewrite_ps,
        )
        .with_write_roots(&sandbox_settings.write_roots)?
        .with_temp_write_roots(
            if mode == frank_sandbox::SandboxMode::WorkspaceWrite
                && sandbox_settings.mode != frank_sandbox::SandboxMode::ReadOnly
            {
                &user_temp
            } else {
                &[]
            },
        )?,
    };
    Ok(sandbox.with_rewrite_cat(sandbox_settings.rewrite_cat))
}

/// The label a kernel's launch prefix names in a refusal: the prefix does not depend on the program.
const EVAL_KERNEL: &str = "the eval kernel";

/// The launch prefix and env of a sandbox of `mode` with the `kept` paths, for an eval kernel. `None`
/// when both are empty, so the kernel runs unwrapped. `lane_scratch`, when set, is exported as
/// `FRANK_SCRATCH` on a wrap so wrapped Python and extension tool processes name the lane's scratch folder.
/// A sandbox that cannot be built is an error.
fn eval_kernel_wrap(
    sandbox: &frank_sandbox::Sandbox,
    cwd: &Path,
    lane_scratch: Option<&Path>,
) -> Result<Option<KernelWrap>> {
    let prefix = sandbox
        .launch_prefix(Path::new(EVAL_KERNEL), cwd, None)?
        .into_iter()
        .map(|word| {
            word.into_string()
                .map_err(|word| anyhow::anyhow!("sandbox wrapper argument is not UTF-8: {word:?}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut env = sandbox.env().iter().cloned().collect::<BTreeMap<_, _>>();
    if prefix.is_empty() && env.is_empty() {
        return Ok(None);
    }
    if let Some(dir) = lane_scratch {
        env.insert("FRANK_SCRATCH".to_owned(), dir.to_string_lossy().into_owned());
    }
    Ok(Some(KernelWrap { prefix, env }))
}

/// The sandbox wrap of one session's eval kernels and Python tools, or `None` for no wrap. There is none only when
/// `sandbox.mode` is off, no user-protected path is `kept`, and this is not a lane whose
/// `eval.laneSandbox` is on. Otherwise a scratch seat's kernel takes the box this machine applies (`box_mode()`); on a
/// Landlock-only machine its launch is refused, as a result check's kernel is. Any other kernel follows `sandbox.mode`.
/// A lane with `eval.laneSandbox` on and mode off keeps the
/// workspace-write wrap. Wrapped lane kernels and Python tools also get `FRANK_SCRATCH` set to
/// `<lane folder>/tmp` (a result check's box keeps its own scratch env). The unboxed early return
/// stays `None`: a `KernelWrap` needs a launch prefix, and an unwrapped process is already unconfined.
/// A sandbox that cannot be built is the `Err` each kernel's spawn reports as its
/// own failure, so the lane itself still builds and no kernel runs unwrapped.
pub fn kernel_wrap(
    in_lane: bool,
    settings: &Settings,
    global_settings: &Settings,
    seat: Option<&str>,
    cwd: &Path,
    kept: &[PathBuf],
    result_check_box: bool,
    lane_folder: Option<&Path>,
) -> Option<std::result::Result<KernelWrap, String>> {
    let scratch_root = scratch_write_root(settings, global_settings, seat, lane_folder);
    let sandbox = if result_check_box {
        // A result check's kernel is its box's kernel: the copy and no network, whatever `sandbox.mode` says.
        bash_sandbox(scratch_root.as_deref(), None, in_lane, false, true, settings, cwd, None)
            .map(|sandbox| sandbox.with_kept(kept))
    } else {
        let configured = settings.get::<SandboxSettings>().mode;
        let lane_sandbox = in_lane && settings.get::<EvalSettings>().lane_sandbox;
        if configured == frank_sandbox::SandboxMode::Off && kept.is_empty() && !lane_sandbox {
            return None;
        }
        // A scratch seat's kernel is confined to its root whatever `sandbox.mode` says; bubblewrap stays bubblewrap.
        let mode = match configured {
            frank_sandbox::SandboxMode::Bubblewrap => configured,
            _ if scratch_root.is_some() => box_mode(),
            frank_sandbox::SandboxMode::Off if lane_sandbox => frank_sandbox::SandboxMode::WorkspaceWrite,
            _ => configured,
        };
        run_sandbox(mode, scratch_root.as_deref(), settings, cwd, false).map(|sandbox| {
            let mut sandbox = with_lane_root(sandbox, lane_folder, scratch_root.as_deref(), false);
            if scratch_root.is_some() && box_is_landlock() {
                sandbox = sandbox.with_landlock();
            }
            sandbox.with_kept(kept)
        })
    };
    let lane_scratch = lane_folder
        .filter(|_| !result_check_box)
        .map(|folder| folder.join("tmp"));
    match sandbox.and_then(|sandbox| eval_kernel_wrap(&sandbox, cwd, lane_scratch.as_deref())) {
        Ok(Some(wrap)) => Some(Ok(wrap)),
        Ok(None) => None,
        Err(error) => Some(Err(format!("{error:#}"))),
    }
}

/// The names a seat gets. A seat whose write scope names an unmapped root loses `write` and prints the one
/// line that names the root and the key to set.
pub fn unmapped_fallback(
    mut names: Vec<ToolName>,
    settings: &Settings,
    seat: Option<&Seat>,
) -> Vec<ToolName> {
    if let Some(seat) = seat
        && let Some(root) = unmapped_write_root(
            &settings.get::<ToolsSettings>().write_scope_roots,
            &seat.tool_scopes,
        )
    {
        setup::print_warnings(&[unmapped_write_notice(&seat.name, &root)]);
        names.retain(|name| *name != frank_tools::write::NAME);
    }
    names
}

/// The write gate for a run of `seat` (`None` for the root), given its lane's commit flag and its brief.
/// A seat [`writes_only_run_dir`] matches is scoped to the run directory.
pub fn write_gate(
    setup: &Setup,
    seat: Option<&Seat>,
    lane_can_write: Option<bool>,
    result_check_box: bool,
    _lane_brief: Option<&str>,
    lane_id: Option<&str>,
    daemon_lane_folder: Option<&Path>,
) -> Result<WriteGate> {
    let roots = &setup.loaded.settings.get::<ToolsSettings>().write_scope_roots;
    let resolved_lane_folder = lane_folder(
        &setup.loaded.settings,
        &setup.agent_dir,
        &setup.cwd,
        lane_id,
        daemon_lane_folder,
    );
    // A seat whose root is unmapped has no write tool, so it has no scope to carry.
    let seat_scope = match seat.filter(|seat| unmapped_write_root(roots, &seat.tool_scopes).is_none()) {
        Some(seat) => match seat.tool_scopes.get("write") {
            Some(globs) => Some(scoped_roots(roots, globs, resolved_lane_folder.as_deref())?),
            // A seat with no `write` scope that `writes_only_run_dir` names writes its checkout and its own lane
            // folder's `tmp`, the folder `TMPDIR` and `FRANK_SCRATCH` name (`LaneWorkspace::env`); no other folder.
            None if writes_only_run_dir(&seat.name, false) => Some(
                std::iter::once(setup.cwd.to_path_buf())
                    .chain(resolved_lane_folder.as_deref().map(|folder| folder.join("tmp")))
                    .collect::<Vec<PathBuf>>(),
            ),
            None => None,
        },
        None => None,
    };
    let scratch_root = scratch_write_root(
        &setup.loaded.settings,
        &setup.global_only.settings,
        seat.map(|seat| seat.name.as_str()),
        resolved_lane_folder.as_deref(),
    );
    let loopback = result_check_box
        || seat.is_some_and(|seat| {
            setup
                .loaded
                .settings
                .get::<LanesSettings>()
                .loopback_listen_seats
                .iter()
                .any(|candidate| candidate == &seat.name)
        });
    Ok(WriteGate {
        gate_handoff: false,
        lane_can_write,
        seat_scope,
        lane_folder: resolved_lane_folder,
        scratch_root,
        loopback,
        kept: Vec::new(),
        project: false,
        result_check_box,
        start_head: None,
    })
}

/// Whether `path`, already resolved through links, lies under a temp root (`/tmp`, `/private/tmp`)
/// below its first folder and not in a reserved temp name: a folder a lane made under the temp
/// folder. The read-only lane's git allowance uses the same roots as the temp scratch write scope.
pub fn under_temp_folder(path: &Path) -> bool {
    frank_tool_trait::temp_scope::TEMP_ROOTS.iter().any(|root| {
        let Ok(root) = Path::new(root).canonicalize() else {
            return false;
        };
        path.strip_prefix(&root).ok().is_some_and(|rest| {
            matches!(
                rest.components().next(),
                Some(std::path::Component::Normal(name))
                    if !frank_tool_trait::temp_scope::RESERVED_TEMP_NAMES
                        .iter()
                        .any(|reserved| std::ffi::OsStr::new(reserved) == name)
            )
        })
    })
}

/// The shared temp folders as approval roots, so a scoped seat's direct `write` to temp scratch is
/// not held by project-mode approval any more than its shell redirect to the same path is.
fn temp_scratch_roots() -> Vec<PathBuf> {
    frank_tool_trait::temp_scope::TEMP_ROOTS
        .iter()
        .map(PathBuf::from)
        .collect()
}

/// The directories a seat's `write(glob)` scope names, resolved through `tools.writeScopeRoots` (with
/// `scratch` naming `<lane_folder>/tmp` in a lane), plus its own lane `tmp` and the shared temp
/// folders for project-mode approval, or `None` when the seat has no scoped write or its scope names
/// a root the map does not define (then the seat has no `write` tool).
pub fn seat_write_scope(
    settings: &Settings,
    seat: Option<&Seat>,
    lane_folder: Option<&Path>,
) -> Result<Option<Vec<PathBuf>>> {
    let roots = &settings.get::<ToolsSettings>().write_scope_roots;
    match seat.filter(|seat| unmapped_write_root(roots, &seat.tool_scopes).is_none()) {
        Some(seat) => match seat.tool_scopes.get("write") {
            Some(globs) => {
                let mut paths = scoped_roots(roots, globs, lane_folder)?;
                paths.extend(temp_scratch_roots());
                Ok(Some(paths))
            }
            None if writes_only_run_dir(&seat.name, false) => {
                let mut paths = lane_folder
                    .map(|folder| vec![folder.join("tmp")])
                    .unwrap_or_default();
                paths.extend(temp_scratch_roots());
                Ok(Some(paths))
            }
            None => Ok(lane_folder.map(|folder| vec![folder.join("tmp")])),
        },
        None => Ok(None),
    }
}

/// The seat's role glob roots plus its own lane's `tmp` folder (`FRANK_SCRATCH`) when in a lane,
/// so every role with a scoped write may write its own job scratch. The shared temp-folder
/// allowance (`temp_scope::in_temp_scratch`) is applied in `check_scope`, not added as a root:
/// keeping `/tmp` out of the roots also keeps delete roots and cleanup sweeps unchanged.
fn scoped_roots(
    roots: &BTreeMap<String, String>,
    globs: &[String],
    lane_folder: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    let mut paths = resolve_write_scope(roots, globs, lane_folder)?;
    if let Some(folder) = lane_folder {
        let tmp = folder.join("tmp");
        if !paths.contains(&tmp) {
            paths.push(tmp);
        }
    }
    Ok(paths)
}

/// The directories a seat's write scope globs name. Each `root/pattern` resolves its root through
/// `roots` (name to absolute directory) and keeps the literal directories of the pattern before its
/// first wildcard, except root `scratch` in a lane (`lane_folder` is `Some`), which resolves to the
/// lane's own `<lane folder>/tmp`. An unknown root is an error that names it.
fn resolve_write_scope(
    roots: &BTreeMap<String, String>,
    globs: &[String],
    lane_folder: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    globs
        .iter()
        .map(|glob| {
            let (root, pattern) = glob.split_once('/').unwrap_or((glob.as_str(), ""));
            let base = match (root, lane_folder) {
                ("scratch", Some(folder)) => folder.join("tmp"),
                _ => {
                    let Some(dir) = roots.get(root) else {
                        bail!("tools.writeScopeRoots has no root `{root}` for the seat scope `{glob}`");
                    };
                    PathBuf::from(dir)
                }
            };
            Ok(base.join(literal_dir(pattern.trim_start_matches('/'))))
        })
        .collect()
}

/// The literal directories of a `/`-separated pattern before its first wildcard, keeping a leading `/`.
fn literal_dir(pattern: &str) -> PathBuf {
    let mut dir = if pattern.starts_with('/') {
        PathBuf::from("/")
    } else {
        PathBuf::new()
    };
    dir.extend(
        pattern
            .split('/')
            .filter(|segment| !segment.is_empty())
            .take_while(|segment| !segment.contains(['*', '?', '[', '{'])),
    );
    dir
}


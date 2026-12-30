//! The shell policy a lane's commands run under, on its first run and every continuation.
//!
//! Source: moved from crates/frank-daemon/src/lanes/runtime/resume.rs

use super::*;

impl LaneRuntime {
    /// [`Self::lane_shell_with`] for a continuation. The lane normally has its git settings file from its
    /// first run, so the file is looked up here and not on the blocking pool.
    pub(in crate::lanes::runtime) fn lane_shell(
        &self,
        lane: &str,
        workspace: Option<&LaneWorkspace>,
        write: bool,
        seat: &str,
        priority: Option<&str>,
    ) -> Rc<ShellPolicy> {
        let git_config = self.lane_gitconfig(lane, workspace)();
        self.lane_shell_with(lane, workspace, write, seat, priority, git_config)
    }

    /// The shell policy lane `lane` runs under, on a first run and every continuation: from the
    /// workspace it runs in, whether it writes, its seat against `lanes.readOnlySeats` and its
    /// `priority` level name. `FRANK_ROOT_SESSION` is the session whose `task` call spawned the
    /// lane's tree, read from the topmost row (a topmost revived row with no session climbs on from
    /// the lane it was revived from). The walk reads retired rows from the archive. With no session,
    /// or a parent in neither place, it is unset: no daemon's value leaks and no wrong root is named.
    /// It also exports `git_config`, the lane's own git settings file ([`Self::lane_gitconfig`]), as
    /// `GIT_CONFIG_GLOBAL`, and it unsets the agent-directory variable (`app.agentDirEnv`) so the lane
    /// shell inherits no `FRANK_CODING_AGENT_DIR` (a call's own `env` pair for it is kept), and any
    /// `CARGO_TARGET_DIR` the daemon itself inherited.
    pub(in crate::lanes::runtime) fn lane_shell_with(
        &self,
        lane: &str,
        workspace: Option<&LaneWorkspace>,
        write: bool,
        seat: &str,
        priority: Option<&str>,
        git_config: Option<PathBuf>,
    ) -> Rc<ShellPolicy> {
        let mut env = workspace.map_or_else(Vec::new, LaneWorkspace::env);
        // A lane's git index is the one git resolves from the lane's worktree. Exported into
        // the shell it reached every child the lane started, a daemon started from that shell
        // included, whose lanes then wrote another worktree's index.
        env.retain(|(key, _)| key != "GIT_INDEX_FILE");
        env.push((
            frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV.to_owned(),
            self.daemon_socket.to_string_lossy().into_owned(),
        ));
        env.push((
            frank_rpc::daemon::LANE_DEPTH_ENV.to_owned(),
            self.real_depth(lane).to_string(),
        ));
        // This daemon's `frank` goes first on the lane's `PATH`, so a lane on a peer whose
        // daemon service `PATH` names no install still finds `frank`
        // (`worker_process::frank_dir`).
        let frank_on_path =
            worker_process::frank_dir(&self.generation.setup.global_only.settings, &self.agent_dir);
        worker_process::prepend_frank_dir(&mut env, frank_on_path.as_deref());
        if let Some(build) = priority.and_then(|level| self.settings.priority.get(level)) {
            env.push(("BUILD_PRIORITY".to_owned(), build.build.clone()));
        }
        // The lane's own git settings file: an include of the shared global gitconfig and the author
        // (the project's `gate.identity`, else the shared file's own user), so `git config --global` in one
        // lane's shell never changes another lane's author or the shared file. On macOS it also
        // caps `git grep`'s threads.
        if let Some(config) = git_config {
            env.push((
                "GIT_CONFIG_GLOBAL".to_owned(),
                config.to_string_lossy().into_owned(),
            ));
        }
        // The shell inherits no FRANK_CODING_AGENT_DIR: a lane's `frank` and the tools find the agent
        // dir from FRANK_LANE_DAEMON_SOCKET, and an agent's `rm -rf "$FRANK_CODING_AGENT_DIR"` must
        // not name the live folder. A call's own `env` pair for it is kept, so a scratch call
        // reaches its scratch agent dir. A shell unsets before it sets, so a read-only lane
        // keeps the target `LaneWorkspace::env` gives it, and a write lane has none, whatever target
        // the shell this daemon was started from had.
        let mut unset = vec![
            "GIT_INDEX_FILE".to_owned(),
            "CARGO_TARGET_DIR".to_owned(),
            self.generation.setup.app.agent_dir_env.clone(),
        ];
        let root_session = {
            let orch = self.orch.borrow();
            let mut top = orch.lane_or_archived(lane);
            loop {
                let Some(row) = top else { break None };
                let session = row.session.as_deref().filter(|s| !s.is_empty());
                top = match row.parent.as_deref().filter(|&parent| parent != row.id) {
                    Some(parent) => orch.lane_or_archived(parent),
                    None => {
                        let from = row.revived_from.as_deref().filter(|_| session.is_none());
                        match from.and_then(|from| orch.lane_or_archived(from)) {
                            Some(above) => Some(above),
                            None => break session.map(str::to_owned),
                        }
                    }
                };
            }
        };
        match root_session {
            Some(session) => env.push(("FRANK_ROOT_SESSION".to_owned(), session)),
            None => unset.push("FRANK_ROOT_SESSION".to_owned()),
        }
        Rc::new(ShellPolicy {
            env,
            unset,
            refuse: shell_refuse(
                write,
                seat,
                &self.settings.get::<LanesSettings>().read_only_seats,
                workspace.map(|workspace| {
                    workspace
                        .worktree()
                        .unwrap_or_else(|| workspace.cwd().to_path_buf())
                }),
                // The lane's scratch folder: `LaneWorkspace::env` exports the same `lane dir/tmp` as FRANK_SCRATCH.
                workspace
                    .and_then(|workspace| workspace.lane_dir())
                    .map(|dir| dir.join("tmp")),
            ),
            write,
            transcript: std::cell::OnceCell::new(),
        })
    }

    /// The job that writes the lane's git settings file `<lane dir>/gitconfig`. It reads settings and may
    /// run git, so a start runs it off the loop; what it needs from the runtime is copied here.
    ///
    /// The file is written once and kept on resume: an include of the shared global gitconfig (the daemon's `GIT_CONFIG_GLOBAL` unless it names a lane's own
    /// file, else `$HOME/.gitconfig`) and the author as `user.name` and `user.email`. The author is
    /// the project's valid `gate.identity` when it names one, else the shared file's own `user.name`
    /// and `user.email`, since git does not follow an include for a `--global` read. On macOS the file
    /// opens with `grep.threads` from the global layer's `tools.walkConcurrency`, before the include,
    /// so a value the shared gitconfig sets wins. The job returns the path when the file exists or was
    /// written; `None` when it could not be written (the lane keeps the inherited git config then).
    pub(in crate::lanes::runtime) fn lane_gitconfig(
        &self,
        lane: &str,
        workspace: Option<&LaneWorkspace>,
    ) -> impl FnOnce() -> Option<PathBuf> + Send + 'static + use<> {
        let dir = workspace
            .and_then(|workspace| workspace.lane_dir())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.workspace_root().join(lane));
        let project_dir = workspace
            .map(|workspace| workspace.cwd().to_path_buf())
            .or_else(|| {
                self.orch
                    .borrow()
                    .lane_or_archived(lane)
                    .and_then(|row| row.cwd.clone())
            });
        let lane = lane.to_owned();
        let lanes_root = self.workspace_root().to_path_buf();
        let own_identity = self.settings.get::<GateSettings>().identity.clone();
        let grep_threads = self
            .generation
            .setup
            .global_only
            .settings
            .get::<ToolsSettings>()
            .walk_concurrency;
        move || {
            let file = dir.join("gitconfig");
            if file.is_file() {
                return Some(file);
            }
            let shared = shared_git_configs(&lanes_root);
            let identity = project_dir
                .map(|cwd| {
                    frank_fs::git_worktree::linked_worktree(&cwd).map_or(cwd, |linked| linked.main)
                })
                .and_then(|dir| frank_runtime::runtime::setup::Setup::read_in(dir, None).ok())
                .map(|setup| setup.loaded.settings.get::<GateSettings>().identity.clone())
                .unwrap_or(own_identity);
            let mut text = format!("# Written by the daemon for lane {lane}.\n");
            // git grep starts a thread per core, and on macOS the extra ones only burn system time.
            // Git takes the last value it reads, so this stays above the include.
            if cfg!(target_os = "macos") {
                text.push_str(&format!("[grep]\n\tthreads = {grep_threads}\n"));
            }
            for shared in &shared {
                text.push_str(&format!(
                    "[include]\n\tpath = {}\n",
                    gitconfig_quote(&shared.to_string_lossy())
                ));
            }
            let value = identity.trim();
            let settings_author = if !value.is_empty()
                && frank_settings::gate::check_identity(value).is_ok()
                && let Some((name, rest)) = value.split_once('<')
                && let Some((email, _)) = rest.split_once('>')
            {
                Some((name.trim().to_owned(), email.trim().to_owned()))
            } else {
                None
            };
            let author = settings_author.or_else(|| shared_user(&shared));
            if let Some((name, email)) = author {
                text.push_str(&format!(
                    "[user]\n\tname = {}\n\temail = {}\n",
                    gitconfig_quote(&name),
                    gitconfig_quote(&email)
                ));
            }
            if let Err(error) = std::fs::create_dir_all(&dir) {
                eprintln!(
                    "frank-daemon: lane {lane} gitconfig dir {}: {error}",
                    dir.display()
                );
                return None;
            }
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&file)
                .and_then(|mut out| std::io::Write::write_all(&mut out, text.as_bytes()))
            {
                Ok(()) => Some(file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Some(file),
                Err(error) => {
                    eprintln!(
                        "frank-daemon: lane {lane} gitconfig {}: {error}",
                        file.display()
                    );
                    None
                }
            }
        }
    }
}

/// The shared git config files a lane's file includes, in the order git reads them. When the
/// daemon's `GIT_CONFIG_GLOBAL` names a file that is not a lane's own, that one file alone. Else
/// git's two global files: `$XDG_CONFIG_HOME/git/config` (`$HOME/.config/git/config` when unset),
/// then `$HOME/.gitconfig`. A daemon started from a lane's shell inherits that lane's own
/// `<lanes root>/<lane>/gitconfig` as `GIT_CONFIG_GLOBAL`; such a file is private to that lane, so
/// the two global files are taken instead. A relative path is taken from the daemon's directory,
/// since a lane's commands run in the lane's.
fn shared_git_configs(lanes_root: &Path) -> Vec<PathBuf> {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(path) = set("GIT_CONFIG_GLOBAL").map(PathBuf::from) {
        let path = if path.is_relative() {
            std::env::current_dir().map_or_else(|_| path.clone(), |cwd| cwd.join(&path))
        } else {
            path
        };
        let lane_file = path.file_name() == Some(std::ffi::OsStr::new("gitconfig"))
            && path.parent().and_then(Path::parent) == Some(lanes_root);
        if !lane_file {
            return vec![path];
        }
    }
    let Some(home) = set("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let xdg = set("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
    vec![xdg.join("git").join("config"), home.join(".gitconfig")]
}

/// The `user.name` and `user.email` git reads from the shared files `shared`, each key from the
/// last file that sets it, as git's own last-value-wins read does. `None` unless both are set.
fn shared_user(shared: &[PathBuf]) -> Option<(String, String)> {
    let get = |key: &str| {
        shared.iter().rev().find_map(|file| {
            let out = std::process::Command::new("git")
                .args(["config", "--file"])
                .arg(file)
                .args(["--get", key])
                .output()
                .ok()?;
            let value = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            (out.status.success() && !value.is_empty()).then_some(value)
        })
    };
    Some((get("user.name")?, get("user.email")?))
}

/// A gitconfig value in double quotes, with `\\` and `"` escaped.
fn gitconfig_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

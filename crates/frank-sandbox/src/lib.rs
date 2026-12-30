//! The macOS Seatbelt sandbox: the SBPL profile a shell runs under, the write scope and network
//! endpoints it grants, the pinned-path refusal for a relative path that escapes the working
//! directory, and the `ps` to `pgrep` rewrite. Source: old Frank's
//! `crates/frank_tools/src/privilege.rs` at earlier Frank release `362917b0` and its
//! `crates/frank_tools/src/ps_rewrite.rs` at earlier Frank `4d0392bdd`.

pub mod network;

mod cat_rewrite;
#[cfg(target_os = "linux")]
mod landlock;
mod kept;
mod protected;
mod ps_rewrite;
mod write_limit;
mod write_scope;

use std::ffi::OsString;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::Deserialize;
use tokio::process::Command;

use frank_fs::path_utils::{expand_path, pin_relative};

pub use kept::Released;
pub use write_scope::{linked_worktree_roots, same_git_repository};
use protected::Protected;
use ps_rewrite::ps_pattern;
pub use write_limit::WriteLimit;

/// First stdout line of a command whose `ps` was rewritten to `pgrep`.
pub const PS_REWRITE_NOTE: &str = "note: ps rewritten to pgrep (sandbox refuses ps)";
/// First stdout line of a command whose `cat -A` was rewritten to `cat -et`.
pub const CAT_REWRITE_NOTE: &str = "note: cat -A rewritten to cat -et (macOS cat has no -A)";

/// The refusal for a write the `read-only` mode never allows.
const READ_ONLY_WRITE_REFUSAL: &str = "sandbox.mode is read-only: writes are refused";

/// The refusal for a program the seatbelt cannot run.
const INSPECTION_REFUSAL: &str = "unsupported-capability: setuid/setgid process inspection binaries (ps, top) cannot be executed under the sandbox; use pgrep";

/// The program that applies a Seatbelt profile to the command it runs.
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxMode {
    Off,
    WorkspaceWrite,
    /// `workspace-write` confinement through `bwrap` (bubblewrap) on Linux, the same write scope
    /// and path-escape refusal, with the network unshared.
    Bubblewrap,
    ReadOnly,
}

impl SandboxMode {
    /// Seatbelt is the only confinement Frank has and exists on macOS alone, so only there a shell
    /// starts confined; elsewhere it runs unwrapped, and an explicit mode still gets the refusal in
    /// `Sandbox::command`.
    pub const PLATFORM_DEFAULT: Self = if cfg!(target_os = "macos") {
        Self::WorkspaceWrite
    } else {
        Self::Off
    };

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::WorkspaceWrite => "workspace-write",
            Self::Bubblewrap => "bubblewrap",
            Self::ReadOnly => "read-only",
        }
    }
}

/// What the profile lets a confined command write: nothing, or the subpaths it names.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WriteScope {
    None,
    Paths { subpaths: Vec<PathBuf> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Capability {
    ProcessExecution,
    ProcessInspection,
}

/// Whether a policy lets a program run at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityResult {
    Supported,
    Unsupported(&'static str),
}

/// One SBPL profile's grants. The largest one is filesystem-wide reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivilegePolicy {
    write: WriteScope,
    literal_writes: Vec<PathBuf>,
    exec: bool,
    network_endpoints: Vec<(IpAddr, u16)>,
    /// TCP listen on any address of this host and connect to any of its ports (`Sandbox::with_loopback`).
    loopback: bool,
    /// Binding and connecting a unix socket under each write root (the scratch seat only).
    unix_sockets: bool,
    /// Write roots granted without socket rules (the darwin user temp dir, which holds other users' sockets).
    file_only_roots: Vec<PathBuf>,
    /// Writable like `file_only_roots`, except their top-level `frank-`/`frank_` entries (Frank's own staged code and sockets).
    temp_roots: Vec<PathBuf>,
    /// The user's protected paths, denied last (`Sandbox::with_kept`).
    kept: Vec<PathBuf>,
}

impl PrivilegePolicy {
    /// Writes under `root` only, process execution allowed, network egress denied.
    fn least_privilege(roots: &[PathBuf]) -> Self {
        Self {
            write: WriteScope::Paths {
                subpaths: roots.to_vec(),
            },
            literal_writes: Vec::new(),
            exec: true,
            network_endpoints: Vec::new(),
            loopback: false,
            unix_sockets: false,
            file_only_roots: Vec::new(),
            temp_roots: Vec::new(),
            kept: Vec::new(),
        }
    }

    /// Reads and process execution, no writes.
    fn read_only() -> Self {
        Self {
            write: WriteScope::None,
            literal_writes: Vec::new(),
            exec: true,
            network_endpoints: Vec::new(),
            loopback: false,
            unix_sockets: false,
            file_only_roots: Vec::new(),
            temp_roots: Vec::new(),
            kept: Vec::new(),
        }
    }

    /// The same grants with one more file writable: exactly that path, not a subtree (a literal grant, so a job cannot create a directory there and write under it).
    fn with_write_path(mut self, path: &Path) -> Self {
        self.literal_writes.push(path.to_path_buf());
        self
    }

    /// Adds outbound TCP on the port of each resolved endpoint. The profile names that port on
    /// `localhost`, because a Seatbelt `remote tcp` address accepts only `*` or `localhost` as its
    /// host: a profile carrying an IP is rejected whole, which would fail every command. A
    /// configured remote endpoint therefore resolves and grants its port on loopback only. A set
    /// with an unspecified address or port 0 is refused whole, so a bad entry grants no network
    /// rather than some.
    fn with_network_endpoints(mut self, mut endpoints: Vec<(IpAddr, u16)>) -> Self {
        if endpoints
            .iter()
            .any(|(ip, port)| *port == 0 || ip.is_unspecified())
        {
            self.network_endpoints.clear();
            return self;
        }
        endpoints.sort_unstable();
        endpoints.dedup();
        self.network_endpoints = endpoints;
        self
    }

    fn has_writes(&self) -> bool {
        matches!(&self.write, WriteScope::Paths { .. })
            || !self.literal_writes.is_empty()
            || !self.temp_roots.is_empty()
    }

    fn capability(&self, capability: Capability) -> CapabilityResult {
        match capability {
            Capability::ProcessExecution if self.exec => CapabilityResult::Supported,
            Capability::ProcessExecution => {
                CapabilityResult::Unsupported("unsupported-capability: process execution")
            }
            Capability::ProcessInspection => CapabilityResult::Unsupported(INSPECTION_REFUSAL),
        }
    }

    /// Refuses the process inspection binaries the seatbelt cannot run. A path with a directory in
    /// it is the caller's own program, not the system spelling.
    pub fn capability_for_program(&self, program: &str) -> CapabilityResult {
        let Some(basename) = program.rsplit('/').next().filter(|name| !name.is_empty()) else {
            return self.capability(Capability::ProcessExecution);
        };
        let is_system_binary_spelling = program.starts_with('/') || !program.contains('/');
        if is_system_binary_spelling
            && matches!(basename.to_ascii_lowercase().as_str(), "ps" | "top")
        {
            self.capability(Capability::ProcessInspection)
        } else {
            self.capability(Capability::ProcessExecution)
        }
    }

    fn to_sbpl(&self) -> Result<String> {
        let mut profile = String::from("(version 1)\n(deny default)\n");
        if self.exec {
            profile.push_str("(allow process*)\n");
            // A lane stops the processes it started in its own sandbox (the kit daemon), never anything outside it.
            profile.push_str("(allow signal (target same-sandbox))\n");
        }
        profile.push_str("(allow sysctl-read)\n(allow mach-lookup)\n(allow file-read*)\n");
        // The last matching rule wins, so these come first: a later grant inside a denied entry still holds.
        for path in &self.temp_roots {
            if let Some(path) = sb_literal(path) {
                profile.push_str(&format!("(allow file-write* (subpath \"{path}\"))\n"));
                let escaped = regex_escape(path);
                profile.push_str(&format!(
                    "(deny file-write* (regex #\"^{escaped}/frank[-_]\"))\n"
                ));
            }
        }
        if let WriteScope::Paths { subpaths } = &self.write {
            let mut subpaths = subpaths.iter().collect::<Vec<_>>();
            subpaths.sort();
            for path in subpaths {
                if let Some(path) = sb_literal(path) {
                    profile.push_str(&format!("(allow file-write* (subpath \"{path}\"))\n"));
                    if self.unix_sockets {
                        profile.push_str(&format!(
                            "(allow network-bind (local unix-socket (subpath \"{path}\")))\n"
                        ));
                        profile.push_str(&format!(
                            "(allow network-outbound (remote unix-socket (subpath \"{path}\")))\n"
                        ));
                    }
                }
            }
        }
        for path in &self.file_only_roots {
            if let Some(path) = sb_literal(path) {
                profile.push_str(&format!("(allow file-write* (subpath \"{path}\"))\n"));
            }
        }
        for path in &self.literal_writes {
            if let Some(path) = sb_literal(path) {
                profile.push_str(&format!("(allow file-write* (literal \"{path}\"))\n"));
            }
        }
        if self.has_writes() {
            profile.push_str("(allow file-write-data (literal \"/dev/null\"))\n");
        }
        if !self.network_endpoints.is_empty() {
            profile.push_str("(allow network-outbound (remote unix-socket (literal \"/private/var/run/mDNSResponder\")))\n");
            // Deduped by equality first, so a duplicate rule never depends on the sort grouping it.
            let mut ports: Vec<u16> = Vec::new();
            for (_, port) in &self.network_endpoints {
                if !ports.contains(port) {
                    ports.push(*port);
                }
            }
            ports.sort_unstable();
            for port in ports {
                profile.push_str(&format!(
                    "(allow network-outbound (remote tcp \"localhost:{port}\"))\n"
                ));
            }
        }
        if self.loopback {
            profile.push_str("(allow network-bind (local tcp \"localhost:*\"))\n");
            profile.push_str("(allow network-inbound (local tcp \"localhost:*\"))\n");
            profile.push_str("(allow network-outbound (remote tcp \"localhost:*\"))\n");
        }
        profile.push_str("(allow file-ioctl (literal \"/dev/dtracehelper\"))\n(allow file-ioctl (regex #\"^/dev/fd/\"))\n");
        profile.push_str("(allow file-read-data file-write-data file-ioctl (literal \"/dev/ptmx\"))\n(allow file-read-data file-write-data file-ioctl (regex #\"^/dev/ttys[0-9]+$\"))\n");
        // /bin/bash 3.2 and /bin/sh write a here-document to /private/var/tmp/sh-thd-<digits> and ignore TMPDIR
        // (measured 2026-12-16: `exec 3<<EOF` with lsof, and a here-doc under TMPDIR set to an existing dir).
        // Creating that file also needs create and data on the directory vnode itself (measured: without
        // the directory rule the open still fails; with it, touch of any other name in /private/var/tmp is refused).
        profile.push_str("(allow file-write-create file-write-data (regex #\"^/private/var/tmp$\"))\n");
        profile.push_str("(allow file-write-create file-write-data file-write-unlink (regex #\"^/private/var/tmp/sh-thd-[0-9]+$\"))\n");
        // Last, so no allow above re-grants it: a moved temp root would escape the frank[-_] deny.
        for path in &self.temp_roots {
            if let Some(path) = sb_literal(path) {
                profile.push_str(&format!("(deny file-write-unlink (literal \"{path}\"))\n"));
            }
        }
        self.protected().deny_sbpl(&mut profile)?;
        kept::deny_rules(&self.kept, &mut profile)?;
        Ok(profile)
    }

    /// The protected paths under the roots this policy grants; temp dirs are not project roots.
    fn protected(&self) -> Protected {
        let subpaths = match &self.write {
            WriteScope::Paths { subpaths } => subpaths.as_slice(),
            WriteScope::None => &[],
        };
        Protected::new(subpaths.iter().chain(&self.file_only_roots))
    }
}

fn sb_literal(path: &Path) -> Option<&str> {
    let path = path.to_str()?;
    if path.contains(['"', '\\', '\n', '\r', '\0']) {
        return None;
    }
    Some(path)
}

/// `text` with every regex metacharacter backslash-escaped, for an SBPL `regex` rule.
fn regex_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
        ) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// The profile's root. `/tmp` is a symlink to `/private/tmp`, and an SBPL `subpath` grant on the
/// link denies writes inside the directory it points at, so the profile carries the real path.
fn canonical(root: &Path) -> PathBuf {
    root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
}

/// `canonical` for a file that may not exist yet: its directory is resolved, its name kept.
fn canonical_file(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => canonical(dir).join(name),
        _ => path.to_path_buf(),
    }
}

/// Creates the file a job's shell writes its exit code to, when it is missing. Bubblewrap binds only a file that
/// exists, and a Landlock rule opens its path, so the job's shell needs it there before it runs.
fn create_writable_file(file: &Path) -> Result<()> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .map(drop)
        .map_err(|error| anyhow::anyhow!("sandbox: cannot create {}: {error}", file.display()))
}

/// The main checkout root and the lane's own linked worktree root, both canonical.
#[derive(Debug, Clone)]
struct MainCheckout {
    main_root: PathBuf,
    worktree_root: PathBuf,
}

/// The sandbox a run's shells, background jobs and file tools share.
#[derive(Debug, Clone)]
pub struct Sandbox {
    mode: SandboxMode,
    root: PathBuf,
    write_roots: Vec<PathBuf>,
    endpoints: Vec<(IpAddr, u16)>,
    rewrite_ps: bool,
    /// Set by `with_rewrite_cat`.
    rewrite_cat: bool,
    /// Set by `with_loopback`.
    loopback: bool,
    bwrap: Option<PathBuf>,
    /// The directories `check_write` confines a write to, or `None` for no seat scope.
    write_scope: Option<Vec<PathBuf>>,
    /// Set by `with_temp_scratch`: the shared predicate over a path's spelled and physical forms
    /// that lets `check_scope` accept a scratch file in the temp folder the shell already writes.
    temp_scratch: Option<fn(&str, &str) -> bool>,
    /// Set by `with_exact_write_roots`: the scratch seat's roots, which may hold unix sockets.
    exact_roots: bool,
    /// Set by `with_file_write_roots`: roots writable without socket rules.
    file_only_roots: Vec<PathBuf>,
    /// Set by `with_temp_write_roots`: temp dirs writable apart from Frank's own entries.
    temp_roots: Vec<PathBuf>,
    /// Set by `with_kept`: the user's protected paths, refused for every write in every mode.
    kept: Vec<PathBuf>,
    /// Set by `with_released`: the approved calls that may run unboxed, once each.
    released: Option<Released>,
    /// Set by `with_env`: the variables a shell under this sandbox gets on top of the call's own.
    env: Vec<(String, String)>,
    /// Set by `with_main_checkout_refused`: the main checkout root and the lane's own worktree root.
    main_checkout: Option<MainCheckout>,
    /// Set by `with_write_limit`: the user's `/freeze` directory, shared by every clone.
    write_limit: WriteLimit,
    /// Set by `with_landlock`: the bash command is confined by the kernel's Landlock ruleset over the write scope,
    /// in place of bubblewrap's argv, which is then not used.
    landlock: bool,
}

impl Sandbox {
    pub fn new(mode: SandboxMode, root: &Path, endpoints: &[String], rewrite_ps: bool) -> Self {
        Self {
            mode,
            root: canonical(root),
            write_roots: vec![canonical(root)],
            endpoints: network::endpoints(endpoints),
            rewrite_ps,
            rewrite_cat: false,
            loopback: false,
            bwrap: resolve_bwrap(),
            write_scope: None,
            temp_scratch: None,
            exact_roots: false,
            file_only_roots: Vec::new(),
            temp_roots: Vec::new(),
            kept: Vec::new(),
            released: None,
            env: Vec::new(),
            main_checkout: None,
            write_limit: WriteLimit::default(),
            landlock: false,
        }
    }

    /// Confines each bash command with Landlock instead of bubblewrap, under the same write scope `bubblewrap`
    /// would grant: write rights under the write roots, and no TCP or UDP bind or connect, loopback included. Set
    /// where bubblewrap cannot run. Only commands made by `command` and `command_writing` are confined, through the
    /// wrapper's argv; an eval kernel's launch prefix is refused, since it has no Landlock form.
    pub fn with_landlock(mut self) -> Self {
        self.landlock = true;
        self
    }

    /// Turns the `cat -A` rewrite on or off (`sandbox.rewriteCat`).
    pub fn with_rewrite_cat(mut self, on: bool) -> Self {
        self.rewrite_cat = on;
        self
    }

    /// Lets a confined command listen on, accept and connect to TCP ports of this host.
    /// This is not a loopback-only grant: Seatbelt's `localhost` matches any address of this host,
    /// so a server that binds 0.0.0.0 is reachable from the local network, and the command may
    /// connect to any TCP service on this host. Bubblewrap needs no rule: the command has its own
    /// network namespace.
    pub fn with_loopback(mut self) -> Self {
        self.loopback = true;
        self
    }

    /// Sets the variables a shell under this sandbox runs with, after the call's own. The scratch
    /// seat uses it to point `TMPDIR` and its tool dirs at its root, where its writes are allowed.
    pub fn with_env(mut self, env: Vec<(String, String)>) -> Self {
        self.env = env;
        self
    }

    pub fn env(&self) -> &[(String, String)] {
        &self.env
    }

    pub fn mode(&self) -> SandboxMode {
        self.mode
    }

    /// The session's write grant is independent of the command's working directory.
    pub fn policy(&self, _root: &Path) -> PrivilegePolicy {
        let mut policy = match self.mode {
            SandboxMode::Off | SandboxMode::WorkspaceWrite | SandboxMode::Bubblewrap => {
                let policy = PrivilegePolicy::least_privilege(&self.write_roots);
                PrivilegePolicy {
                    unix_sockets: self.exact_roots,
                    file_only_roots: self.file_only_roots.clone(),
                    temp_roots: self.temp_roots.clone(),
                    ..policy
                }
            }
            SandboxMode::ReadOnly => PrivilegePolicy::read_only(),
        };
        policy.loopback = self.loopback;
        policy.kept = self.kept.clone();
        policy.with_network_endpoints(self.endpoints.clone())
    }

    /// The command that runs `program`: wrapped in `sandbox-exec -p <profile> -- program` when the
    /// mode is on, the program itself when it is off. A macOS host without `sandbox-exec` fails
    /// rather than run the command unwrapped, and so does a working directory the profile cannot
    /// name, because the write grant would otherwise be dropped without a word.
    pub fn command(&self, program: &Path, root: &Path) -> Result<Command> {
        self.confined(program, root, None)
    }

    /// The command, with one file writable as well: exactly that path, not a subtree (a literal
    /// grant, so a job cannot create a directory there and write under it). A job's shell writes
    /// its exit file this way (an earlier issue).
    pub fn command_writing(&self, program: &Path, root: &Path, file: &Path) -> Result<Command> {
        self.confined(program, root, Some(file))
    }

    fn confined(&self, program: &Path, root: &Path, extra: Option<&Path>) -> Result<Command> {
        if self.landlock {
            return self.landlock_command(program, root, extra);
        }
        let prefix = self.launch_prefix(program, root, extra)?;
        let Some((wrapper, args)) = prefix.split_first() else {
            return Ok(Command::new(program));
        };
        let mut command = Command::new(wrapper);
        command.args(args).arg(program);
        Ok(command)
    }

    /// The argv that wraps `program` in the sandbox, ending in the `--` that precedes the program:
    /// `sandbox-exec -p <profile> --` under Seatbelt, the `bwrap` argv under bubblewrap, and in mode
    /// off nothing, or the wrapper that keeps the protected paths read-only when there are any. `program`
    /// only names it in a refusal; `extra` is the one file that `command_writing` grants.
    pub fn launch_prefix(
        &self,
        program: &Path,
        root: &Path,
        extra: Option<&Path>,
    ) -> Result<Vec<OsString>> {
        if self.landlock {
            bail!(
                "the Landlock box wraps bash commands only, and this machine has no bubblewrap; refusing to run {} without the sandbox",
                program.display()
            );
        }
        match self.mode {
            SandboxMode::Off => self.unboxed_prefix(program),
            SandboxMode::Bubblewrap => self.bubblewrap_prefix(program, root, extra),
            SandboxMode::WorkspaceWrite | SandboxMode::ReadOnly => {
                self.seatbelt_prefix(program, root, extra)
            }
        }
    }

    fn seatbelt_prefix(
        &self,
        program: &Path,
        root: &Path,
        extra: Option<&Path>,
    ) -> Result<Vec<OsString>> {
        if !cfg!(target_os = "macos") {
            bail!(
                "sandbox.mode is \"{}\" but Seatbelt is unavailable on this platform; refusing to run {} without the sandbox",
                self.mode.as_str(),
                program.display()
            );
        }
        if !Path::new(SANDBOX_EXEC).exists() {
            bail!(
                "sandbox.mode is \"{}\" but {SANDBOX_EXEC} is missing; refusing to run {} without the sandbox",
                self.mode.as_str(),
                program.display()
            );
        }
        let root = canonical(root);
        for path in self.write_roots.iter().chain(std::iter::once(&root)) {
            if sb_literal(path).is_none() {
                bail!(
                    "sandbox: the working directory cannot be expressed in a Seatbelt profile: {}",
                    path.display()
                );
            }
        }
        let mut policy = self.policy(&root);
        if let Some(file) = extra {
            let file = canonical_file(file);
            if sb_literal(&file).is_none() {
                bail!(
                    "sandbox: the exit file cannot be expressed in a Seatbelt profile: {}",
                    file.display()
                );
            }
            policy = policy.with_write_path(&file);
        }
        let profile = policy.to_sbpl()?;
        Ok(vec![
            OsString::from(SANDBOX_EXEC),
            "-p".into(),
            profile.into(),
            "--".into(),
        ])
    }

    /// The bubblewrap command: the whole filesystem read-only, each write grant of the policy bound
    /// writable again, no device or proc beyond the usual mounts, and the network unshared. bwrap has
    /// no per-port rule, so a configured `networkEndpoints` entry refuses the command instead of
    /// running it with a grant the sandbox does not keep.
    fn bubblewrap_prefix(
        &self,
        program: &Path,
        root: &Path,
        extra: Option<&Path>,
    ) -> Result<Vec<OsString>> {
        if !self.endpoints.is_empty() {
            bail!(
                "sandbox.mode is \"bubblewrap\" and sandbox.networkEndpoints grants a port, which bubblewrap cannot allow; refusing to run {}",
                program.display()
            );
        }
        let Some(bwrap) = &self.bwrap else {
            bail!(
                "sandbox.mode is \"bubblewrap\" but bwrap is not on PATH; refusing to run {} without the sandbox",
                program.display()
            );
        };
        let mut policy = self.policy(&canonical(root));
        if let Some(file) = extra {
            let file = canonical_file(file);
            create_writable_file(&file)?;
            policy = policy.with_write_path(&file);
        }
        let mut argv = vec![bwrap.as_os_str().to_owned()];
        argv.extend(BWRAP_ISOLATION.map(OsString::from));
        let mut writable = Vec::new();
        if let WriteScope::Paths { subpaths } = &policy.write {
            writable.extend(subpaths);
        }
        writable.extend(&policy.file_only_roots);
        for path in writable.iter().copied().chain(&policy.literal_writes) {
            argv.extend(["--bind".into(), path.as_os_str().to_owned(), path.as_os_str().to_owned()]);
        }
        policy.protected().bind_bwrap(&writable, &mut argv)?;
        kept::read_only_binds(&self.kept, &mut argv);
        argv.push("--".into());
        Ok(argv)
    }

    /// Refuses a relative path that resolves outside `self.root`, judged after `expand_path`. An
    /// absolute path is allowed: the profile grants reads anywhere.
    pub fn check(&self, rel: &str) -> Result<()> {
        if self.mode == SandboxMode::Off || rel.is_empty() {
            return Ok(());
        }
        if expand_path(rel)?.is_absolute() {
            return Ok(());
        }
        pin_relative(&self.root, rel)?;
        Ok(())
    }

    /// Refuses a write to a kept path first, in every mode. Then refuses a write outside `self.root`, judged after `expand_path`, and returns the pinned path
    /// it judged, which is the path the caller must write. `read-only` refuses every write,
    /// including the `write` and `edit` tools, which run in Frank's own process where no seatbelt
    /// applies. `workspace-write` refuses a relative path that escapes the root and an absolute path
    /// outside every write root, unless a non-empty seat write scope covers the target, which
    /// `check_scope` has then already confined. `pin_relative` gets the raw `rel`, which it expands
    /// once itself. In every mode a lane whose cwd is a linked worktree refuses a target in the
    /// main checkout outside its own worktree, so it cannot edit the main checkout; a configured
    /// seat write scope is exempt because `check_scope` has already vetted the target. A target
    /// these allow is still refused outside the user's `/freeze` limit (`with_write_limit`).
    pub fn check_write(&self, rel: &str) -> Result<PathBuf> {
        self.check_kept(rel)?;
        let path = self.check_mode_write(rel)?;
        self.check_limit(rel)?;
        Ok(path)
    }

    /// `check_write` without the user's limit: the seat scope, the main checkout and the mode.
    fn check_mode_write(&self, rel: &str) -> Result<PathBuf> {
        // A seat scope that covers this target already confined it, so the workspace arm below
        // must not refuse it for escaping the cwd: the scoped root lives outside the checkout.
        let scoped = match &self.write_scope {
            Some(scope) => {
                let by_scope = self.check_scope(scope, rel)?;
                if !by_scope && !scope.is_empty() {
                    self.check_main_checkout(rel)?;
                }
                !scope.is_empty()
            }
            None => false,
        };
        if !scoped {
            self.check_main_checkout(rel)?;
        }
        match self.mode {
            SandboxMode::Off => Ok(self.root.join(expand_path(rel)?)),
            SandboxMode::ReadOnly => bail!("{READ_ONLY_WRITE_REFUSAL}"),
            SandboxMode::WorkspaceWrite | SandboxMode::Bubblewrap => {
                let path = self.pinned_write(rel, scoped)?;
                self.refuse_protected(rel, &path)?;
                Ok(path)
            }
        }
    }

    /// The path a confined write of `rel` goes to, refused outside every write grant.
    fn pinned_write(&self, rel: &str, scoped: bool) -> Result<PathBuf> {
        let expanded = expand_path(rel)?;
        // `pin_relative` canonicalizes the root it is given again, so a root swapped for a
        // link elsewhere would judge another place. The pinned path must still lie under
        // the root it was judged against, or it is refused.
        let judged = |base: &Path, spelling: &str| {
            pin_relative(base, spelling)
                .ok()
                .map(|path| canonical_file(&path))
                .filter(|path| path.starts_with(base))
        };
        if let Some(path) = judged(&self.root, rel) {
            return Ok(path);
        }
        if scoped {
            let joined = if expanded.is_absolute() {
                expanded.clone()
            } else {
                self.root.join(&expanded)
            };
            return Ok(canonical_file(&joined));
        }
        // A grant elsewhere takes the spelling it was judged by. An absolute one goes in as
        // given, expanded once. A relative one that escapes the root is spelled from the
        // root, so it expands a second time there: a non-breaking space in the root's own
        // path then refuses the write, which fails closed.
        let spelling = if expanded.is_absolute() {
            rel.to_owned()
        } else {
            self.root.join(&expanded).to_string_lossy().into_owned()
        };
        self.write_roots
            .iter()
            .find_map(|root| judged(root, &spelling))
            .ok_or_else(|| anyhow::anyhow!("path escapes cwd: {rel}"))
    }

    /// The `pgrep` spelling of a bare `ps` command, with the note line, when `sandbox.rewritePs` is
    /// on and the sandbox is on. Any other shape returns `None`, so the command runs as written and
    /// the capability refusal fails it before a shell starts.
    pub fn rewrite_ps(&self, command: &str) -> Option<String> {
        if !self.rewrite_ps || self.mode == SandboxMode::Off {
            return None;
        }
        let pattern = ps_pattern(command)?;
        Some(format!(
            "printf '%s\\n' '{PS_REWRITE_NOTE}'; pgrep -fl {pattern}"
        ))
    }

    /// `command` with `cat -A` spelled `cat -et` after the note line, when `sandbox.rewriteCat` is
    /// on, on macOS, in every sandbox mode. `path` is the `PATH` the command will run with. `None`
    /// means the command runs as written.
    pub fn rewrite_cat(
        &self,
        command: &str,
        path: Option<&std::ffi::OsStr>,
        cwd: &Path,
    ) -> Option<String> {
        if !self.rewrite_cat || !cfg!(target_os = "macos") {
            return None;
        }
        let command = cat_rewrite::rewrite(command, path, cwd)?;
        Some(format!("printf '%s\\n' '{CAT_REWRITE_NOTE}'; {command}"))
    }
}

/// The isolation flags every bubblewrap command starts with: no network, the whole filesystem read-only,
/// a fresh `/dev` and `/proc`.
const BWRAP_ISOLATION: [&str; 8] = ["--unshare-net", "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"];

/// The device directory the box uses, shared by bubblewrap and the Landlock write allowance.
#[cfg(target_os = "linux")]
pub(crate) const DEV_DIR: &str = BWRAP_ISOLATION[5];

/// How long `bubblewrap_works` waits for its probe before it counts the probe as failed, in seconds.
const PROBE_TIMEOUT_SECS: u64 = 5;
/// How often `bubblewrap_works` polls its probe while it waits, in milliseconds.
const PROBE_POLL_MS: u64 = 20;

/// Whether bubblewrap runs here with the same argv `bubblewrap_prefix` builds, around `true`: `bwrap`
/// on `PATH` exits 0 within `PROBE_TIMEOUT_SECS`. False when `bwrap` is not on `PATH`, when it exits
/// non-zero, or when it does not exit in time (it is then killed).
pub fn bubblewrap_works() -> bool {
    let Some(bwrap) = resolve_bwrap() else {
        return false;
    };
    let Ok(mut child) = std::process::Command::new(&bwrap)
        .args(BWRAP_ISOLATION)
        .args(["--", "true"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(PROBE_TIMEOUT_SECS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(PROBE_POLL_MS));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Whether the kernel applies the Landlock box here: a Landlock ABI that denies TCP and UDP ports (ABI 10 or newer).
/// Always false off Linux. Below that ABI no box is offered, so a check asks the person about each approval.
pub fn landlock_works() -> bool {
    #[cfg(target_os = "linux")]
    {
        landlock::works()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// The hidden argv that makes this executable the Landlock wrapper (see `init_landlock_exec`).
pub const LANDLOCK_EXEC_MARKER: &str = "__frank-landlock-exec";

/// Must be the first statement of `main` in every binary that can run a chat's tools. When this process was started
/// as the Landlock wrapper it applies the box to itself and execs the command, and never returns. Off Linux no box
/// is ever offered, so a call with the marker there is refused.
pub fn init_landlock_exec() {
    let mut args = std::env::args_os();
    if !args.nth(1).is_some_and(|arg| arg == *LANDLOCK_EXEC_MARKER) {
        return;
    }
    #[cfg(target_os = "linux")]
    landlock::exec_wrapped(args);
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("frank: {LANDLOCK_EXEC_MARKER} is Linux only");
        std::process::exit(126);
    }
}

/// The bash command under Landlock: this executable as the wrapper, with the write roots and the program in its argv.
/// The wrapper applies the ruleset to its own process before it execs the program, so the box survives the exec helper
/// and a pty. The exit file a job's shell writes is created here first, since the ruleset needs it to exist.
#[cfg(target_os = "linux")]
impl Sandbox {
    fn landlock_command(&self, program: &Path, root: &Path, extra: Option<&Path>) -> Result<Command> {
        let policy = self.policy(&canonical(root));
        let mut writable: Vec<PathBuf> = Vec::new();
        if let WriteScope::Paths { subpaths } = &policy.write {
            writable.extend(subpaths.iter().cloned());
        }
        writable.extend(policy.file_only_roots.iter().cloned());
        writable.extend(policy.literal_writes.iter().cloned());
        if let Some(file) = extra {
            let file = canonical_file(file);
            create_writable_file(&file)?;
            writable.push(file);
        }
        let exe = std::env::current_exe().map_err(|error| {
            anyhow::anyhow!("sandbox: cannot find this executable for the Landlock box: {error}")
        })?;
        let mut command = Command::new(exe);
        command
            .arg(LANDLOCK_EXEC_MARKER)
            .args(&writable)
            .arg("--")
            .arg(program);
        Ok(command)
    }
}

#[cfg(not(target_os = "linux"))]
impl Sandbox {
    fn landlock_command(&self, program: &Path, _root: &Path, _extra: Option<&Path>) -> Result<Command> {
        bail!(
            "sandbox: the Landlock box is Linux only; refusing to run {} without the sandbox",
            program.display()
        )
    }
}

/// The `bwrap` the bubblewrap mode runs a command through: the first `bwrap` file on `PATH`, made
/// absolute. The wrapper is resolved once at construction so a per-call PATH on the returned
/// Command cannot pick another program.
fn resolve_bwrap() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("bwrap"))
        .find(|candidate| is_executable_file(candidate))?
        .canonicalize()
        .ok()
}

/// A regular file with an execute bit: a PATH lookup skips any other `bwrap`, so the resolver does too.
fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

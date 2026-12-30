use super::*;
use frank_mcp::supervisor::{KernelKey, KernelLang};
use super::kernel_wrap::{KernelGap, kernel_command};

/// The directory the TypeScript host reads extensions from under the agent directory and under the
/// project config directory (through the default `extensions.tsRoots`).
pub const EXTENSIONS_DIR: &str = "extensions";

/// The directories the TypeScript host may read: the agent directory's `extensions`, then each
/// `extensions.tsRoots` entry, absolute or relative to `cwd` when `trusted`. Not filtered to existing
/// directories, so the input stamp sees one that is created later.
pub fn ts_root_candidates(
    ext: &ExtensionsSettings,
    agent_dir: &Path,
    cwd: &Path,
    trusted: bool,
) -> Vec<PathBuf> {
    let mut roots = vec![agent_dir.join(EXTENSIONS_DIR)];
    for entry in &ext.ts_roots {
        let path = Path::new(entry);
        if path.is_absolute() {
            roots.push(path.to_path_buf());
        } else if trusted {
            roots.push(cwd.join(path));
        }
    }
    roots
}

/// Stages the sources and plans the spawn of one bundled piece. The error is the warning it gives,
/// and the run continues without the piece.
pub(super) fn prepare_piece(
    piece: Bundled,
    settings: &Settings,
    env: &RegistryEnv<'_>,
) -> Result<Prepared, String> {
    let name = piece.name();
    let stage = stage().map_err(|error| format!("Extension {name} failed: {error}"))?;
    let plan = plan(piece, &stage.root, settings, env)
        .map_err(|error| format!("Extension {name} failed: {error}"))?;
    check_plan_tools(&plan, env.app.mcp.max_tool_name_length)?;
    Ok(Prepared { stage, plan })
}

fn plan(
    piece: Bundled,
    root: &Path,
    settings: &Settings,
    env: &RegistryEnv<'_>,
) -> Result<Plan, String> {
    let ext = settings.get::<ExtensionsSettings>();
    match piece {
        Bundled::TsHost => {
            bun(&ext.bun)?;
            let mut args = vec![
                root.join("ext-ts")
                    .join("host.ts")
                    .to_string_lossy()
                    .into_owned(),
            ];
            for dir in ts_roots(ext, env) {
                args.push("--root".to_owned());
                args.push(dir.to_string_lossy().into_owned());
            }
            Ok(Plan {
                name: piece.name(),
                command: ext.bun.clone(),
                args,
                env: BTreeMap::new(),
                key: ChildKey::Ext(Arc::from(piece.name())),
                lease: None,
                call: None,
                tools: ext.ts_tools.clone(),
            })
        }
        Bundled::Browser => {
            bun(&ext.bun)?;
            let mut args = vec![
                root.join("browser")
                    .join("browser.ts")
                    .to_string_lossy()
                    .into_owned(),
                "--max-bytes".to_owned(),
                settings.get::<BrowserSettings>().max_bytes.to_string(),
                "--max-bytes-ceiling".to_owned(),
                settings
                    .get::<BrowserSettings>()
                    .max_bytes_ceiling
                    .to_string(),
            ];
            for host in &settings.get::<BrowserSettings>().allow_hosts {
                args.push("--allow-host".to_owned());
                args.push(host.clone());
            }
            Ok(Plan {
                name: piece.name(),
                command: ext.bun.clone(),
                args,
                env: BTreeMap::new(),
                key: ChildKey::Ext(Arc::from(piece.name())),
                lease: None,
                call: None,
                tools: BTreeMap::from([(WILDCARD.to_owned(), WILDCARD.to_owned())]),
            })
        }
        // The kernels plan through `kernel_plan`, which the registry calls on the first `eval`
        // call for a language.
        Bundled::PyEval | Bundled::JsEval => Err(format!(
            "Extension {} is planned on its first eval call",
            piece.name()
        )),
    }
}

/// The launch plan of one eval kernel: the interpreter or JS runtime, the staged runner, and the
/// child keyed to the session tree so one kernel serves its cells. `StartedPieces::start` plans
/// an own-tools kernel here, and `Registry::start_kernel` plans a lazy one on its first cell.
pub(super) fn kernel_plan(
    piece: Bundled,
    root: &Path,
    eval: &EvalSettings,
    connect: &ConnectEnv,
) -> Result<Plan, String> {
    match piece {
        Bundled::PyEval => {
            let command = kernel_command(piece, eval, &connect.cwd, connect.trusted)
                .map_err(KernelGap::into_message)?;
            let runner = root.join("py-eval").join("runner.py");
            Ok(Plan {
                name: piece.name(),
                command,
                args: vec![
                    "-u".to_owned(),
                    runner.to_string_lossy().into_owned(),
                    "--cell-timeout-secs".to_owned(),
                    eval.cell_timeout_secs.to_string(),
                    "--max-parallel-tool-calls".to_owned(),
                    connect.max_parallel_tool_calls.to_string(),
                ],
                key: ChildKey::Kernel(KernelKey {
                    tree: connect.root_session_id.to_owned(),
                    lang: KernelLang::Python,
                }),
                lease: Some(KernelLease(Arc::new(AsyncMutex::new(())))),
                call: Some(kernel_policy(eval)),
                tools: eval.python_tools.clone(),
                env: BTreeMap::new(),
            })
        }
        Bundled::JsEval => {
            let command = kernel_command(piece, eval, &connect.cwd, connect.trusted)
                .map_err(KernelGap::into_message)?;
            let runner = root.join("js-eval").join("runner.js");
            Ok(Plan {
                name: piece.name(),
                command,
                args: vec![
                    runner.to_string_lossy().into_owned(),
                    "--cell-timeout-secs".to_owned(),
                    eval.cell_timeout_secs.to_string(),
                ],
                key: ChildKey::Kernel(KernelKey {
                    tree: connect.root_session_id.to_owned(),
                    lang: KernelLang::Js,
                }),
                lease: Some(KernelLease(Arc::new(AsyncMutex::new(())))),
                call: Some(kernel_policy(eval)),
                tools: eval.js_tools.clone(),
                env: BTreeMap::new(),
            })
        }
        _ => Err(format!("Extension {} is not an eval kernel", piece.name())),
    }
}

pub(super) fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Whether a runtime command can run: a bare name must be on PATH, a path must name a file.
pub(super) fn runtime_found(command: &str) -> bool {
    if Path::new(command).components().count() > 1 {
        Path::new(command).is_file()
    } else {
        find_on_path(command).is_some()
    }
}

/// The bundled piece's name in the registry, its `frank.tools` source, and its spawn plan.
pub(super) struct Plan {
    name: &'static str,
    command: String,
    args: Vec<String>,
    /// The variables the child runs with, on top of the connection's own: a kernel under a sandbox
    /// wrap gets the wrap's, every other plan none.
    env: BTreeMap<String, String>,
    key: ChildKey,
    lease: Option<KernelLease>,
    call: Option<CallPolicy>,
    tools: BTreeMap<String, String>,
}

/// A bundled piece whose sources are staged and whose spawn is planned, before it connects.
pub(super) struct Prepared {
    stage: Arc<Stage>,
    plan: Plan,
}

/// A bundled piece that connected and is ready to admit. It holds the stage its process runs from.
pub(super) struct Opened {
    pub(super) stage: Arc<Stage>,
    pub(super) ext: Extension,
}

pub struct StartedPieces {
    pub(super) results: Vec<Result<Opened, String>>,
    /// Each granted tool whose piece was skipped only because Bun is not installed, with the line
    /// a call to it answers.
    pub skipped: Vec<(&'static str, &'static str)>,
}

/// The line a `browser_read` call answers when its piece was skipped because Bun is not installed.
const BROWSER_BUN_OFF: &str =
    "browser_read is off: bun is not installed (install it from bun.sh)";

/// Starts the bundled pieces a session needs before its first turn: the TypeScript host, the
/// browser piece, and a kernel whose own tools a grant reaches (that session can use the kernel
/// without ever calling `eval`, so its tools must be in the list from the first turn). Kernels
/// reached only through `eval` start on their first `eval` call, from `Registry::run_kernel_cell`.
impl StartedPieces {
    pub async fn start(settings: &Settings, env: &RegistryEnv<'_>) -> StartedPieces {
        let ext = settings.get::<ExtensionsSettings>();
        let eval = settings.get::<EvalSettings>();
        let ts = ext.ts && !ts_roots(ext, env).is_empty();
        let enabled = [
            (ts, Bundled::TsHost),
            (
                eval.python && own_tools_reached(Bundled::PyEval, settings, env.grants),
                Bundled::PyEval,
            ),
            (
                eval.js && own_tools_reached(Bundled::JsEval, settings, env.grants),
                Bundled::JsEval,
            ),
            (settings.get::<BrowserSettings>().enabled, Bundled::Browser),
        ];
        let connect = Arc::new(ConnectEnv::new(env, settings));
        let mut skipped = Vec::new();
        let mut run = Vec::new();
        for (on, piece) in enabled {
            if !on || !wanted(piece, settings, env.grants) {
                continue;
            }
            if silent_without_bun(piece, settings, env) {
                if let Bundled::Browser = piece {
                    skipped.push((frank_browser::protocol::READ_TOOL, BROWSER_BUN_OFF));
                }
                continue;
            }
            run.push(piece);
        }
        let pending = run
            .into_iter()
            .map(|piece| {
                let connect = Arc::clone(&connect);
                async move {
                    // A kernel plans through kernel_plan, whose settings come from the eval group;
                    // the host and the browser piece plan from the full settings.
                    let prepared = match piece {
                        Bundled::PyEval | Bundled::JsEval => prepare_kernel(piece, eval, &connect),
                        _ => prepare_piece(piece, settings, env),
                    };
                    match prepared {
                        Ok(prepared) => connect_prepared(prepared, &connect).await,
                        Err(warning) => Err(warning),
                    }
                }
            });
        StartedPieces {
            results: join_all(pending).await,
            skipped,
        }
    }

    pub fn warnings(&self) -> impl Iterator<Item = &str> {
        self.results
            .iter()
            .filter_map(|result| result.as_ref().err().map(String::as_str))
    }
}

/// Whether a piece is skipped without a word at start because Bun is not installed. The browser
/// piece is skipped on that alone, so its `browser_read` is not offered; a call to that name answers
/// the line `StartedPieces::skipped` records. The TypeScript host is skipped only when no extension
/// root has files, since a project that has extensions asked for the host and is told.
fn silent_without_bun(piece: Bundled, settings: &Settings, env: &RegistryEnv<'_>) -> bool {
    let ext = settings.get::<ExtensionsSettings>();
    if runtime_found(&ext.bun) {
        return false;
    }
    match piece {
        Bundled::Browser => true,
        Bundled::TsHost => !ts_roots(ext, env)
            .iter()
            .any(|dir| std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some())),
        Bundled::PyEval | Bundled::JsEval => false,
    }
}

/// Stages the sources and plans the spawn of one bundled kernel. The eval settings are the
/// registry's open-time snapshot, and the connect env carries the session a kernel child is keyed
/// to. The error is the warning it gives, and the run continues without the kernel.
pub(super) fn prepare_kernel(
    piece: Bundled,
    eval: &EvalSettings,
    connect: &ConnectEnv,
) -> Result<Prepared, String> {
    let name = piece.name();
    let stage = stage().map_err(|error| format!("Extension {name} failed: {error}"))?;
    let plan = kernel_plan(piece, &stage.root, eval, connect)
        .and_then(|plan| sandboxed(plan, connect.kernel_wrap.as_ref()))
        .map_err(|error| format!("Extension {name} failed: {error}"))?;
    check_plan_tools(&plan, connect.mcp.max_tool_name_length)?;
    Ok(Prepared { stage, plan })
}

/// Runs a kernel's plan under its sandbox wrap: the wrap's first entry becomes the command, and its
/// other entries come before the kernel's own command and arguments. The kernel's command is made
/// absolute first, because the wrapper starts it and a bare name is no longer looked up. Without a
/// wrap the plan is returned unchanged.
fn sandboxed(plan: Plan, wrap: Option<&Result<KernelWrap, String>>) -> Result<Plan, String> {
    let Some(wrap) = wrap else {
        return Ok(plan);
    };
    let wrap = wrap.as_ref().map_err(|error| format!("the sandbox could not be built: {error}"))?;
    let Some((program, prefix)) = wrap.prefix.split_first() else {
        return Err("the sandbox launch prefix is empty".to_owned());
    };
    let mut args = prefix.to_vec();
    args.push(absolute_program(&plan.command)?);
    args.extend(plan.args);
    Ok(Plan {
        command: program.clone(),
        args,
        env: wrap.env.clone(),
        ..plan
    })
}

/// A kernel's command as an absolute path. A path is made absolute from the process directory, as
/// `runtime_found` reads it; a bare name is looked up on PATH.
fn absolute_program(command: &str) -> Result<String, String> {
    let path = if Path::new(command).components().count() > 1 {
        std::path::absolute(command).map_err(|error| format!("{command}: {error}"))?
    } else {
        find_on_path(command).ok_or_else(|| format!("{command} not found on PATH"))?
    };
    Ok(path.to_string_lossy().into_owned())
}

/// The tool names of one plan must all pass the frank tool-name check.
fn check_plan_tools(plan: &Plan, max_len: usize) -> Result<(), String> {
    let name = plan.name;
    if let Some(part) = plan
        .tools
        .iter()
        // The wildcard pair names no tool, so it is not checked.
        .filter(|(tool, agent)| !(tool.as_str() == WILDCARD && agent.as_str() == WILDCARD))
        .flat_map(|(tool, agent)| [tool.as_str(), agent.as_str()])
        .find(|part| !frank_mcp::mcp::config::is_tool_name(part, max_len))
    {
        return Err(format!(
            "Extension {name} failed: frank tool name {part:?} must be 1 to {max_len} ASCII letters, digits, _ or -"
        ));
    }
    Ok(())
}

pub(super) async fn connect_prepared(
    prepared: Prepared,
    connect: &ConnectEnv,
) -> Result<Opened, String> {
    let Prepared { stage, plan } = prepared;
    let Plan {
        name,
        command,
        args,
        mut env,
        key,
        lease,
        call,
        tools,
    } = plan;
    let row = FrankRow {
        scope: ExtScope::Session,
        tools,
        hook_timeout_ms: None,
        on_error: OnFailure::Block,
        on_timeout: OnFailure::Pass,
        host_tools: true,
        cli: None,
    };
    let timeout_secs = call.and_then(|policy| policy.timeout).map(|l| l.as_secs_f64());
    if matches!(key, ChildKey::Kernel(_))
        && let Some(socket) = connect.daemon_socket.as_deref()
    {
        env.insert(
            frank_config::app::DAEMON_SOCKET_ENV.to_owned(),
            socket.to_string_lossy().into_owned(),
        );
    }
    // Only an eval kernel runs the model's code; the host and the browser piece keep every variable.
    let env_remove = match key {
        ChildKey::Kernel(_) => {
            let mut names = frank_settings::daemon::env_names_to_clear(
                &lock(&connect.withhold_env),
                std::env::vars_os().map(|(name, _)| name),
            );
            if !connect.agent_dir_env.is_empty() {
                names.push(connect.agent_dir_env.clone().into());
            }
            names
        }
        _ => Vec::new(),
    };
    if matches!(key, ChildKey::Kernel(_)) {
        // The build shims lead the PATH the kernel gets: the one its plan or sandbox set, else Frank's own
        // unless `bash.withholdEnv` removes it.
        let path = match env.get("PATH") {
            Some(path) => Some(path.clone()),
            None if env_remove.iter().any(|name| name == "PATH") => None,
            None => std::env::var_os("PATH").map(|path| path.to_string_lossy().into_owned()),
        };
        let dir = frank_fs::path_utils::expand_tilde(&lock(&connect.build_shims))
            .map_err(|error| format!("Extension {name} failed: bash.buildShims {error}"))?;
        env.extend(frank_settings::bash::build_shim_env(&dir, path.as_deref()));
    }
    let cfg = McpServerConfig {
        enabled: true,
        timeout_secs,
        exposure: McpExposure::Hidden,
        tool_exposure: Vec::new(),
        description: None,
        transport: McpTransport::Stdio {
            command,
            args,
            env,
            cwd: None,
        },
        frank: Some(row.clone()),
        oauth: None,
        editor: false,
    };
    let (file, http) = location(&cfg);
    let cancel = CancellationToken::new();
    let mut connecting = pin!(McpClient::connect_keyed(
        key,
        name,
        &cfg,
        &connect.mcp,
        &connect.children,
        &connect.supervisor,
        &connect.cwd,
        &connect.root_session_id,
        None,
        &connect.caps,
        env_remove,
        &cancel,
    ));
    let connected = tokio::select! {
        result = &mut connecting => result,
        () = tokio::time::sleep(Duration::from_secs(connect.mcp.startup_wait_secs)) => {
            cancel.cancel();
            if let Ok(client) = connecting.await {
                client.stop().await;
            }
            Err(format!("did not connect within {}s", connect.mcp.startup_wait_secs))
        }
    };
    let client = Arc::new(connected.map_err(|error| format!("Extension {name} failed: {error}"))?);
    let Some(caps) = client.frank_caps() else {
        return Err(format!("Extension {name} failed: no frank capability"));
    };
    let call = call.unwrap_or_else(|| CallPolicy {
        timeout: client::effective_timeout(&cfg, &connect.mcp),
        wait_after_cancel: None,
    });
    Ok(Opened {
        stage,
        ext: Extension {
            origin: Origin::Piece,
            name: Arc::from(name),
            caps,
            client,
            row,
            file,
            http,
            lease,
            call,
            command_timeout: client::effective_timeout(&cfg, &connect.mcp),
            reported_events: AtomicU64::new(0),
            dropped_events: AtomicU64::new(0),
        },
    })
}

fn bun(command: &str) -> Result<(), String> {
    if runtime_found(command) {
        Ok(())
    } else {
        Err(format!("{command} not found on PATH"))
    }
}

/// A kernel call may run one cell, then gets the escalation window to stop after an interrupt.
fn kernel_policy(eval: &EvalSettings) -> CallPolicy {
    let escalation = Duration::from_millis(eval.interrupt_escalation_ms);
    CallPolicy {
        timeout: Some(Duration::from_secs(eval.cell_timeout_secs) + escalation),
        wait_after_cancel: Some(escalation),
    }
}

/// The TypeScript host's roots that exist: the candidates `ts_root_candidates` names for this run.
fn ts_roots(ext: &ExtensionsSettings, env: &RegistryEnv<'_>) -> Vec<PathBuf> {
    let mut roots = ts_root_candidates(ext, env.agent_dir, env.cwd, env.trusted);
    roots.retain(|dir| dir.is_dir());
    roots
}

/// The directory the bundled sources are written to. Each registry that runs a bundled piece holds
/// it, and it is removed once the last holder lets go.
pub(super) struct Stage {
    pub(super) root: PathBuf,
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The stage the registries of this process share while one of them holds it.
static STAGE: Mutex<Weak<Stage>> = Mutex::new(Weak::new());

/// The live stage, or a new one with the bundled sources written into it. A `test` directory at the
/// top of a piece is not written.
pub(super) fn stage() -> Result<Arc<Stage>, String> {
    let mut live = lock(&STAGE);
    if let Some(stage) = live.upgrade() {
        return Ok(stage);
    }
    let stage = Arc::new(Stage {
        root: create_stage()?,
    });
    write_stage(&stage.root)?;
    *live = Arc::downgrade(&stage);
    Ok(stage)
}

/// Removes the stage dirs that a Frank killed by SIGKILL left in the temp dir. A stage is named for
/// its owner's pid, so a stage whose pid no process holds is dead. A pid reused by a live process
/// keeps its stage, which costs only disk.
fn reap_dead_stages(temp: &Path) {
    let Ok(entries) = std::fs::read_dir(temp) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(stage_owner) else {
            continue;
        };
        if !frank_proc::process_groups::process_exists(pid) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The owner pid in a stage dir name, `frank-ext-stage-<pid>-<suffix>`.
fn stage_owner(name: &str) -> Option<i32> {
    name.strip_prefix("frank-ext-stage-")?
        .split('-')
        .next()?
        .parse()
        .ok()
}

/// A fresh directory that only this user can enter. Its name carries random bytes, so another
/// process cannot guess it.
fn create_stage() -> Result<PathBuf, String> {
    reap_dead_stages(&std::env::temp_dir());
    let suffix = frank_tool_api::spill::random_hex()
        .map_err(|error| format!("staging the extension stage name: {error}"))?;
    let root =
        std::env::temp_dir().join(format!("frank-ext-stage-{}-{suffix}", std::process::id()));
    DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .map_err(|error| format!("staging {}: {error}", root.display()))?;
    Ok(root)
}

/// The asset directories the bundled pieces stage from, each staged under its last path component.
const PIECES: &[&str] = &["ext-ts", "ext/py-eval", "ext/js-eval", "ext/browser"];

/// Copies each bundled source from the assets beside the binary into `root`. The top-level `test/`
/// directory is not staged. Nothing is compiled in, so a piece the install did not copy is the error
/// naming its directory.
pub fn write_stage(root: &Path) -> Result<(), String> {
    let assets = frank_fs::assets::shipped_dir()?;
    for piece in PIECES {
        let piece_dir = assets.join(piece);
        if !piece_dir.is_dir() {
            return Err(format!(
                "extension sources: {} is not a directory",
                piece_dir.display()
            ));
        }
        let dir = piece_dir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("extension sources: {} has no name", piece_dir.display()))?;
        let files = frank_fs::assets::files_under(&piece_dir, Some("test"))?;
        for file in files {
            let relative = file
                .strip_prefix(&piece_dir)
                .map_err(|_| {
                    format!(
                        "extension sources: {} is not under {}",
                        file.display(),
                        piece_dir.display()
                    )
                })?
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let target = root.join(dir).join(&relative);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("staging {}: {error}", target.display()))?;
            }
            let bytes = std::fs::read(&file)
                .map_err(|error| format!("reading {}: {error}", file.display()))?;
            let mut handle = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&target)
                .map_err(|error| format!("staging {}: {error}", target.display()))?;
            handle
                .write_all(&bytes)
                .map_err(|error| format!("staging {}: {error}", target.display()))?;
        }
    }
    Ok(())
}

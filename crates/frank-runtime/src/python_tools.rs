//! The Python tools a user keeps in `<agent folder>/tools`. A file `<name>.py` is a tool when it
//! defines a top-level function `<name>`; they are served as one frank row, `python-tools`, by the
//! bundled `ext/py-tools/runner.py`, which runs in the OS box unless the sandbox is off.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use frank_extensions::extension::{KernelWrap, Registry, python_command};
use frank_mcp::mcp::config::{
    ExtScope, FrankRow, LoadedMcpConfig, McpExposure, McpServerConfig, McpServerEntry,
    McpTransport, OnFailure, Scope,
};
use frank_settings::Settings;
use frank_settings::bash::BashSettings;
use frank_settings::eval::EvalSettings;

/// The folder under the agent directory that holds the Python tools.
const TOOLS_DIR: &str = "tools";
/// The row the tools are served as. A user's own row with this name wins.
const ROW_NAME: &str = "python-tools";
/// The runner, under the shipped assets.
const RUNNER: &str = "ext/py-tools/runner.py";
/// The variable that carries the tool files' names, sizes and mtimes, so a change restarts the row.
const STAMP_VAR: &str = "FRANK_TOOLS_STAMP";

/// The Python tools of `agent_dir` that `registry` offers, for the gate: each runs in the box.
pub(crate) fn offered(registry: &Registry, agent_dir: &Path) -> BTreeSet<String> {
    let served = registry.tools_of(ROW_NAME);
    tool_files(&agent_dir.join(TOOLS_DIR))
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| served.contains(name))
        .collect()
}

/// Adds the `python-tools` row to `loaded` when `<agent_dir>/tools` holds a tool. With no tool, or a
/// user's own row of that name, nothing changes. `boxed` is the row's OS box, the one an eval kernel gets
/// ([`crate::write_scope::kernel_wrap`]): `None` runs it unboxed, and a box that could not be built is reported as an error and adds no row.
pub(crate) fn add_row(
    loaded: &mut LoadedMcpConfig,
    agent_dir: &Path,
    boxed: Option<Result<KernelWrap, String>>,
    settings: &Settings,
    cwd: &Path,
    trusted: bool,
) {
    let dir = agent_dir.join(TOOLS_DIR);
    let files = tool_files(&dir);
    if files.is_empty() || loaded.servers.iter().any(|server| server.name == ROW_NAME) {
        return;
    }
    match launch(&dir, &files, boxed, settings, cwd, trusted) {
        Ok((command, args, env)) => loaded.servers.push(McpServerEntry {
            name: ROW_NAME.to_owned(),
            scope: Scope::Global,
            source: dir,
            override_source: None,
            config: McpServerConfig {
                enabled: true,
                timeout_secs: None,
                exposure: McpExposure::Hidden,
                tool_exposure: Vec::new(),
                description: None,
                transport: McpTransport::Stdio {
                    command,
                    args,
                    env,
                    cwd: None,
                },
                frank: Some(FrankRow {
                    scope: ExtScope::Session,
                    tools: BTreeMap::from([("*".to_owned(), "*".to_owned())]),
                    hook_timeout_ms: None,
                    on_error: OnFailure::Block,
                    on_timeout: OnFailure::Pass,
                    host_tools: true,
                    cli: None,
                }),
                oauth: None,
                editor: false,
            },
        }),
        Err(error) => loaded.errors.push(format!("{ROW_NAME}: {error}")),
    }
}

/// The program, its arguments and its env of the row: the box's launch prefix before the runner's
/// command, with the box's env, or the bare command when the box is off. Names the user's `bash`
/// withholds are removed with `env -u`, since a row has no way to drop an inherited variable.
fn launch(
    dir: &Path,
    files: &[(String, PathBuf)],
    boxed: Option<Result<KernelWrap, String>>,
    settings: &Settings,
    cwd: &Path,
    trusted: bool,
) -> Result<(String, Vec<String>, BTreeMap<String, String>), String> {
    let python = python_command(settings.get::<EvalSettings>(), cwd, trusted)?;
    let runner = frank_fs::assets::shipped_dir()?.join(RUNNER);
    let withheld = frank_settings::daemon::env_names_to_clear(
        &settings.get::<BashSettings>().withhold_env,
        std::env::vars_os().map(|(name, _)| name),
    );
    let mut words = Vec::new();
    if !withheld.is_empty() {
        words.push("/usr/bin/env".to_owned());
        for name in withheld {
            words.push("-u".to_owned());
            words.push(
                name.into_string()
                    .map_err(|name| format!("environment name {name:?} is not UTF-8"))?,
            );
        }
    }
    words.push(python);
    words.push(runner.to_string_lossy().into_owned());
    words.push("--tools-dir".to_owned());
    words.push(dir.to_string_lossy().into_owned());
    let mut env = BTreeMap::from([(STAMP_VAR.to_owned(), stamp(files))]);
    match boxed {
        None => {
            let program = words.remove(0);
            Ok((program, words, env))
        }
        Some(wrap) => {
            let wrap = wrap?;
            let Some((program, prefix)) = wrap.prefix.split_first() else {
                return Err("the sandbox launch prefix is empty".to_owned());
            };
            let mut args = prefix.to_vec();
            args.extend(words);
            env.extend(wrap.env);
            Ok((program.clone(), args, env))
        }
    }
}

/// The tool files' names, sizes and mtimes. An edit to any of them moves it.
fn stamp(files: &[(String, PathBuf)]) -> String {
    files
        .iter()
        .filter_map(|(name, path)| {
            let meta = fs::metadata(path).ok()?;
            let since = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .unwrap_or_default();
            Some(format!(
                "{name}:{}:{}:{}",
                meta.len(),
                since.as_secs(),
                since.subsec_nanos()
            ))
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The `<name>.py` files in `dir` that define a top-level function `<name>`, sorted by name. A file
/// is a tool when one of its lines starts `def <name>(` or `async def <name>(`.
fn tool_files(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.strip_suffix(".py")?.to_owned();
            (is_identifier(&name) && path.is_file() && defines(&path, &name)).then_some((name, path))
        })
        .collect();
    files.sort();
    files
}

/// Whether `name` is a Python identifier made of ASCII letters, digits and `_`.
fn is_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z' | b'A'..=b'Z' | b'_'))
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Whether a line of the file at `path` starts a top-level definition of `name`.
fn defines(path: &Path, name: &str) -> bool {
    let plain = format!("def {name}(");
    let asynchronous = format!("async def {name}(");
    fs::read_to_string(path).is_ok_and(|text| {
        text.lines()
            .any(|line| line.starts_with(&plain) || line.starts_with(&asynchronous))
    })
}

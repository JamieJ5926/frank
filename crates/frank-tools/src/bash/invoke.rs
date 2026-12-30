//! How a `bash` call is read and started: the command, its environment, its directory, the
//! shell that runs it, and the refusals that answer before one starts.

use std::borrow::Cow;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, CallSignals, ToolUpdate};
use frank_types::{JsonObject, Tool};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::config::compiled_interceptor;
use super::job::{start_result, start_text};
use super::{BashTool, NAME, ShellPolicy, service};
use crate::jobs::Jobs;
use frank_fmt::truncate::{ToolLimits, format_size};
use frank_fs::path_utils::resolve_to_cwd;
use frank_machine::host::bash_config::BashConfig;
use frank_machine::host::remote::{self, GuestCall};
use frank_machine::host::shell::{find_on_path, resolve_shell};
use frank_machine::host::{HostBinding, SshHost};
use frank_sandbox::Sandbox;

/// One command as the call named it: the shell that runs it, where, with what environment, and
/// how it is reported. Built once in `run` and handed to the path that executes it.
pub(super) struct ShellCall<'a> {
    pub(super) shell: &'a Path,
    pub(super) cwd: &'a Path,
    pub(super) command: &'a str,
    /// The command as the call wrote it, before the sandbox and `cat` rewrites: the key a restart
    /// matches a cut call by.
    pub(super) raw_command: &'a str,
    pub(super) env: &'a [(String, String)],
    pub(super) unset: &'a [String],
    pub(super) timeout: Option<f64>,
    pub(super) suppress: bool,
    /// The sandbox this call runs with, from `Sandbox::for_call`.
    pub(super) sandbox: &'a Sandbox,
    /// Whether the command runs under a pseudo-terminal.
    pub(super) pty: bool,
    /// Whether `timeout` is `bash.defaultTimeoutSecs`, because the call gave none.
    pub(super) timeout_is_default: bool,
}

impl BashTool {
    /// The arguments are the separate inputs of one tool build, and a struct for them would only
    /// move the list; the same precedent as `Setup::definitions`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        host: &HostBinding,
        limits: ToolLimits,
        config: &BashConfig,
        scratch_dir: &Path,
        jobs: Arc<Jobs>,
        async_threshold_secs: f64,
        jobs_active: bool,
        lane_without_yield: bool,
        shell: Option<Rc<ShellPolicy>>,
        sandbox: &Sandbox,
    ) -> Self {
        Self {
            definition: definition(limits, jobs_active, sandbox.can_release()),
            host: host.clone(),
            limits,
            config: config.clone(),
            scratch_dir: scratch_dir.to_path_buf(),
            jobs,
            async_threshold_secs,
            jobs_active,
            lane_without_yield,
            shell,
            interceptor: config
                .interceptor_patterns
                .iter()
                .filter_map(|(tool, pattern)| compiled_interceptor(pattern).ok().map(|re| (tool.clone(), (*re).clone())))
                .collect(),
            sandbox: sandbox.clone(),
        }
    }

    async fn run(
        &self,
        call_id: &str,
        args: &JsonObject,
        signals: CallSignals<'_>,
        on_update: ToolUpdate<'_>,
    ) -> Result<AgentToolResult> {
        let cancel = signals.cancel;
        let args: BashArgs = serde_json::from_value(Value::Object(args.clone()))
            .context("invalid bash arguments")?;
        let sandbox = self.sandbox.for_call(call_id);
        if let Some((tool, _)) = self
            .interceptor
            .iter()
            .find(|(_, pattern)| pattern.is_match(&args.command))
        {
            bail!("Blocked: use the {tool} tool instead of bash");
        }
        let cwd = args.cwd.as_deref().or_else(|| {
            (!self.config.remote.cwd.is_empty()).then_some(self.config.remote.cwd.as_str())
        });
        let remote_spec = cwd.and_then(remote::RemoteSpec::parse);
        let remote = remote_spec.is_some() || !self.host.is_local();
        // The directory this call starts in on this machine, for the guard's reading of `git init` and
        // `git clone`. A remote call has none here. A path that does not resolve has none either, and
        // `resolve_cwd` below reports that error. A `GIT_*` variable the call names, or one the shell
        // inherits, can point git at another repository, so the guard then reads no directory and refuses both.
        let refuse_cwd = match args.cwd.as_deref() {
            _ if remote || self.git_env_set(args.env.as_ref()) => None,
            None => Some(self.host.cwd().to_path_buf()),
            Some(requested) => resolve_to_cwd(requested, self.host.cwd()).ok(),
        };
        if let Some(message) = self
            .shell
            .as_ref()
            .and_then(|policy| policy.refuse.as_ref())
            .and_then(|refuse| refuse(&args.command, refuse_cwd.as_deref()))
        {
            bail!("{message}");
        }
        let mut env = env_pairs(args.env.as_ref())?;
        // A command that a `pretty.commands` row matches prints its pretty form into the tool card. The
        // pairs feed every spawn below (plain, job, service, pty and ssh), so one push covers them all.
        if self.config.pretty_tool_cards
            && self
                .config
                .pretty_matches
                .iter()
                .any(|text| args.command.contains(text.as_str()))
            && !env.iter().any(|(name, _)| name == "FRANK_PRETTY")
        {
            env.push(("FRANK_PRETTY".to_owned(), "1".to_owned()));
        }
        let suppress = args.suppress_output.unwrap_or(self.config.suppress_output);
        let command = sandbox
            .rewrite_ps(&args.command)
            .unwrap_or_else(|| args.command.clone());
        let timeout = self.resolve_timeout(args.timeout)?;
        if args.pty == Some(true) && (args.r#async == Some(true) || remote) {
            bail!("pty cannot be combined with async or a remote host");
        }
        if remote && args.r#async == Some(true) {
            bail!("async cannot be combined with a remote host");
        }
        if let Some(spec) = &remote_spec {
            let guest = SshHost::new(
                &spec.destination(),
                Path::new(spec.path()),
                &self.config.remote,
            )?;
            return self
                .run_remote(
                    GuestCall {
                        guest: &guest,
                        cwd: Path::new(spec.path()),
                        command: &args.command,
                        env: &env,
                        timeout,
                        suppress,
                    },
                    cancel,
                )
                .await;
        }
        if !self.host.is_local() {
            return self
                .run_remote(
                    GuestCall {
                        guest: self.host.host(),
                        cwd: self.host.cwd(),
                        command: &args.command,
                        env: &env,
                        timeout,
                        suppress,
                    },
                    cancel,
                )
                .await;
        }
        // A guest gets the call's pairs alone, since the policy names paths on this machine; every
        // local path gets the lane's environment too.
        let env = self.shell_env(env);
        let unset = &self.unset();
        let cwd = self.resolve_cwd(args.cwd.as_deref()).await?;
        self.refuse_unsupported_program(&sandbox, &cwd, &command)?;
        let command = self.rewrite_cat(command, &env, unset, &cwd);
        let started = Instant::now();

        let shell = resolve_shell(&self.config.shell, |path| path.exists(), find_on_path)?;
        let service_name = args
            .name
            .as_deref()
            .map(service::name_of)
            .transpose()?
            .flatten();
        if args.ready.is_some() && service_name.is_none() {
            bail!("ready needs name: a plain command has nothing to wait for");
        }
        if let Some(name) = service_name {
            if args.r#async == Some(true) {
                bail!("a named service cannot be started with async");
            }
            if args.timeout.is_some() {
                bail!("a named service takes ready.timeout, not timeout");
            }
            if args.pty == Some(true) {
                bail!("a named service reads its command's piped output; pty is not supported");
            }
            let call = ShellCall {
                shell: &shell,
                cwd: &cwd,
                command: &command,
                raw_command: &args.command,
                env: &env,
                unset,
                timeout: None,
                suppress,
                sandbox: &sandbox,
                pty: false,
                timeout_is_default: false,
            };
            let ready = service::ready_spec(args.ready, &self.config)?;
            return self.run_service(&call, name, ready, started, cancel).await;
        }
        if args.r#async == Some(true) {
            if !self.jobs_active {
                bail!("the jobs tool is not active in this run");
            }
            let call = ShellCall {
                shell: &shell,
                cwd: &cwd,
                command: &command,
                raw_command: &args.command,
                env: &env,
                unset,
                timeout,
                suppress,
                sandbox: &sandbox,
                pty: false,
                timeout_is_default: args.timeout.is_none() && timeout.is_some(),
            };
            let id = self.start_job(&call, None, cancel).await?;
            return Ok(start_result(
                start_text(&id, &command, self.lane_without_yield),
                &id,
            ));
        }
        let call = ShellCall {
            shell: &shell,
            cwd: &cwd,
            command: &command,
            raw_command: &args.command,
            env: &env,
            unset,
            timeout,
            suppress,
            sandbox: &sandbox,
            pty: args.pty == Some(true),
            timeout_is_default: args.timeout.is_none() && timeout.is_some(),
        };
        self.run_within_threshold(&call, started, signals, on_update)
            .await
    }

    /// Every local shell (plain, job, service or pty) gets the call's pairs, then the lane's,
    /// then the daemon socket pair, then the sandbox's pairs, which win. The build shims come last.
    fn shell_env(&self, call: Vec<(String, String)>) -> Vec<(String, String)> {
        let mut env = call;
        let lane: Vec<(String, String)> = self.shell.as_ref().map_or_else(Vec::new, |policy| {
            let transcript = policy.transcript.get().map(|path| {
                (
                    "LAND_TRANSCRIPT".to_owned(),
                    path.to_string_lossy().into_owned(),
                )
            });
            policy.env.iter().cloned().chain(transcript).collect()
        });
        for (key, value) in lane
            .into_iter()
            .chain(self.config.daemon_env.iter().cloned())
            .chain(self.sandbox.env().iter().cloned())
        {
            set_env(&mut env, key, value);
        }
        // The call's own pairs are kept, the agent-directory name included: a call that names a
        // scratch agent dir must not silently reach the live daemon. The inherited name is
        // still removed by `unset()` before the pairs are applied.
        let withheld = self.unset();
        // BSD grep -r blocks on a FIFO with no writer: skip devices unless GREP_OPTIONS is set.
        if cfg!(target_os = "macos")
            && !env.iter().any(|(name, _)| name == "GREP_OPTIONS")
            && !withheld.iter().any(|name| name == "GREP_OPTIONS")
            && std::env::var_os("GREP_OPTIONS").is_none()
        {
            set_env(
                &mut env,
                "GREP_OPTIONS".to_owned(),
                "--devices=skip".to_owned(),
            );
        }
        // The build shims lead the PATH the shell is given after every edit above. A PATH the shell is
        // not given (withheld) gets none.
        let path = match env.iter().rev().find(|(name, _)| name == "PATH") {
            Some((_, value)) => Some(value.clone()),
            None if withheld.iter().any(|name| name == "PATH") => None,
            None => std::env::var_os("PATH").map(|path| path.to_string_lossy().into_owned()),
        };
        for (key, value) in
            frank_settings::bash::build_shim_env(&self.config.build_shims, path.as_deref())
        {
            set_env(&mut env, key, value);
        }
        env
    }

    /// The names a local shell must not inherit: the lane's policy names, the agent-directory
    /// env from `app.agentDirEnv` (an earlier issue), then every name in Frank's environment that
    /// `[bash] withholdEnv` matches. A name that is not UTF-8 cannot be passed to `env_remove`
    /// as a `String`, so it is skipped.
    fn unset(&self) -> Vec<String> {
        let mut names = self
            .shell
            .as_ref()
            .map_or_else(Vec::new, |policy| policy.unset.clone());
        if !self.config.agent_dir_env.is_empty() && !names.contains(&self.config.agent_dir_env) {
            names.push(self.config.agent_dir_env.clone());
        }
        let withheld = frank_settings::daemon::env_names_to_clear(
            &self.config.withhold_env,
            std::env::vars_os().map(|(name, _)| name),
        );
        names.extend(withheld.into_iter().filter_map(|name| name.into_string().ok()));
        names
    }

    /// Whether a `GIT_*` variable can point this call's git at another repository: one the call's
    /// `env` names, or one the shell inherits from the daemon. A spawn starts from the daemon's
    /// environment, removes the `unset` names and then sets the lane's pairs (`jobs/run.rs`
    /// `spawn_shell`), so a daemon name the lane's policy sets is replaced and never reaches
    /// the shell. The lane's own `GIT_*` pairs are not counted: the lane sets them itself.
    fn git_env_set(&self, call: Option<&std::collections::BTreeMap<String, String>>) -> bool {
        if call.is_some_and(|env| env.keys().any(|name| name.starts_with("GIT_"))) {
            return true;
        }
        let unset = self.unset();
        let lane_sets = |name: &str| {
            self.shell
                .as_ref()
                .is_some_and(|policy| policy.env.iter().any(|(key, _)| key.as_str() == name))
        };
        std::env::vars_os()
            .filter_map(|(name, _)| name.into_string().ok())
            .any(|name| name.starts_with("GIT_") && !unset.contains(&name) && !lane_sets(&name))
    }

    fn resolve_timeout(&self, secs: Option<f64>) -> Result<Option<f64>> {
        let Some(secs) = secs else {
            let default = self.jobs.config().default_timeout_secs;
            return Ok((default > 0.0).then_some(default));
        };
        if secs == 0.0 {
            return Ok(None);
        }
        if !secs.is_finite() || secs < 0.0 {
            bail!("Invalid timeout: must be a finite number of seconds");
        }
        if secs > self.config.max_timeout_secs {
            bail!(
                "Invalid timeout: maximum is {} seconds",
                self.config.max_timeout_secs
            );
        }
        Ok(Some(secs))
    }

    async fn resolve_cwd(&self, requested: Option<&str>) -> Result<Cow<'_, Path>> {
        let cwd = match requested {
            None => Cow::Borrowed(self.host.cwd()),
            Some(requested) => {
                self.host.check_read(&crate::env::SandboxPolicy(&self.sandbox), requested)?;
                Cow::Owned(resolve_to_cwd(requested, self.host.cwd())?)
            }
        };
        if tokio::fs::metadata(&cwd).await.is_err() {
            bail!(
                "Working directory does not exist: {}\nCannot execute bash commands.",
                cwd.display()
            );
        }
        Ok(cwd)
    }
}

impl AgentTool for BashTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    /// A shell command can write anywhere in the working tree.
    fn is_concurrency_safe(&self, _arguments: &JsonObject) -> bool {
        false
    }

    /// A caller with no steering channel, such as a hook, gets a signal that never fires.
    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            let never = CancellationToken::new();
            let no_note = OnceLock::new();
            let signals = CallSignals {
                cancel,
                steer: &never,
                steer_note: &no_note,
            };
            self.run(call_id, args, signals, on_update).await
        })
    }

    fn execute_with<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        signals: CallSignals<'a>,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(call_id, args, signals, on_update))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BashArgs {
    command: String,
    timeout: Option<f64>,
    cwd: Option<String>,
    #[serde(rename = "async")]
    r#async: Option<bool>,
    /// Variables added to the command's environment, on top of Frank's own.
    env: Option<std::collections::BTreeMap<String, String>>,
    /// Replaces the body with the one-line fold, while the command still runs. Defaults to
    /// `[bash] suppressOutput`.
    suppress_output: Option<bool>,
    /// Runs the command under a pseudo-terminal.
    pty: Option<bool>,
    /// Starts the command as a supervised service under this name, addressed by `proc://<name>`.
    name: Option<String>,
    /// What the service must do before its start reads as ready.
    ready: Option<service::ReadyArgs>,
    /// Read by the gate, not bash: the model sets it when the box stopped the command.
    #[serde(rename = "leaveProject")]
    _leave_project: Option<bool>,
}

fn definition(limits: ToolLimits, jobs_active: bool, can_release: bool) -> Tool {
    let async_sentence = if jobs_active {
        " `&`/`nohup` processes stop when a local command ends; use `async` (survives an abort or the loop's tool deadline) for work that must outlive the call."
    } else {
        ""
    };
    let mut properties = json!({
        "command": { "type": "string" },
        "cwd": {
            "type": "string",
        },
        "timeout": {
            "type": "number",
            "description": "Deadline in seconds; 0 removes it. Not the `timeout` command (absent on macOS).",
        },
        "env": {
            "type": "object",
            "additionalProperties": { "type": "string" },
        },
        "suppressOutput": {
            "type": "boolean",
        },
        "pty": {
            "type": "boolean",
        },
        "name": {
            "type": "string",
            "description": "Supervised service, `proc://<name>`.",
        },
        "ready": {
            "type": "object",
            "description": "For `name`; see `docs://docs/tools.md#bash`.",
            "properties": {
                "log": {
                    "type": "string",
                },
                "port": {
                    "type": "integer",
                    "description": "1-65535",
                },
                "host": {
                    "type": "string",
                },
                "timeout": {
                    "type": "number",
                },
            },
            "additionalProperties": false,
        },
    });
    if jobs_active {
        properties["async"] = json!({
            "type": "boolean",
        });
    }
    if can_release {
        properties["leaveProject"] = json!({
            "type": "boolean",
            "description": "Set true when the command must write outside the project folder, or use the network or a local server, and the box stopped it. The user is asked first; then it runs without the box.",
        });
    }
    Tool {
        name: NAME.as_str().to_owned(),
        description: format!(
            "Run a bash command in the working directory. Output keeps the \
             last {} lines or {}; longer output is saved to a file the result names, so never \
             redirect output to a scratch file. Never `pkill`, `kill` or `jobs` `cancel` work you \
             did not start or the user did not name. Plain `grep` on a named file is fine; search \
             a folder only with the `grep` tool or `git grep` inside a repo, never shell `grep -r` \
             or `rg` on a folder. Never \
             `cat`, `tail`, `head`, \
             `sed -n`/`-i`, `tee`, a shell redirect or a python file write (a shell redirect or `tee` to a \
             file in the temporary folder, e.g. `> /tmp/out.txt`, is allowed); use `git grep -n --untracked` \
             for repo search. `rm -rf` takes literal paths in its own call, never variables \
             or globs. A seat with no tool that writes files returns the text \
             in its reply.{async_sentence}",
            limits.max_lines,
            format_size(limits.max_bytes),
        ),
        parameters: json!({
            "type": "object",
            "properties": properties,
            "required": ["command"],
        }),
    }
}

/// Sets `key` to `value` in `env`, replacing the pair it already has.
fn set_env(env: &mut Vec<(String, String)>, key: String, value: String) {
    match env.iter_mut().find(|(name, _)| *name == key) {
        Some((_, held)) => *held = value,
        None => env.push((key, value)),
    }
}

/// The call's `env` as pairs, refusing a name that is not a shell identifier and a value with a
/// NUL. An unset `env` is no pairs.
fn env_pairs(
    env: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<Vec<(String, String)>> {
    let Some(env) = env else {
        return Ok(Vec::new());
    };
    for (key, value) in env {
        if !is_env_name(key) {
            bail!("invalid env name: {key:?}");
        }
        if value.contains('\0') {
            bail!("env value for {key} contains a NUL byte");
        }
    }
    Ok(env
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect())
}

/// A shell identifier: the one spelling every shell, local or on a guest, accepts in `export`.
fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}


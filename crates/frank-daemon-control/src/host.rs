//! `frank host status|token|add|rm`: the operator surface on this machine, not on a session.
//!
//! `status` reads the one daemon's `Op::Status`, then lists each configured `[machines.<name>]`
//! with its load from one ssh poll per machine, all polled at once. `add` and `rm` edit that table
//! in the global `settings.toml`. `token` prints, mints or rotates the credential a connection on
//! a non-local listener would present. The daemon has no such listener today.
//!
//! Source: dsh `packages/host/webserver/src/index.ts:290-300` for the one-gate rule the token
//! serves. The two verbs follow the shape `frank daemon status` already had. The machine verbs
//! follow herdr's `machine add|status` registry and old Frank's `peer_cmd.rs`.

use frank_settings::build::BuildSettings;
use frank_settings::gate::GateSettings;
use frank_settings::tools::ToolsSettings;
use frank_types::ApprovalMode;
use frank_settings::update::{InstallPolicy, RELOAD_DEFERRED_PREFIX, UpdateSettings};
use frank_settings::{daemon::DaemonSettings, panel::PanelSettings};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime};

use frank_machine::machine::remote;
use frank_runtime::runtime::setup::Setup;
use frank_settings::{
    self,
    lanes::LanesSettings,
    remote::{Added, Machine, MachineError, MachinesSettings, RemoteSettings},
    rpc::RpcSettings,
};
use frank_proc::shell_quote;
use frank_rpc::commands::awake::{Awake, AwakeAction};
use frank_rpc::commands::{checkout::Checkout, entries::Op, status::Status};
use frank_rpc::daemon::{DaemonPaths, TokenFile};
use frank_rpc::forward::{ForwardState, local_socket};
use frank_rpc::lane_client::{CallError, Connector, call_within, call_within_if};
use frank_rpc::peers::PeerLoad;
use frank_rpc::protocol::{AWAKE, DaemonStatus, ErrorCode, ServerMsg};
use frank_fmt::text::first_nonblank_line;
use frank_types::BuildId;
use frank_update::build_cmd::RemotePlan;
use serde::Serialize;
use tokio::task::JoinSet;

use crate::daemon_out;
use crate::daemon_probe;
use crate::daemon_spawn;
use crate::session_ctl;

mod agent_sync;
mod balance_row;
mod config_set;
mod machine_row;
mod machines;
mod peer_text;
mod send_programs;
mod status_json;
mod update_plan;
use agent_sync::{Outgoing, send_agent_folder};
pub use agent_sync::{backup, receive};
pub use config_set::{ConfigPeer, PeerAnswer, PeerFailure, is_shared_key};
use machine_row::machine_row;
use send_programs::{send_programs, send_ready};
use status_json::{BalanceJson, DiskJson, MachineJson, StatusJson};
use update_plan::{
    backup_script, build_args, frank_command, init_source_script, install_script, print_dry_run,
    push_ssh_command, seed_installed_script, seed_script, start_script,
};

/// What `frank host status` and `frank daemon status` print: the pid, the build, the uptime, the
/// socket path, how many sessions the daemon holds, and its soft process limit. With `json`, the
/// same fields as one object.
pub fn write_status(status: &DaemonStatus, json: bool) -> io::Result<()> {
    if json {
        return session_ctl::json_line(status);
    }
    daemon_out::line(format_args!("pid {}", status.pid))
        .and_then(|()| daemon_out::line(format_args!("build {}", status.build)))
        .and_then(|()| daemon_out::line(format_args!("uptime {}s", status.uptime_secs)))
        .and_then(|()| daemon_out::line(format_args!("socket {}", status.socket.display())))
        .and_then(|()| daemon_out::line(format_args!("sessions {}", status.sessions)))
        .and_then(|()| daemon_out::line(format_args!("processes {}", status.process_limit)))
}

/// Print the daemon's status, then one row per configured machine, then one `balance` line per
/// balance machine. Each machine whose forward is up is probed over that forward, and the daemon's
/// answer is printed under its row. Exits 1 when the daemon does not answer, after those rows. With
/// `json`, one object: the daemon's fields (absent when it does not answer), a `machines` array,
/// each machine with its `daemon` text, and the `balance` object.
pub async fn status(trust_override: Option<bool>, json: bool) -> ExitCode {
    let setup = match load_setup(trust_override) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let mut located = match locate(&setup) {
        Ok(located) => located,
        Err(code) => return code,
    };
    located.balance =
        match machines::balance_machines(&setup.global_only.settings, &setup.agent_dir) {
            Ok(balance) => balance,
            Err(error) => {
                eprintln!("frank: balance: {error}");
                return ExitCode::FAILURE;
            }
        };
    let timeout = Duration::from_millis(
        setup
            .global_only
            .settings
            .get::<DaemonSettings>()
            .start_timeout_ms,
    );
    let (daemon, loads, disks) = tokio::join!(
        daemon_probe::probe_within(&located.paths, timeout),
        probe_machines(
            &located.machines,
            located.ssh_timeout,
            located.ssh_connect_timeout_secs,
            located.stderr_cap,
        ),
        probe_disks(
            &located.machines,
            &located.disk_work_dir,
            located.ssh_connect_timeout_secs,
            located.gate_disk_floor_gb,
            located.metadata_max_percent,
            located.ssh_timeout,
            located.stderr_cap,
        ),
    );
    let peers = probe_peers(
        &located.machines,
        daemon.as_ref(),
        located.paths.dir(),
        located.default_model.as_deref(),
        located.call_timeout,
        located.reply_max_bytes,
    )
    .await;
    let here_accounts: Vec<String> = daemon
        .as_ref()
        .map(|status| status.anthropic_accounts.clone())
        .unwrap_or_default();
    let repo_probe = probe_repos(&located, &peers).await;
    let exit = match daemon {
        Some(_) => ExitCode::SUCCESS,
        None => crate::daemon::report_unanswering(&located.paths),
    };
    let local_load = status_json::local_load().await;
    let lanes = match daemon {
        Some(_) => daemon_spawn::running_lanes_by_host(&located.paths).await,
        None => None,
    };
    let rows = balance_row::rows(&setup, &located, &local_load, &loads, lanes.as_ref());
    let written = if json {
        session_ctl::json_line(&StatusJson {
            daemon: daemon.as_ref(),
            machines: std::iter::once(status_json::local_machine(
                &local_load,
                status_json::local_slots(&located),
                daemon.as_ref(),
                &here_accounts,
            ))
            .chain(
                located
                    .machines
                    .iter()
                    .zip(&loads)
                    .zip(&peers)
                    .zip(&disks)
                    .zip(&repo_probe)
                    .map(|((((machine, load), peer), disk), repo)| MachineJson {
                        ssh: &machine.ssh,
                        slots: status_json::effective_machine_lane_cap(
                            &rows,
                            &machine.name,
                            machine.slots,
                        ),
                        build_slots: status_json::build_slots_of(&located.balance, &machine.name),
                        load,
                        daemon: peer.text(),
                        credentials: peer.credentials_text(),
                        approval_mode: peer
                            .approval_mode()
                            .map(|mode| mode.as_str()),
                        anthropic_accounts: peer.anthropic_accounts(),
                        repo: match repo {
                            RepoProbe::Mapped(path) => Some(path.as_str()),
                            _ => None,
                        },
                        disk: DiskJson {
                            disk: disk.as_ref().ok(),
                            error: disk.as_ref().err().map(String::as_str),
                        },
                    }),
            )
            .collect(),
            balance: BalanceJson::new(rows, located.gate_slot_dir.as_deref()),
        })
    } else {
        daemon
            .as_ref()
            .map_or(Ok(()), |status| write_status(status, false))
            .and_then(|()| {
                located
                    .machines
                    .iter()
                    .zip(&loads)
                    .zip(&peers)
                    .zip(&disks)
                    .zip(&repo_probe)
                    .try_for_each(|((((machine, load), peer), disk), repo)| {
                        let (mapped, reason): (Option<&str>, &str) = match repo {
                            RepoProbe::Mapped(path) => (Some(path.as_str()), ""),
                            RepoProbe::Unmapped => (Some(""), ""),
                            RepoProbe::NotProbed(reason) => (None, reason.as_str()),
                        };
                        let forward = forward_text(daemon.as_ref(), &machine.name);
                        let balance = located.balance.iter().find(|row| row.id == machine.name);
                        let slots = status_json::effective_machine_lane_cap(
                            &rows,
                            &machine.name,
                            machine.slots,
                        );
                        daemon_out::line(machine_row(machine, load, &forward, balance, slots))
                            .and_then(|()| daemon_out::line(format_args!("  {}", peer.text())))
                            .and_then(|()| {
                                daemon_out::line(format_args!("  {}", peer.credentials_text()))
                            })
                            .and_then(|()| {
                                peer.diff_lines(
                                    located.approval_mode,
                                    &here_accounts,
                                    mapped,
                                    reason,
                                )
                                .iter()
                                .try_for_each(|line| {
                                    daemon_out::line(format_args!("  {line}"))
                                })
                            })
                            .and_then(|()| disk_lines(disk).iter().try_for_each(daemon_out::line))
                    })
            })
            .and_then(|()| rows.iter().try_for_each(daemon_out::line))
    };
    daemon_out::code(written, exit)
}


/// What one machine's daemon said over its forward: not probed (no forward up), answering with
/// its build, or not answering on the forward's local socket. A `buildOnly` row runs no daemon, so
/// it is never probed and says so.
#[derive(Clone)]
pub enum PeerDaemon {
    NotProbed,
    Answering {
        build: String,
        credential: Credential,
        approval_mode: Option<ApprovalMode>,
        anthropic_accounts: Vec<String>,
        missing_tools: Vec<String>,
    },
    NotAnswering { socket: PathBuf },
    BuildOnly,
}

/// The credential line under the daemon line: the peer's answer when it answered, else why it was
/// not asked.
impl PeerDaemon {
    /// One line per placement-relevant setting that differs from the controller's, plus the
    /// repo-mapping probe line when the cwd names a repository. Empty when nothing differs.
    /// `repo` is `Some(mapped path)`, `Some("")` for unmapped, `None` when not probed.
    fn diff_lines(
        &self,
        here_mode: ApprovalMode,
        here_accounts: &[String],
        repo: Option<&str>,
        repo_reason: &str,
    ) -> Vec<String> {
        let PeerDaemon::Answering {
            approval_mode,
            anthropic_accounts,
            ..
        } = self
        else {
            return Vec::new();
        };
        let mut lines = Vec::new();
        match approval_mode {
            Some(mode) if *mode != here_mode => lines.push(format!(
                "approvalMode peer {}, here {}; placed lanes from here run {}",
                mode.as_str(),
                here_mode.as_str(),
                here_mode.as_str()
            )),
            None => lines.push(format!(
                "approvalMode peer unknown (older daemon), here {}; placed lanes from here run {}",
                here_mode.as_str(),
                here_mode.as_str()
            )),
            _ => {}
        }
        if anthropic_accounts.as_slice() != here_accounts {
            let missing: Vec<&str> = here_accounts
                .iter()
                .filter(|label| !anthropic_accounts.contains(label))
                .map(String::as_str)
                .collect();
            lines.push(format!(
                "anthropic accounts peer [{}]; here [{}]; missing on peer: {}",
                anthropic_accounts.join(", "),
                here_accounts.join(", "),
                if missing.is_empty() {
                    "none".to_owned()
                } else {
                    missing.join(", ")
                }
            ));
        }
        match repo {
            Some("") => lines.push(
                "repo NOT mapped on peer for this cwd's origin; placed lanes from here are refused repo_unmapped"
                    .to_owned(),
            ),
            Some(mapped) => lines.push(format!("repo mapped on peer: {mapped}")),
            None if !repo_reason.is_empty() => {
                lines.push(format!("repo not probed: {repo_reason}"))
            }
            None => {}
        }
        lines
    }

    fn approval_mode(&self) -> Option<ApprovalMode> {
        match self {
            Self::Answering { approval_mode, .. } => *approval_mode,
            _ => None,
        }
    }

    fn anthropic_accounts(&self) -> &[String] {
        match self {
            Self::Answering {
                anthropic_accounts,
                ..
            } => anthropic_accounts,
            _ => &[],
        }
    }

    fn credentials_text(&self) -> String {
        match self {
            Self::NotProbed => "credentials not probed: no forward up".to_owned(),
            Self::BuildOnly => "credentials not probed: build-only, no daemon".to_owned(),
            Self::NotAnswering { .. } => "credentials not probed: daemon not answering".to_owned(),
            Self::Answering { credential, .. } => credential.text(),
        }
    }
}

/// Whether the peer resolves a credential for the local default model. The check is `Op::Checkout`
/// with that model and no repository, so the peer reads the credential before it looks up a repository.
#[derive(Clone)]
pub enum Credential {
    Resolved { model: String },
    Broken { line: String },
    NotProbed { reason: String },
}

impl Credential {
    pub fn text(&self) -> String {
        match self {
            Self::Resolved { model } => format!("credentials ok (default model): {model}"),
            Self::Broken { line } => format!("credentials BROKEN: {line}"),
            Self::NotProbed { reason } => format!("credentials not probed: {reason}"),
        }
    }
}
/// One `Op::Status` per machine whose forward the daemon reports `Up`, all at once, each over
/// that forward's local socket. The answers come back in `machines` order. The call is one
/// connection: its hello handshake, then the status.
pub async fn probe_peers(
    machines: &[Machine],
    daemon: Option<&DaemonStatus>,
    dir: &Path,
    default_model: Option<&str>,
    timeout: Duration,
    max_reply_bytes: usize,
) -> Vec<PeerDaemon> {
    let sockets: Vec<PathBuf> = machines
        .iter()
        .map(|machine| local_socket(dir, &machine.name))
        .collect();
    let mut probes = JoinSet::new();
    for (index, machine) in machines.iter().enumerate() {
        if machine.build_only {
            continue;
        }
        let up = daemon
            .and_then(|status| status.forwards.iter().find(|row| row.name == machine.name))
            .is_some_and(|row| matches!(row.state, ForwardState::Up { .. }));
        if !up {
            continue;
        }
        let socket = sockets[index].clone();
        let connector = Connector::Peer {
            name: machine.name.clone(),
            socket: socket.clone(),
        };
        let model = default_model.map(str::to_owned);
        probes.spawn_blocking(move || {
            let reply = call_within(&connector, Op::Status(Status {}), timeout, max_reply_bytes);
            let peer = match reply {
                Ok(ServerMsg::DaemonStatus { status, .. }) => PeerDaemon::Answering {
                    build: status.build,
                    approval_mode: status.approval_mode,
                    anthropic_accounts: status.anthropic_accounts.clone(),
                    credential: credential(&connector, model.as_deref(), timeout, max_reply_bytes),
                    missing_tools: status.missing_tools,
                },
                _ => PeerDaemon::NotAnswering { socket },
            };
            (index, peer)
        });
    }
    let mut peers: Vec<PeerDaemon> = machines
        .iter()
        .map(|machine| if machine.build_only { PeerDaemon::BuildOnly } else { PeerDaemon::NotProbed })
        .collect();
    while let Some(done) = probes.join_next().await {
        if let Ok((index, peer)) = done {
            peers[index] = peer;
        }
    }
    peers
}

/// The credential check of one answering peer: `Op::Checkout` for `model` with an empty repository.
/// The peer reads the credential before it looks up the repository, so a refusal to read it has no
/// code, and an unmapped empty repository (`RepoUnmapped`) means the credential passed.
fn credential(
    connector: &Connector,
    model: Option<&str>,
    timeout: Duration,
    max_reply_bytes: usize,
) -> Credential {
    let Some(model) = model else {
        return Credential::NotProbed {
            reason: "no defaultModel set".to_owned(),
        };
    };
    let op = Op::Checkout(Checkout {
        repo: String::new(),
        models: vec![model.to_owned()],
    });
    match call_within(connector, op, timeout, max_reply_bytes) {
        Ok(ServerMsg::Checkout { .. })
        | Err(CallError::Refused {
            code: Some(ErrorCode::RepoUnmapped),
            ..
        }) => Credential::Resolved {
            model: model.to_owned(),
        },
        Err(CallError::Refused {
            code: None,
            message,
        }) if message.starts_with("cannot read a credential") => Credential::Broken {
            line: shorten_credential_refusal(&message),
        },
        Err(error) => Credential::NotProbed {
            reason: error.to_string(),
        },
        Ok(_) => Credential::NotProbed {
            reason: "the peer answered the checkout with another message".to_owned(),
        },
    }
}

/// The cause part of a credential refusal, without the model list it repeats. The peer's message is
/// `cannot read a credential for the models <list> its lane walks: <cause>; no provider credential
/// ... could be used on this machine: ...`. The cause is the middle segment; cap it so one status
/// line stays one line a reader can finish.
fn shorten_credential_refusal(message: &str) -> String {
    let line = first_nonblank_line(message).unwrap_or_default();
    let cause = line
        .split_once(" its lane walks: ")
        .map_or(line, |(_, rest)| rest.split(';').next().unwrap_or(rest))
        .trim();
    // A helper's stderr can sit inside the cause segment; status shows only its shape, never its text.
    let cause = match cause.split_once("failed") {
        Some((head, _)) if cause.contains("credential command") => {
            format!("{head}failed (helper output withheld)")
        }
        _ => cause.to_owned(),
    };
    let mut out: String = cause.chars().take(240).collect();
    if cause.chars().count() > 240 {
        out.push('…');
    }
    out
}

/// Whether this cwd's git origin is mapped on a peer: the mapped checkout path, unmapped, or not
/// probed with the reason.
pub enum RepoProbe {
    Mapped(String),
    Unmapped,
    NotProbed(String),
}

/// Probe each answering peer for this cwd's origin repository, when cwd is a git checkout.
async fn probe_repos(located: &Located, peers: &[PeerDaemon]) -> Vec<RepoProbe> {
    let origin = cwd_git_origin().unwrap_or_default();
    if origin.is_empty() {
        return located
            .machines
            .iter()
            .map(|_| RepoProbe::NotProbed("no git origin in this cwd".to_owned()))
            .collect();
    }
    let mut probes = JoinSet::new();
    for (index, machine) in located.machines.iter().enumerate() {
        if !matches!(peers[index], PeerDaemon::Answering { .. }) {
            continue;
        }
        let connector = Connector::Peer {
            name: machine.name.clone(),
            socket: local_socket(located.paths.dir(), &machine.name),
        };
        let origin = origin.clone();
        let timeout = located.call_timeout;
        let max_bytes = located.reply_max_bytes;
        probes.spawn_blocking(move || {
            let op = Op::Checkout(Checkout {
                repo: origin,
                models: Vec::new(),
            });
            let probe = match call_within(&connector, op, timeout, max_bytes) {
                Ok(ServerMsg::Checkout { path, .. }) => {
                    RepoProbe::Mapped(path.display().to_string())
                }
                Err(CallError::Refused {
                    code: Some(ErrorCode::RepoUnmapped),
                    ..
                }) => RepoProbe::Unmapped,
                Err(error) => RepoProbe::NotProbed(error.to_string()),
                Ok(_) => RepoProbe::NotProbed(
                    "the peer answered the checkout with another message".to_owned(),
                ),
            };
            (index, probe)
        });
    }
    let mut out: Vec<RepoProbe> = located
        .machines
        .iter()
        .zip(peers)
        .map(|(machine, peer)| {
            if machine.build_only {
                RepoProbe::NotProbed("build-only, no daemon".to_owned())
            } else if matches!(peer, PeerDaemon::Answering { .. }) {
                RepoProbe::NotProbed("probe did not run".to_owned())
            } else {
                RepoProbe::NotProbed("daemon not answering or no forward up".to_owned())
            }
        })
        .collect();
    while let Some(done) = probes.join_next().await {
        if let Ok((index, probe)) = done {
            out[index] = probe;
        }
    }
    out
}

/// The `origin` remote URL of this process's cwd, or empty when it is not a git checkout.
fn cwd_git_origin() -> Option<String> {
    let out = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!url.is_empty()).then_some(url)
}

/// The state of `name`'s ssh forward as the daemon reports it, or `none` when the daemon is not
/// answering or runs no forward for that machine.
fn forward_text(daemon: Option<&DaemonStatus>, name: &str) -> String {
    daemon
        .and_then(|status| status.forwards.iter().find(|row| row.name == name))
        .map_or_else(|| "none".to_owned(), |row| row.summary(SystemTime::now()))
}

/// Add `machine` to the global settings. The same machine again changes nothing; a different one
/// under the same name is refused.
pub fn add(
    trust_override: Option<bool>,
    name: &str,
    ssh: &str,
    socket: &str,
    slots: u32,
) -> ExitCode {
    let machine = match Machine::new(name, ssh, socket, slots) {
        Ok(machine) => machine,
        Err(error) => return refuse(&error, ExitCode::from(2)),
    };
    let setup = match load_setup(trust_override) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let machines = setup.global_only.settings.get::<MachinesSettings>();
    let line = match machines.plan_add(&machine) {
        Ok(Added::Unchanged) => format!("machine {name} is already configured, unchanged"),
        Ok(Added::Written) => {
            if let Err(error) = frank_settings::save_table_entry(
                &setup.global_file,
                "machines",
                name,
                Some(machine.to_table()),
            ) {
                eprintln!("frank: {error:#}");
                return ExitCode::FAILURE;
            }
            format!("machine {name} added to {}", setup.global_file.display())
        }
        Err(error) => return refuse(&error, ExitCode::FAILURE),
    };
    daemon_out::code(daemon_out::line(line), ExitCode::SUCCESS)
}

/// `frank host update [MACHINE]`: put this build on each configured machine, or on the one named.
/// A peer cannot run this Mac's binary, so it builds the commit this binary was built from: the
/// build-slot ships the detached commit and claims a dist build on that peer under
/// `build.remote.workDir` with this build's sha and version, and `frank` and `frank-daemon` are
/// installed under `update.binDir`. A peer whose daemon answers another build gets the install and then a
/// non-forced `frank daemon reload`: the daemon applies its loaded `update.install` policy (`quiet` defers
/// while work is in flight, `manual` defers every unforced reload) and when allowed execs onto the installed
/// build at its own pid, so the service manager that runs it keeps it, and its lanes are handed over by the
/// exec. A deferred reload leaves the old daemon serving and fails the update with the installed build and the
/// old daemon's build named, without waiting for a new build to answer. With `after_land`, the automatic update
/// `tools/install-verify.sh` sends after a landing, the same policy is read before the install as well: a peer
/// whose daemon answers another build and whose policy holds the reload gets no install, its build stays in its
/// build target and its installed binaries are left alone, and the update fails at once with this build and the
/// old daemon's build named. A typed update installs on a held peer. A peer with no daemon answering gets
/// `frank daemon start`. A daemon that is still starting or reloading is waited for, up to
/// `update.readyWaitSecs`. Each machine runs on its own; the exit code is 1 when any of them fails or defers its
/// reload.
/// A `buildOnly` row runs no daemon and takes no update: naming it refuses, and updating every row
/// skips it. Each peer also gets this machine's agent folder (`agent_sync`): its roles, rules, texts, base
/// playbooks and skills folders, the active profile's folder, the settings keys that pick a role's model, and
/// models.toml without accounts or credential commands. The peer takes a dated backup of its agent folder
/// before the seed, keeps its own machine fields (accounts, credential commands, base URLs) and its other
/// settings, and names what differs from the backup. Its checkout of this repository is then fast-forwarded
/// when that is safe (`tools/checkout-ff.sh`).
pub fn update(
    trust_override: Option<bool>,
    machine: Option<&str>,
    build: &BuildId,
    dry_run: bool,
    after_land: bool,
) -> ExitCode {
    let setup = match load_setup(trust_override) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let settings = &setup.global_only.settings;
    let mut chosen: Vec<Machine> = match machine {
        Some(name) => match machine_named(settings, name) {
            Ok(row) => vec![row],
            Err(error) => {
                eprintln!("frank: {error}");
                return ExitCode::from(2);
            }
        },
        None => settings.get::<MachinesSettings>().list(),
    };
    if chosen.is_empty() {
        eprintln!("frank: no [machines] rows: add one with frank host add");
        return ExitCode::FAILURE;
    }
    // A build-only row runs no daemon: there is nothing to install or reload on it. The refusal is
    // here, where the plan is built, so no ssh or worktree creation runs first.
    if let Some(name) = machine {
        if chosen.iter().any(|row| row.build_only) {
            eprintln!(
                "frank: {name} is build-only ([machines.{name}] buildOnly = true): it runs no daemon, so there is nothing to install or reload; builds reach it through build.remote.machines"
            );
            return ExitCode::from(2);
        }
    } else {
        for row in chosen.iter().filter(|row| row.build_only) {
            eprintln!("frank: {} build-only, no daemon: skipped", row.name);
        }
        chosen.retain(|row| !row.build_only);
        if chosen.is_empty() {
            // Nothing was attempted, so nothing failed: every row being build-only is a no-op, not an error.
            eprintln!("frank: every [machines] row is build-only: nothing to update");
            return ExitCode::SUCCESS;
        }
    }
    if !is_commit_sha(build.sha) || !local_has_commit(build.sha) {
        eprintln!(
            "frank: this build's commit {} is not a clean commit in the repository here: run from the checkout it was built from",
            build.sha
        );
        return ExitCode::FAILURE;
    }
    let plan = UpdatePlan::read(build, settings);
    if plan.build_script.is_empty() {
        eprintln!("frank: update.buildScript is empty: name the build-slot script `frank host update` builds through");
        return ExitCode::FAILURE;
    }
    if plan.install_script.is_empty() {
        eprintln!(
            "frank: update.installScript is empty, so the peers cannot be seeded: set update.installScript to the install script"
        );
        return ExitCode::FAILURE;
    }
    let outgoing = match Outgoing::read(&setup.agent_dir, &setup.global_only) {
        Ok(outgoing) => outgoing,
        Err(error) => {
            eprintln!("frank: agent folder: {error}");
            return ExitCode::FAILURE;
        }
    };
    if dry_run {
        for row in &chosen {
            print_dry_run(row, &plan, &outgoing);
        }
        return ExitCode::SUCCESS;
    }
    // The hold of an automatic update asks each peer's daemon over this machine's forward to it.
    let hold = match after_land.then(|| locate(&setup)).transpose() {
        Ok(hold) => hold,
        Err(code) => return code,
    };
    let mut failed = false;
    for row in &chosen {
        match update_machine(row, &plan, &outgoing, &setup, hold.as_ref()) {
            Ok(line) => {
                if daemon_out::line(line).is_err() {
                    failed = true;
                }
            }
            Err(error) => {
                eprintln!("frank: {}: {error}", row.name);
                failed = true;
            }
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The `[machines]` row named `name`, or what the host commands say of a name with no row.
fn machine_named(settings: &frank_settings::Settings, name: &str) -> Result<Machine, String> {
    settings
        .get::<MachinesSettings>()
        .list()
        .into_iter()
        .find(|row| row.name == name)
        .ok_or_else(|| format!("no [machines] row named {name}"))
}

/// What one `frank host update` installs, read once from this build and the settings.
struct UpdatePlan<'a> {
    sha: &'a str,
    version: &'a str,
    work_dir: String,
    bin_dir: String,
    installed_scripts: Vec<String>,
    install_script: String,
    ready_wait: Duration,
    ready_poll: Duration,
    build_script: &'a str,
    jobs: u32,
    connect_timeout_secs: u64,
}

impl<'a> UpdatePlan<'a> {
    fn read(build: &BuildId, settings: &'a frank_settings::Settings) -> Self {
        let update = settings.get::<UpdateSettings>();
        let remote_build = &settings.get::<BuildSettings>().remote;
        Self {
            sha: build.sha,
            version: build.version,
            work_dir: remote_build.work_dir.clone(),
            // Not home-derived: the peer expands its own `~` (`gate.home` is this machine's).
            bin_dir: update.bin_dir.trim().to_owned(),
            installed_scripts: update.installed_scripts.clone(),
            install_script: update.install_script.clone(),
            ready_wait: Duration::from_secs(update.ready_wait_secs),
            ready_poll: Duration::from_secs(update.ready_poll_secs.max(1)),
            build_script: update.build_script.trim(),
            jobs: remote_build.jobs,
            connect_timeout_secs: settings.get::<RemoteSettings>().connect_timeout_secs,
        }
    }
}

/// The peer's daemon answer and installed `frank --version` line when the peer already runs `plan.sha`: its daemon
/// answers `daemon status` on this build on a socket, and the installed `frank` in the row's bin dir prints this
/// commit from `--version`. `None` when either differs, is unreadable or does not answer: the update builds or sends
/// programs and installs as before.
fn already_running(
    row: &Machine,
    plan: &UpdatePlan<'_>,
) -> Option<((String, String, Option<u64>), String)> {
    let answer = peer_daemon(row, plan).ok().flatten()?;
    if answer.0 != plan.sha || answer.1.is_empty() {
        return None;
    }
    let version = run_remote(row, plan, &frank_command(row, plan, "--version"), None).ok()?;
    let version = version.trim().to_owned();
    let sha = version.rsplit_once('(').and_then(|(_, rest)| rest.strip_suffix(')'))?;
    (sha == plan.sha).then_some((answer, version))
}

/// Update one machine: build the detached commit, install it, back up the peer's agent folder, seed it, send
/// the agent folder, then reload the daemon the peer runs when it answers another build, or start one otherwise.
/// With `after_land` the peer's `update.install` policy is read before the install and a held peer gets none:
/// the peer daemon's binary watcher execs an installed build without a reload request, and only `quiet` with work
/// in flight holds it, so an install would move the daemon past the hold. The old daemon keeps serving and the
/// update fails with both builds named. The reload is not forced, so the policy can still defer it, and that is
/// reported without waiting for a build the daemon did not move onto.
/// A start on a running daemon is a no-op. The backup goes before the seed, which rewrites the peer's files.
/// The agent folder goes before the reload, so the reloaded daemon reads the new files. The daemon is waited
/// for until it answers this build, then the build and socket it runs are read back. The result's first line
/// is the build; each line the peer's agent folder and checkout reports follows, prefixed with the machine's
/// name.
/// A peer whose installed frank and answering daemon both already report this build skips the build or send and the
/// install, so a repeat update only checks the checkout and sends the agent folder.
fn update_machine(
    row: &Machine,
    plan: &UpdatePlan<'_>,
    outgoing: &Outgoing,
    setup: &Setup,
    after_land: Option<&Located>,
) -> Result<String, String> {
    let settings = &setup.global_only.settings;
    // A peer that already runs this build (its installed frank and answering daemon both report plan.sha) needs no
    // build or program send and no install: the build would compile this same commit, and a second install of the
    // same binaries only wakes the binary watcher. The backup, seed, agent folder, checkout and readiness check below
    // still run, so a repeat update changes nothing and says so.
    let already = already_running(row, plan);
    if already.is_none() {
        // The build, or the send of this Mac's installed programs when the peer can take them, comes first: it takes
        // minutes, and a daemon still starting when the update began has finished by the time the daemon is read below.
        if send_ready(row, plan) {
            send_programs(row, plan)?;
        } else {
            ship_and_build(row, plan, settings)?;
        }
    }
    // The peer's checkout fast-forwards to this commit on receive, so it is sent before the peer changes.
    let (source, commit) = push_build_commit(row, plan)?;
    let mut answering = match &already {
        Some((answer, _)) => Some(answer.clone()),
        None => peer_daemon(row, plan)?,
    };
    if answering.is_none() {
        // One retry: a daemon still starting when the update began may answer after `ready_poll`.
        std::thread::sleep(plan.ready_poll);
        answering = peer_daemon(row, plan)?;
    }
    let moving = answering
        .as_ref()
        .filter(|answer| answer.0.as_str() != plan.sha);
    // Only the automatic update after a landing reads the hold before the install: a typed update installs on a held peer.
    let held = match after_land {
        Some(located) if answering.is_some() => reload_hold(row, plan, located)?,
        _ => None,
    };
    if let (Some(reason), Some((running, socket, _))) = (held, moving) {
        return Err(format!(
            "built {} (version {}), not installed; peer daemon on {socket} still runs build {running}; reload deferred: {reason}; run this update again when the policy allows it",
            plan.sha, plan.version
        ));
    }
    // Decide one owner for the move before install. When the peer's watcher is due and unheld, it owns
    // the exec and this update sends no explicit request that could race it. Otherwise this update owns
    // the move and sends one unforced explicit request after the install.
    let policy = moving.as_ref().and_then(|_| peer_watcher_policy(row, plan));
    let typed_hold = policy.and_then(|policy| typed_reload_hold(row, setup, policy.install));
    let watcher_owned = policy.is_some_and(|policy| {
        let due = policy.enabled
            || answering
                .as_ref()
                .and_then(|answer| answer.2)
                .is_some_and(|secs| secs >= policy.min_interval_secs);
        let policy_hold = match after_land {
            Some(_) => held,
            None => typed_hold,
        };
        due && policy_hold.is_none()
    });
    let build = match (&already, held) {
        // The peer already runs this build: nothing was built or installed, and its installed frank names the build.
        (Some((_, version)), _) => version.clone(),
        // The daemon already runs this build: a second install of it would only wake the watcher.
        (None, Some(_)) => run_remote(row, plan, &frank_command(row, plan, "--version"), None)?
            .trim()
            .to_owned(),
        (None, None) => install_built(row, plan)?,
    };
    // The backup is taken before the seed, which rewrites the peer's agent folder, so it holds what the peer had.
    let backup_dir = run_remote(row, plan, &backup_script(row, plan), None)?;
    // `host backup` prints each key it removed, then the folder it made. The removal lines start with
    // `settings.toml: removed `; every other line is the folder, which may hold a newline.
    let (removed, folder): (Vec<&str>, Vec<&str>) = backup_dir
        .lines()
        .partition(|line| line.starts_with("settings.toml: removed "));
    let backup_folder = folder.join("\n");
    // Printed right after the backup that made the removal, so a seed or reload that fails below cannot hide it.
    for line in removed {
        eprintln!("{}: {line}", row.name);
    }
    // The peer's agent directory gets the seed of the peer build and `frank init` runs there, so the
    // shipped seats are in place. `update` refuses an empty update.installScript before any peer is touched.
    // With the build skipped (`already`), the shared holder worktree `<workDir>/wt/update` was not refreshed to this
    // commit and may be gone or hold another build, so the seed reads the installed generation's own assets instead.
    let seed = match &already {
        Some(_) => seed_installed_script(row, plan),
        None => seed_script(row, plan),
    };
    run_remote(row, plan, &seed, None)?;
    let agent = send_agent_folder(row, plan, outgoing, backup_folder.trim(), &source, &commit)?;
    // The reload execs at the daemon's own pid, so the service manager that runs it keeps the daemon,
    // and the exec hands its lanes to the new image. Nothing stops the daemon here. It is not forced:
    // the peer daemon applies its own live `update.install` policy and keeps serving when it defers.
    // A due, unheld watcher owns the move and this update sends no request; an unforced reload claims
    // `reload_waiting` against the watcher when this update gets there first, and answers up to date
    // when the watcher already moved, so either order makes one exec. An install-throttle refusal means
    // another move was just recorded; the readiness wait below decides whether it was this move.
    let explicit_reload = moving.filter(|_| !watcher_owned);
    if let Some((running, socket, _)) = explicit_reload {
        let reload = run_remote(row, plan, &frank_command(row, plan, "daemon reload"), None);
        let deferred = match reload {
            // A daemon started from an install generation compares its own generation's file, so it answers up to
            // date on the old build before it reads its policy. Its watcher makes the move, unless the policy holds
            // the reload now; an automatic update reads that here.
            Ok(output) if up_to_date_on_another(&output, plan.sha) => match after_land {
                Some(located) => reload_hold(row, plan, located)?.map(str::to_owned),
                None => None,
            },
            Ok(_) => None,
            Err(error) => match reload_deferred(&error) {
                Some(reason) => Some(reason.to_owned()),
                None if install_throttled(&error) => None,
                None => return Err(error),
            },
        };
        // The build is installed, but the old daemon still serves and will not answer this build
        // until its policy allows the reload. Report both and do not wait for it.
        if let Some(reason) = deferred {
            return Err(format!(
                "installed build {build} (version {}); peer daemon on {socket} still runs build {running}; reload deferred: {reason}",
                plan.version
            ));
        }
    }
    // Without a reload the start runs whether or not a daemon answers: `frank daemon start` on a running
    // daemon prints `daemon already running <pid>` and exits 0 without a second process, and it starts one
    // that has gone since the probe above.
    if moving.is_none() {
        let output = remote_output(row, plan, &start_script(row, plan), None)?;
        if !output.status.success() {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            // A start that gave up on the startup lock means another launcher holds it and a daemon may be about to
            // answer, so the readiness wait below decides.
            if !text.contains(daemon_spawn::NOT_READY) && !text.contains(daemon_spawn::STARTUP_LOCK_BUSY) {
                return Err(remote_reason(&output));
            }
        }
    }
    // Every path waits here until the daemon answers this build. A daemon that already answers it returns
    // at its first good answer, so a repeat of the build finishes at once.
    let (installed, socket) = await_answering(row, plan)?;
    if installed != plan.sha {
        return Err(format!(
            "daemon answers build {installed}, not {}",
            plan.sha
        ));
    }
    if socket != row.socket.display().to_string() {
        return Err(format!(
            "daemon answers on socket {socket}, not the row's {}",
            row.socket.display()
        ));
    }
    let first = format!(
        "{} runs build {build} (version {}), daemon answering on {socket}",
        row.name, plan.version
    );
    let agent_lines = agent.lines().map(|line| format!("{}: {line}", row.name));
    Ok(std::iter::once(first)
        .chain(agent_lines)
        .collect::<Vec<_>>()
        .join("\n"))
}

/// The peer policy that decides whether its binary watcher owns the move on install.
#[derive(Clone, Copy)]
struct WatcherPolicy {
    enabled: bool,
    min_interval_secs: u64,
    install: InstallPolicy,
}

/// One value in `frank config show`, without its source annotation.
fn config_value<'a>(shown: &'a str, prefix: &str) -> Option<&'a str> {
    shown
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .and_then(|value| value.split_whitespace().next())
}

/// The peer's watcher and install policy before this update changes its agent folder. Missing or
/// unrecognised watcher keys return `None`, leaving the explicit move in place.
fn peer_watcher_policy(row: &Machine, plan: &UpdatePlan<'_>) -> Option<WatcherPolicy> {
    let shown = run_remote(row, plan, &frank_command(row, plan, "config show"), None).ok()?;
    Some(WatcherPolicy {
        install: serde_json::from_value::<InstallPolicy>(
            config_value(&shown, "update.install = ")?.into(),
        )
        .ok()?,
        enabled: config_value(&shown, "reloadBinary = ")?.parse().ok()?,
        min_interval_secs: config_value(&shown, "daemon.reloadMinIntervalSecs = ")?
            .parse()
            .ok()?,
    })
}

/// Why the peer's `update.install` policy holds an unforced reload now, or `None` when it allows one.
/// A failed quiet work-count read counts as work in flight, as the automatic update's hold does.
fn typed_reload_hold(
    row: &Machine,
    setup: &Setup,
    install: InstallPolicy,
) -> Option<&'static str> {
    let in_flight = match install {
        InstallPolicy::Quiet => work_in_flight_from_setup(row, setup).unwrap_or_else(|error| {
            eprintln!("frank: {}: {error}; counted as work in flight", row.name);
            1
        }),
        InstallPolicy::EachLanding | InstallPolicy::Manual => 0,
    };
    install.reload_hold(in_flight)
}

/// Why the peer's `update.install` policy holds a non-forced reload now, or `None` when it allows one. The
/// policy is the `update.install` line of the peer's `frank config show`. The work `quiet` waits for is read
/// only under `quiet`, and a failed read of it counts as work in flight.
fn reload_hold(
    row: &Machine,
    plan: &UpdatePlan<'_>,
    located: &Located,
) -> Result<Option<&'static str>, String> {
    let shown = run_remote(row, plan, &frank_command(row, plan, "config show"), None)?;
    let policy = shown
        .lines()
        .find_map(|line| line.strip_prefix("update.install = "))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|value| serde_json::from_value::<InstallPolicy>(value.into()).ok())
        .ok_or("frank config show on the peer names no update.install policy")?;
    let in_flight = match policy {
        InstallPolicy::Quiet => work_in_flight(row, located).unwrap_or_else(|error| {
            eprintln!("frank: {}: {error}; counted as work in flight", row.name);
            1
        }),
        InstallPolicy::EachLanding | InstallPolicy::Manual => 0,
    };
    Ok(policy.reload_hold(in_flight))
}

/// The peer daemon's turns running or queued plus the running lanes of its own registry: the count its own
/// `quiet` hold reads, as `Op::Awake` answers it. Its lane rows also list the lanes of its own peers, and its
/// session rows leave out a lane another machine placed on it. Asked over this machine's forward, as
/// `probe_peers` asks.
fn work_in_flight(row: &Machine, located: &Located) -> Result<usize, String> {
    work_in_flight_at(
        row,
        local_socket(located.paths.dir(), &row.name),
        located.call_timeout,
        located.reply_max_bytes,
    )
}

/// The same quiet work count for a typed update, which has no automatic-update `Located`.
fn work_in_flight_from_setup(row: &Machine, setup: &Setup) -> Result<usize, String> {
    let settings = &setup.global_only.settings;
    let paths = DaemonPaths::resolve(&settings.get::<DaemonSettings>().dir, &setup.agent_dir)
        .map_err(|error| format!("daemon.dir: {error}"))?;
    work_in_flight_at(
        row,
        local_socket(paths.dir(), &row.name),
        Duration::from_secs(settings.get::<LanesSettings>().call_timeout_secs),
        settings.get::<RpcSettings>().reply_max_bytes,
    )
}

fn work_in_flight_at(
    row: &Machine,
    socket: PathBuf,
    call_timeout: Duration,
    reply_max_bytes: usize,
) -> Result<usize, String> {
    let connector = Connector::Peer {
        name: row.name.clone(),
        socket,
    };
    let op = Op::Awake(Awake {
        action: AwakeAction::Status,
    });
    match call_within_if(&connector, op, call_timeout, reply_max_bytes, AWAKE) {
        Ok(Some(ServerMsg::Awake { state, .. })) => Ok(state.lanes as usize),
        Ok(Some(_)) => {
            Err("the peer answered the count of its work with another message".to_owned())
        }
        Ok(None) => Err("the peer's daemon is too old to answer the count of its work".to_owned()),
        Err(error) => Err(error.to_string()),
    }
}

/// Whether `frank daemon reload` answered that the daemon is up to date on a build other than `sha`, from the
/// line `session_ctl::reload` prints.
fn up_to_date_on_another(output: &str, sha: &str) -> bool {
    output
        .lines()
        .filter_map(|line| line.strip_prefix("already up to date: build "))
        .any(|build| build != sha)
}

/// The reason a non-forced `frank daemon reload` was deferred by the peer's `update.install` policy,
/// from the line the CLI printed; `None` for any other failure, which stays an error.
///
/// An install-throttle refusal is not a deferral: it means a move was just recorded, so the readiness
/// wait below decides whether the daemon reached this build.
fn reload_deferred(error: &str) -> Option<&str> {
    error
        .strip_prefix("frank: ")
        .unwrap_or(error)
        .strip_prefix(RELOAD_DEFERRED_PREFIX)
}

/// Whether the peer refused a non-forced reload because of its install throttle.
fn install_throttled(error: &str) -> bool {
    error.contains("reload refused, still serving: install throttle:")
}

/// The build and socket of the peer's daemon once it answers this build. A daemon that is still
/// starting or reloading answers nothing, an older build or fails over ssh, so each probe that does not
/// answer this build is retried every `plan.ready_poll` until `plan.ready_wait` has passed.
fn await_answering(row: &Machine, plan: &UpdatePlan<'_>) -> Result<(String, String), String> {
    let deadline = Instant::now() + plan.ready_wait;
    loop {
        let last_error = match peer_daemon(row, plan) {
            Ok(Some((build, socket, _))) if build == plan.sha && !socket.is_empty() => {
                return Ok((build, socket));
            }
            Ok(_) => None,
            Err(error) => Some(error),
        };
        if Instant::now() >= deadline {
            let waited = plan.ready_wait.as_secs();
            return Err(match last_error {
                Some(error) => format!(
                    "daemon does not answer build {} after {waited}s: {error}",
                    plan.sha
                ),
                None => format!("daemon does not answer build {} after {waited}s", plan.sha),
            });
        }
        std::thread::sleep(plan.ready_poll);
    }
}

/// Run build-slot from the exact commit being installed, not the sender's working tree.
/// The pinned claim leaves the source and dist binaries on the peer for install and seed.
fn ship_and_build(
    row: &Machine,
    plan: &UpdatePlan<'_>,
    settings: &frank_settings::Settings,
) -> Result<(), String> {
    let frank = std::env::current_exe().map_err(|error| format!("current executable: {error}"))?;
    let nonce = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let worktree = std::env::temp_dir().join(format!("frank-host-update-{}-{nonce}", std::process::id()));
    let added = Command::new("git")
        .args(["worktree", "add", "--detach"])
        .arg(&worktree)
        .arg(plan.sha)
        .output()
        .map_err(|error| format!("git worktree add: {error}"))?;
    if !added.status.success() {
        return Err(format!("git worktree add: {}", String::from_utf8_lossy(&added.stderr).trim()));
    }

    let mut command = Command::new(worktree.join(plan.build_script));
    // A nested update must not inherit a lane's daemon socket or target dir, and the platform is probed
    // for the row. Every other BUILD_REMOTE_* comes from `env_pairs` below, and the machine-wide build
    // environment (`BUILD_SLOT_DIR` and the rest) stays inherited so the claim shares the machine's queue.
    command
        .env_remove("FRANK_LANE_DAEMON_SOCKET")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("BUILD_REMOTE_PLATFORM");
    let remote = RemotePlan::for_machine(settings, &row.name);
    let status = command
        .current_dir(&worktree)
        .args(build_args(plan))
        .envs(remote.env_pairs().into_iter().filter(|(key, _)| *key != "BUILD_REMOTE_PLATFORM"))
        .env("BUILD_REMOTE_PIN", &row.name)
        .env("BUILD_REMOTE_LOCAL_FALLBACK", "0")
        .env("BUILD_PRIORITY", "high")
        .env("FRANK_BUILD_SHA", plan.sha)
        .env("FRANK_VERSION", plan.version)
        .env("FRANK_BIN", frank)
        .env("CARGO_INCREMENTAL", "0")
        .status();
    let removed = Command::new("git")
        .args(["worktree", "remove", "--force"])
        .arg(&worktree)
        .output();
    let status = status.map_err(|error| format!("build failed: {}: {error}", plan.build_script))?;
    if !status.success() {
        return Err(format!("build failed: {} update cargo exited {status}", plan.build_script));
    }
    let removed = removed.map_err(|error| format!("git worktree remove: {error}"))?;
    if !removed.status.success() {
        return Err(format!("git worktree remove: {}", String::from_utf8_lossy(&removed.stderr).trim()));
    }
    Ok(())
}

/// Send the commit this build was made from to the peer's bare repository `<workDir>/host-src.git` as
/// `refs/frank/host-update/<full id>`, over the same ssh options the build-slot snapshot push uses. Returns the
/// repository's absolute path on the peer and that full id, which the receive is given. The peer's receive then
/// fast-forwards its checkout to that commit, so the peer makes no GitHub call. The ref is named by the commit, so two
/// updates of one peer do not replace each other's commit.
fn push_build_commit(row: &Machine, plan: &UpdatePlan<'_>) -> Result<(String, String), String> {
    let commit = full_commit_id(plan.sha)?;
    let source = run_remote(row, plan, &init_source_script(plan), None)?
        .trim()
        .to_owned();
    let pushed = Command::new("git")
        .arg("-c")
        .arg(format!("core.sshCommand={}", push_ssh_command(plan)))
        .args(["push", "-q"])
        .arg(format!("{}:{source}", row.ssh))
        .arg(format!("+{commit}:refs/frank/host-update/{commit}"))
        .output()
        .map_err(|error| format!("git push: {error}"))?;
    if !pushed.status.success() {
        let stderr = String::from_utf8_lossy(&pushed.stderr);
        return Err(format!(
            "git push: {}",
            first_nonblank_line(&stderr).unwrap_or("failed")
        ));
    }
    Ok((source, commit))
}

/// Install every name in `BINARIES` (the set `frank update` installs, `frank-panel` and `frank-chan` included) that `ship_and_build` built under `update.binDir`, and copy the
/// `update.installedScripts` files of the worktree into the install's `tools`. The remote script stages a new
/// generation, flips `<binDir>/.frank-install/current` and repoints the public names through it, as `tools/install.sh`
/// publishes, and never writes through `<binDir>/tools`; a flat peer (no `current`) also gets its old programs and
/// folders copied to `<binDir>/builds/<version>-<sha>/`, a kept build `frank update --rollback` can install, and its real
/// `assets`, `pages` and `tools` folders stay in place; only the `old-frank`
/// subtree of a kept `assets` folder is refreshed, on every update.
/// Returns the build line the installed `frank` prints.
fn install_built(row: &Machine, plan: &UpdatePlan<'_>) -> Result<String, String> {
    let output = run_remote(row, plan, &install_script(row, plan), None)?;
    Ok(output.trim().to_owned())
}

/// The build, socket and uptime seconds of the daemon answering on the peer, or `None` when none
/// answers. An ssh failure (the peer is unreachable) is an error, not an absence.
fn peer_daemon(
    row: &Machine,
    plan: &UpdatePlan<'_>,
) -> Result<Option<(String, String, Option<u64>)>, String> {
    let script = format!("{}; echo \"exit $?\"", frank_command(row, plan, "daemon status"));
    let mut command = remote_command(row, plan, &script);
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("ssh: {error}"))?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.code() == Some(255) {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        return Err(format!(
            "unreachable: {}",
            first_nonblank_line(&stderr).unwrap_or("ssh failed")
        ));
    }
    let exit = text
        .lines()
        .last()
        .and_then(|line| line.strip_prefix("exit "));
    if exit != Some("0") {
        // A daemon that holds the lock but answers no client names its build on stderr, so the build
        // decides reload or start. It names no socket: `await_answering` reads the socket once it answers.
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        return Ok(holder_build(&stderr).map(|build| (build, String::new(), None)));
    }
    let field = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key).map(|value| value.trim().to_owned()))
            .unwrap_or_default()
    };
    let uptime = field("uptime ")
        .strip_suffix('s')
        .and_then(|seconds| seconds.parse::<u64>().ok());
    Ok(Some((field("build "), field("socket "), uptime)))
}

/// The build of the daemon `report_unanswering` names on stderr as running but not answering, `daemon pid N
/// on build B is running but does not answer ...`. A draining daemon names its build too, but it exits by
/// itself and `frank daemon start` waits it out, so it is not returned here.
fn holder_build(stderr: &str) -> Option<String> {
    stderr.lines().find_map(|line| {
        let mut words = line.strip_prefix("daemon pid ")?.split_whitespace();
        words.next()?;
        if (words.next()?, words.next()?) != ("on", "build") {
            return None;
        }
        let build = words.next()?;
        line.contains(" is running but does not answer this client").then(|| build.to_owned())
    })
}

/// Run `script` on the peer through a login shell, with `stdin` for its input, and return its
/// output whatever its exit status. Only a failure to start ssh is an error.
fn remote_output(
    row: &Machine,
    plan: &UpdatePlan<'_>,
    script: &str,
    stdin: Option<Stdio>,
) -> Result<std::process::Output, String> {
    let mut command = remote_command(row, plan, script);
    command.stdin(stdin.unwrap_or_else(Stdio::null));
    command.output().map_err(|error| format!("ssh: {error}"))
}

/// Why a failed remote command failed: the first non-blank line of its stderr, else of its stdout.
fn remote_reason(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    first_nonblank_line(&stderr)
        .or_else(|| first_nonblank_line(&stdout))
        .unwrap_or("remote command failed")
        .to_owned()
}

/// Run `script` on the peer through a login shell, with `stdin` for its input. Returns its stdout;
/// a nonzero exit is an error that carries its reason (see `remote_reason`).
fn run_remote(
    row: &Machine,
    plan: &UpdatePlan<'_>,
    script: &str,
    stdin: Option<Stdio>,
) -> Result<String, String> {
    let output = remote_output(row, plan, script, stdin)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(remote_reason(&output))
}

/// The ssh command that runs `script` under a login shell on the row's machine.
fn remote_command(row: &Machine, plan: &UpdatePlan<'_>, script: &str) -> Command {
    let mut command = Command::new("ssh");
    command
        .args(remote::ssh_args(&row.ssh, plan.connect_timeout_secs))
        .arg(format!("bash -lc {}", shell_quote(script)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// A path under the peer's `work_dir`. A leading `~/` expands on the peer, so the path is written
/// against `$HOME`, and every word is quoted.
fn remote_path(dir: &str, tail: &str) -> String {
    format!("{}/{}", remote_dir(dir), shell_quote(tail))
}

/// A directory on the peer as a shell word: a leading `~` or `~/` expands on the peer, so it is
/// written against `$HOME`, and every other word is quoted.
fn remote_dir(dir: &str) -> String {
    match dir.strip_prefix('~') {
        Some("") => "\"$HOME\"".to_owned(),
        Some(rest) => match rest.strip_prefix('/') {
            Some(rest) => format!("\"$HOME\"/{}", shell_quote(rest)),
            None => shell_quote(dir),
        },
        None => shell_quote(dir),
    }
}

/// A short or full git commit id: hex digits only, at most 40 of them. Anything else (a `-dirty`
/// build, a tag) has no commit to check out.
fn is_commit_sha(sha: &str) -> bool {
    !sha.is_empty() && sha.len() <= 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether this repository (the current directory's) holds `sha` as a commit.
fn local_has_commit(sha: &str) -> bool {
    Command::new("git")
        .args(["cat-file", "-e", &format!("{sha}^{{commit}}")])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The full id of the commit `sha` names in this repository. The build stamp carries the short id, and the peer's
/// ref is named by the full one.
fn full_commit_id(sha: &str) -> Result<String, String> {
    let output = Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", &format!("{sha}^{{commit}}")])
        .stderr(Stdio::null())
        .output()
        .map_err(|error| format!("git rev-parse: {error}"))?;
    if !output.status.success() {
        return Err(format!("git rev-parse: {sha} is not a commit in this repository"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Remove the machine named `name` from the global settings.
pub fn rm(trust_override: Option<bool>, name: &str) -> ExitCode {
    let setup = match load_setup(trust_override) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    if let Err(error) = setup
        .global_only
        .settings
        .get::<MachinesSettings>()
        .plan_remove(name)
    {
        return refuse(&error, ExitCode::FAILURE);
    }
    if let Err(error) = frank_settings::save_table_entry(&setup.global_file, "machines", name, None) {
        eprintln!("frank: {error:#}");
        return ExitCode::FAILURE;
    }
    daemon_out::code(
        daemon_out::line(format_args!(
            "machine {name} removed from {}",
            setup.global_file.display()
        )),
        ExitCode::SUCCESS,
    )
}

/// Print the host token, minting the file when it does not exist yet. `rotate` replaces it first,
/// and a running daemon serves the new value on the next connection. Neither verb needs a daemon
/// to run.
pub fn token(trust_override: Option<bool>, rotate: bool) -> ExitCode {
    let setup = match load_setup(trust_override) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let file = match locate(&setup) {
        Ok(located) => located.token,
        Err(code) => return code,
    };
    let token = if rotate { file.rotate() } else { file.ensure() };
    match token {
        Ok(token) => daemon_out::code(daemon_out::line(token), ExitCode::SUCCESS),
        Err(error) => {
            eprintln!("frank: {error}");
            ExitCode::FAILURE
        }
    }
}

fn refuse(error: &MachineError, code: ExitCode) -> ExitCode {
    eprintln!("frank: {error}");
    code
}

/// One ssh poll per machine, all at once. Each poll kills its ssh at `timeout`, so the whole call
/// is bounded by it. The loads come back in `machines` order.
async fn probe_machines(
    machines: &[Machine],
    timeout: Duration,
    connect_timeout_secs: u64,
    stderr_cap: usize,
) -> Vec<PeerLoad> {
    let mut polls = JoinSet::new();
    for (index, machine) in machines.iter().enumerate() {
        let machine = machine.clone();
        polls.spawn_blocking(move || {
            (
                index,
                poll_one(&machine, timeout, connect_timeout_secs, stderr_cap),
            )
        });
    }
    let mut loads: Vec<Option<PeerLoad>> = vec![None; machines.len()];
    while let Some(done) = polls.join_next().await {
        if let Ok((index, load)) = done {
            loads[index] = Some(load);
        }
    }
    machines
        .iter()
        .zip(loads)
        .map(|(machine, load)| {
            load.unwrap_or_else(|| {
                PeerLoad::unreachable(&machine.name, "poll task failed".to_owned())
            })
        })
        .collect()
}

fn poll_one(
    machine: &Machine,
    timeout: Duration,
    connect_timeout_secs: u64,
    stderr_cap: usize,
) -> PeerLoad {
    let sampled =
        remote::poll(&machine.ssh, timeout, connect_timeout_secs, stderr_cap).and_then(|text| {
            remote::host_info(&text, &mut remote::Prev::default())
                .ok_or_else(|| "unreadable sample".to_owned())
        });
    match sampled {
        Ok(info) => PeerLoad::from_host(&machine.name, &info),
        Err(error) => PeerLoad::unreachable(&machine.name, error),
    }
}

const KIB_PER_GIB: u64 = 1024 * 1024;
const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;

/// What one machine's work volume holds: the free GiB, and on btrfs the unallocated GiB and the
/// metadata fill, with the floor and the metadata ceiling it is judged against.
#[derive(Serialize)]
struct Disk {
    free_gib: u64,
    floor_gb: u64,
    btrfs: Option<BtrfsDisk>,
}

#[derive(Serialize)]
struct BtrfsDisk {
    unallocated_gib: u64,
    metadata_percent: u64,
    metadata_max_percent: u32,
}

/// The Overall unallocated bytes and the Metadata profiles' size and used bytes, from
/// `btrfs filesystem usage -b`.
#[derive(Debug, PartialEq, Eq)]
struct BtrfsUsage {
    unallocated: u64,
    metadata_size: u64,
    metadata_used: u64,
}

/// The read-only probe of one work dir: its `df -Pk`, its filesystem type as `fs <type>`, and on
/// btrfs the usage in bytes. `remote_dir` writes the path so `~` expands on the machine. With no
/// `build.remote.workDir` set, the probe reads the peer's home directory, where its agent
/// directory and lane worktrees live by default.
fn disk_script(work_dir: &str) -> String {
    let dir = if work_dir.trim().is_empty() {
        remote_dir("~")
    } else {
        remote_dir(work_dir)
    };
    format!(
        "df -Pk {dir} || exit 1\n\
         fs=$(stat -f -c %T {dir} 2>/dev/null || stat -f %T {dir} 2>/dev/null || echo unknown)\n\
         echo \"fs $fs\"\n\
         if [ \"$fs\" = btrfs ]; then btrfs filesystem usage -b {dir}; fi"
    )
}

/// One ssh call per machine, all at once, each running the disk probe. The results come back in
/// `machines` order. A call that fails is `Err` with the first line of its stderr.
async fn probe_disks(
    machines: &[Machine],
    work_dir: &str,
    connect_timeout_secs: u64,
    gate_floor_gb: u64,
    metadata_max_percent: u32,
    timeout: Duration,
    stderr_cap: usize,
) -> Vec<Result<Disk, String>> {
    let script = disk_script(work_dir);
    let mut probes = JoinSet::new();
    for (index, machine) in machines.iter().enumerate() {
        let ssh = machine.ssh.clone();
        let script = script.clone();
        let floor_gb = machine.disk_floor_gb.map_or(gate_floor_gb, u64::from);
        let max = machine.metadata_max_percent.unwrap_or(metadata_max_percent);
        probes.spawn_blocking(move || {
            let disk = disk_one(&ssh, &script, timeout, connect_timeout_secs, stderr_cap).and_then(
                |text| {
                    parse_disk(&text, floor_gb, max).ok_or_else(|| "unreadable sample".to_owned())
                },
            );
            (index, disk)
        });
    }
    let mut disks: Vec<Option<Result<Disk, String>>> = machines.iter().map(|_| None).collect();
    while let Some(done) = probes.join_next().await {
        if let Ok((index, disk)) = done {
            disks[index] = Some(disk);
        }
    }
    disks
        .into_iter()
        .map(|disk| disk.unwrap_or_else(|| Err("poll task failed".to_owned())))
        .collect()
}

/// Runs the disk probe on `ssh` and returns its stdout.
fn disk_one(
    ssh: &str,
    script: &str,
    timeout: Duration,
    connect_timeout_secs: u64,
    stderr_cap: usize,
) -> Result<String, String> {
    remote::poll_script(ssh, script, timeout, connect_timeout_secs, stderr_cap)
}

/// The disk facts in one probe's stdout. `None` when the `df` data line or, on btrfs, the usage does
/// not parse.
fn parse_disk(text: &str, floor_gb: u64, metadata_max_percent: u32) -> Option<Disk> {
    let avail_kib: u64 = text
        .lines()
        .nth(1)?
        .split_whitespace()
        .nth(3)?
        .parse()
        .ok()?;
    let btrfs = if text.lines().any(|line| line == "fs btrfs") {
        let usage = parse_btrfs_usage(text)?;
        Some(BtrfsDisk {
            unallocated_gib: usage.unallocated / BYTES_PER_GIB,
            metadata_percent: usage.metadata_used * 100 / usage.metadata_size,
            metadata_max_percent,
        })
    } else {
        None
    };
    Some(Disk {
        free_gib: avail_kib / KIB_PER_GIB,
        floor_gb,
        btrfs,
    })
}

/// The Overall `Device unallocated` line and the `Metadata,<profile>:` lines of a
/// `btrfs filesystem usage -b` report. `None` when the unallocated line or a Metadata line is
/// missing, or the metadata size is 0.
fn parse_btrfs_usage(text: &str) -> Option<BtrfsUsage> {
    let mut unallocated = None;
    let mut metadata: Option<(u64, u64)> = None;
    for line in text.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("Device unallocated:") {
            unallocated = leading_u64(rest);
        } else if line.starts_with("Metadata,") {
            let (size, used) = metadata.unwrap_or((0, 0));
            metadata = Some((
                size + field_u64(line, "Size:")?,
                used + field_u64(line, "Used:")?,
            ));
        }
    }
    let (metadata_size, metadata_used) = metadata.filter(|(size, _)| *size > 0)?;
    Some(BtrfsUsage {
        unallocated: unallocated?,
        metadata_size,
        metadata_used,
    })
}

/// The integer after `key` in `line`, as in `Size:536870912,`.
fn field_u64(line: &str, key: &str) -> Option<u64> {
    leading_u64(line.split_once(key)?.1)
}

/// The unsigned integer at the start of `text`, after its blanks.
fn leading_u64(text: &str) -> Option<u64> {
    text.trim_start()
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// The disk rows under a machine row: the free space and, on btrfs, the unallocated space and the
/// metadata fill, then a line for each floor or ceiling crossed. An unreadable machine gets one line.
fn disk_lines(disk: &Result<Disk, String>) -> Vec<String> {
    let disk = match disk {
        Ok(disk) => disk,
        Err(error) => return vec![format!("  disk unreadable: {error}")],
    };
    let mut lines = vec![match &disk.btrfs {
        Some(btrfs) => format!(
            "  disk free {} GiB, unallocated {} GiB, metadata {}% used",
            disk.free_gib, btrfs.unallocated_gib, btrfs.metadata_percent
        ),
        None => format!("  disk free {} GiB", disk.free_gib),
    }];
    if disk.free_gib < disk.floor_gb {
        lines.push(format!(
            "  disk below floor: free {} GiB < {} GiB",
            disk.free_gib, disk.floor_gb
        ));
    }
    if let Some(btrfs) = &disk.btrfs
        && btrfs.metadata_percent >= u64::from(btrfs.metadata_max_percent)
    {
        lines.push(format!(
            "  metadata above ceiling: {}% > {}%; needs balance",
            btrfs.metadata_percent, btrfs.metadata_max_percent
        ));
    }
    lines
}

/// What the host verbs read from settings: where the daemon lives and the machines.
struct Located {
    paths: DaemonPaths,
    token: TokenFile,
    machines: Vec<Machine>,
    /// Filled by `status` after locating, so `token` never reads balance state.
    balance: Vec<frank_loadbalance::shape::Machine>,
    gate_slot_dir: Option<PathBuf>,
    ssh_timeout: Duration,
    ssh_connect_timeout_secs: u64,
    stderr_cap: usize,
    call_timeout: Duration,
    reply_max_bytes: usize,
    default_model: Option<String>,
    approval_mode: ApprovalMode,
    disk_work_dir: String,
    gate_disk_floor_gb: u64,
    metadata_max_percent: u32,
}

fn load_setup(trust_override: Option<bool>) -> Result<Setup, ExitCode> {
    Setup::load(trust_override).map_err(|error| {
        eprintln!("frank: {error:#}");
        ExitCode::FAILURE
    })
}

/// The daemon directory, the host token file inside it, the configured machines, the gate slot
/// directory, the ssh poll limits and the peer call limits, from `daemon.dir`,
/// `daemon.tokenFile`, `machines`, `gate.slotDir`, `panel.sshTimeoutMs`, `panel.sshStderrBytes`,
/// `lanes.callTimeoutSecs` and `rpc.replyMaxBytes`.
fn locate(setup: &Setup) -> Result<Located, ExitCode> {
    let settings = &setup.global_only.settings;
    let paths = match DaemonPaths::resolve(&settings.get::<DaemonSettings>().dir, &setup.agent_dir)
    {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("frank: daemon.dir: {error}");
            return Err(ExitCode::from(2));
        }
    };
    let token = TokenFile::new(paths.dir(), &settings.get::<DaemonSettings>().token_file);
    let remote_build = &settings.get::<BuildSettings>().remote;
    Ok(Located {
        paths,
        token,
        approval_mode: setup
            .loaded
            .settings
            .get::<ToolsSettings>()
            .approval_mode,
        machines: settings.get::<MachinesSettings>().list(),
        balance: Vec::new(),
        gate_slot_dir: frank_settings::gate::slot_dir(settings, &setup.agent_dir).ok(),
        disk_work_dir: remote_build.work_dir.clone(),
        gate_disk_floor_gb: settings.get::<GateSettings>().disk_floor_gb,
        metadata_max_percent: remote_build.metadata_max_percent,
        ssh_timeout: Duration::from_millis(settings.get::<PanelSettings>().ssh_timeout_ms),
        ssh_connect_timeout_secs: settings.get::<RemoteSettings>().connect_timeout_secs,
        stderr_cap: settings.get::<PanelSettings>().ssh_stderr_bytes,
        call_timeout: Duration::from_secs(settings.get::<LanesSettings>().call_timeout_secs),
        reply_max_bytes: settings.get::<RpcSettings>().reply_max_bytes,
        default_model: setup
            .loaded
            .settings
            .default_model
            .clone()
            .or_else(|| {
            let app = &setup.app.default_model;
            (!app.is_empty()).then(|| app.clone())
        }),
    })
}


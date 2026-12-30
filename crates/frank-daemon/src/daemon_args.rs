use std::path::PathBuf;

use frank_rpc::daemon::{DaemonPaths, Limits, build_id};

use super::{Start, USAGE};

/// Read the arguments. `None` is `--version` or `--help`, which print and ask for nothing to run.
pub(super) fn parse_args(args: &[String]) -> Result<Option<Start>, String> {
    let mut dir: Option<String> = None;
    let mut agent_dir: Option<PathBuf> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut limits = Limits::default();
    let mut gate_slots: Option<u32> = None;
    let mut gate_slot_dir: Option<PathBuf> = None;
    let mut safe = false;
    let mut last_good = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--version" => {
                println!("frank-daemon {} ({})", build_id().version, build_id().sha);
                return Ok(None);
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(None);
            }
            "--dir" => {
                dir = Some(value_of(args, &mut index, "--dir")?);
            }
            "--drain-secs" => {
                limits.drain_secs = value_of(args, &mut index, "--drain-secs")?
                    .parse()
                    .map_err(|error| format!("--drain-secs: {error}"))?;
            }
            "--idle-exit-secs" => {
                limits.idle_exit_secs = value_of(args, &mut index, "--idle-exit-secs")?
                    .parse()
                    .map_err(|error| format!("--idle-exit-secs: {error}"))?;
            }
            "--max-running-turns" => {
                limits.max_running_turns = value_of(args, &mut index, "--max-running-turns")?
                    .parse()
                    .map_err(|error| format!("--max-running-turns: {error}"))?;
            }
            "--max-queued-turns" => {
                limits.max_queued_turns = value_of(args, &mut index, "--max-queued-turns")?
                    .parse()
                    .map_err(|error| format!("--max-queued-turns: {error}"))?;
            }
            "--session-idle-evict-secs" => {
                limits.session_idle_evict_secs =
                    value_of(args, &mut index, "--session-idle-evict-secs")?
                        .parse()
                        .map_err(|error| format!("--session-idle-evict-secs: {error}"))?;
            }
            "--session-retention-days" => {
                limits.session_retention_days =
                    value_of(args, &mut index, "--session-retention-days")?
                        .parse()
                        .map_err(|error| format!("--session-retention-days: {error}"))?;
            }
            "--roots-file" => {
                limits.roots_file = value_of(args, &mut index, "--roots-file")?;
            }
            "--token-file" => {
                limits.token_file = value_of(args, &mut index, "--token-file")?;
            }
            "--log-max-bytes" => {
                limits.log_max_bytes = value_of(args, &mut index, "--log-max-bytes")?
                    .parse()
                    .map_err(|error| format!("--log-max-bytes: {error}"))?;
            }
            "--agent-dir" => {
                agent_dir = Some(value_of(args, &mut index, "--agent-dir")?.into());
            }
            "--cwd" => {
                cwd = Some(value_of(args, &mut index, "--cwd")?.into());
            }
            "--panel-sample-ms" => {
                limits.panel_sample_ms = value_of(args, &mut index, "--panel-sample-ms")?
                    .parse()
                    .map_err(|error| format!("--panel-sample-ms: {error}"))?;
            }
            "--device-poll-ms" => {
                limits.devices.poll_ms = value_of(args, &mut index, "--device-poll-ms")?
                    .parse()
                    .map_err(|error| format!("--device-poll-ms: {error}"))?;
            }
            "--process-poll-secs" => {
                limits.devices.process_poll_secs =
                    value_of(args, &mut index, "--process-poll-secs")?
                        .parse()
                        .map_err(|error| format!("--process-poll-secs: {error}"))?;
            }
            "--devices" => {
                limits.devices.hosts.extend(
                    value_of(args, &mut index, "--devices")?
                        .split(',')
                        .map(str::trim)
                        .filter(|host| !host.is_empty())
                        .map(str::to_owned),
                );
            }
            "--ssh-timeout-ms" => {
                limits.devices.ssh_timeout_ms = value_of(args, &mut index, "--ssh-timeout-ms")?
                    .parse()
                    .map_err(|error| format!("--ssh-timeout-ms: {error}"))?;
            }
            "--ssh-connect-timeout-secs" => {
                limits.devices.ssh_connect_timeout_secs =
                    value_of(args, &mut index, "--ssh-connect-timeout-secs")?
                        .parse()
                        .map_err(|error| format!("--ssh-connect-timeout-secs: {error}"))?;
            }
            "--ssh-stderr-bytes" => {
                limits.devices.ssh_stderr_bytes = value_of(args, &mut index, "--ssh-stderr-bytes")?
                    .parse()
                    .map_err(|error| format!("--ssh-stderr-bytes: {error}"))?;
            }
            "--nvidia-smi" => {
                limits.devices.nvidia_smi = value_of(args, &mut index, "--nvidia-smi")?;
            }
            "--machine-name" => {
                limits.devices.machine_name = value_of(args, &mut index, "--machine-name")?;
            }
            "--gate-slots" => {
                let slots = value_of(args, &mut index, "--gate-slots")?
                    .parse()
                    .map_err(|error| format!("--gate-slots: {error}"))?;
                gate_slots = Some(slots);
            }
            "--gate-slot-dir" => {
                gate_slot_dir = Some(value_of(args, &mut index, "--gate-slot-dir")?.into());
            }
            "--safe" => safe = true,
            "--last-good" => last_good = true,
            other => return Err(format!("unexpected argument {other}\n{USAGE}")),
        }
        index += 1;
    }
    if last_good && !safe {
        return Err("--last-good needs --safe".into());
    }
    match (gate_slots, gate_slot_dir) {
        (Some(slots), Some(slot_dir)) => {
            limits.devices.gate = Some(frank_rpc::daemon::GateConfig { slots, slot_dir });
        }
        (None, None) => {}
        _ => {
            return Err(format!(
                "--gate-slots and --gate-slot-dir go together\n{USAGE}"
            ));
        }
    }
    let Some(dir) = dir else {
        return Err(USAGE.to_string());
    };
    let (Some(agent_dir), Some(cwd)) = (agent_dir, cwd) else {
        return Err(USAGE.to_string());
    };
    Ok(Some(Start {
        paths: DaemonPaths::new(dir.into()),
        limits,
        agent_dir,
        cwd,
        floor: safe.then_some(last_good),
    }))
}

pub(super) fn value_of(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))
}

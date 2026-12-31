//! The daemon limits and the argv the daemon is spawned with are built from the settings.

use frank_rpc::daemon::{DeviceConfig, GateConfig, Limits};
use frank_settings::daemon::{DaemonSettings, is_lane_scoped, is_scratch};
use frank_settings::{Settings, devices, gate, panel, remote};
use std::ffi::{OsStr, OsString};
use std::path::Path;

/// The idle-exit seconds a daemon at `agent_dir` runs with: the one definition the spawner's argv
/// and the CLI's limits both read. A scratch or lane-scoped agent directory caps it at
/// `scratchIdleExitSecs` even when `idleExitSecs` is 0 (never exit), so a test or a Frank unit that leaves
/// the general key at 0 still gets the backstop, and a lane's own daemon cannot outlive its lane. A
/// scratch limit of 0 turns the cap off.
pub fn idle_exit_secs(settings: &DaemonSettings, agent_dir: &Path) -> u64 {
    if settings.scratch_idle_exit_secs == 0
        || !(is_scratch(agent_dir) || is_lane_scoped(agent_dir))
    {
        return settings.idle_exit_secs;
    }
    match settings.idle_exit_secs {
        0 => settings.scratch_idle_exit_secs,
        idle => idle.min(settings.scratch_idle_exit_secs),
    }
}

/// The daemon's limits from the settings it reads: the `daemon.*` keys, the panel feed's tick, the
/// device polls and the `[machines.<name>]` rows. A fresh start and the daemon's own reload both
/// build their argv from these limits (`daemon_argv`), so one definition serves both.
pub fn limits(all: &Settings, agent_dir: &Path) -> Limits {
    let settings = all.get::<DaemonSettings>();
    let panel = all.get::<panel::PanelSettings>();
    let remote = all.get::<remote::RemoteSettings>();
    let machines = all.get::<remote::MachinesSettings>().list();
    let gate = devices::roster(all, agent_dir).ok().and_then(|roster| {
        let local = roster
            .devices()
            .iter()
            .find(|device| device.id == devices::LOCAL_ID)?;
        Some(GateConfig {
            slots: frank_loadbalance::local::gate_capacity(local.slots),
            slot_dir: gate::slot_dir(all, agent_dir).ok()?,
        })
    });
    Limits {
        drain_secs: settings.drain_secs,
        idle_exit_secs: idle_exit_secs(settings, agent_dir),
        max_running_turns: settings.max_running_turns,
        max_queued_turns: settings.max_queued_turns,
        session_idle_evict_secs: settings.session_idle_evict_secs,
        session_retention_days: settings.session_retention_days,
        roots_file: settings.roots_file.clone(),
        token_file: settings.token_file.clone(),
        log_max_bytes: settings.log_max_bytes,
        malloc_env: settings.malloc_env.clone(),
        clear_env: settings.clear_env.clone(),
        panel_sample_ms: panel.sample_ms,
        devices: DeviceConfig {
            machine_name: all.get::<devices::MachineSettings>().name.clone(),
            hosts: machines.into_iter().map(|machine| machine.ssh).collect(),
            poll_ms: panel.device_poll_ms,
            process_poll_secs: panel.process_poll_secs,
            ssh_timeout_ms: panel.ssh_timeout_ms,
            ssh_connect_timeout_secs: remote.connect_timeout_secs,
            ssh_stderr_bytes: panel.ssh_stderr_bytes,
            nvidia_smi: panel.nvidia_smi.clone(),
            gate,
        },
    }
}

/// The argv a daemon starts with: the identity flags (the directories it runs under, and the safe
/// floor this process runs on), then the settings-derived flags of `limits`. A fresh start
/// (`frank daemon start` and every spawn) and the daemon's own reload both build their argv here, so
/// a reloaded image takes the flags a fresh start would give.
pub fn daemon_argv(dir: &Path, agent_dir: &Path, cwd: &Path, limits: &Limits) -> Vec<OsString> {
    let mut argv = Vec::new();
    // The daemon engages the floor this process runs on, so a safe start stays safe across the process boundary.
    if frank_settings::safe::active() {
        argv.push(OsString::from("--safe"));
    }
    if frank_settings::safe::last_good() {
        argv.push(OsString::from("--last-good"));
    }
    push_flag(&mut argv, "--dir", dir);
    push_flag(&mut argv, "--agent-dir", agent_dir);
    push_flag(&mut argv, "--cwd", cwd);
    push_flag(&mut argv, "--drain-secs", limits.drain_secs.to_string());
    push_flag(
        &mut argv,
        "--idle-exit-secs",
        limits.idle_exit_secs.to_string(),
    );
    push_flag(
        &mut argv,
        "--max-running-turns",
        limits.max_running_turns.to_string(),
    );
    push_flag(
        &mut argv,
        "--max-queued-turns",
        limits.max_queued_turns.to_string(),
    );
    push_flag(
        &mut argv,
        "--session-idle-evict-secs",
        limits.session_idle_evict_secs.to_string(),
    );
    push_flag(
        &mut argv,
        "--session-retention-days",
        limits.session_retention_days.to_string(),
    );
    push_flag(&mut argv, "--roots-file", &limits.roots_file);
    push_flag(&mut argv, "--token-file", &limits.token_file);
    push_flag(
        &mut argv,
        "--log-max-bytes",
        limits.log_max_bytes.to_string(),
    );
    push_flag(
        &mut argv,
        "--panel-sample-ms",
        limits.panel_sample_ms.to_string(),
    );
    push_flag(
        &mut argv,
        "--device-poll-ms",
        limits.devices.poll_ms.to_string(),
    );
    push_flag(
        &mut argv,
        "--process-poll-secs",
        limits.devices.process_poll_secs.to_string(),
    );
    push_flag(
        &mut argv,
        "--ssh-timeout-ms",
        limits.devices.ssh_timeout_ms.to_string(),
    );
    push_flag(
        &mut argv,
        "--ssh-connect-timeout-secs",
        limits.devices.ssh_connect_timeout_secs.to_string(),
    );
    push_flag(
        &mut argv,
        "--ssh-stderr-bytes",
        limits.devices.ssh_stderr_bytes.to_string(),
    );
    push_flag(&mut argv, "--nvidia-smi", &limits.devices.nvidia_smi);
    push_flag(&mut argv, "--machine-name", &limits.devices.machine_name);
    push_flag(&mut argv, "--devices", limits.devices.hosts.join(","));
    if let Some(gate) = &limits.devices.gate {
        push_flag(&mut argv, "--gate-slots", gate.slots.to_string());
        push_flag(&mut argv, "--gate-slot-dir", &gate.slot_dir);
    }
    argv
}

fn push_flag(argv: &mut Vec<OsString>, name: &str, value: impl AsRef<OsStr>) {
    argv.push(OsString::from(name));
    argv.push(value.as_ref().to_os_string());
}

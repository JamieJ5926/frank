//! Holds the machine awake while lanes run (`daemon.keepAwake`). `lanes` holds while a turn or a
//! lane is in flight, `always` holds at every count, and `off` never holds unless `frank awake on`
//! forces it. The hold is one child process that lives as long as the daemon, and is respawned if it
//! dies after running (a death within the quick-exit window latches instead): `caffeinate` on
//! macOS, `systemd-inhibit` on Linux (unverified). Other platforms never hold. A reload `release`s
//! the hold for good before its exec, and the new image takes its own.
//!
//! `tick` reconciles the child with the decision on every idle tick. `act` and `state` reconcile
//! at once, so a status read reports the hold as it stands.

use std::io;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use frank_rpc::commands::awake::AwakeAction;
use frank_rpc::protocol::AwakeState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Lanes,
    Always,
}

/// The hold decision: the forced value when `frank awake` set one, else the configured mode.
fn wants(mode: Mode, forced: Option<bool>, lanes: u32) -> bool {
    forced.unwrap_or(match mode {
        Mode::Off => false,
        Mode::Lanes => lanes > 0,
        Mode::Always => true,
    })
}

pub struct KeepAwake {
    mode: Mode,
    /// The setting text as configured, reported back in the state.
    setting: String,
    owner_pid: u32,
    forced: Option<bool>,
    child: Option<Child>,
    /// When the current hold child was spawned; a child that exits within `QUICK_EXIT_SECS` is a latch.
    spawned_at: Option<Instant>,
    /// Set when a spawn failed or the child died at once; no retry until the decision changes.
    failed: bool,
    /// Set by `release`: this image is about to exec, so it spawns no further hold child.
    released: bool,
}

/// A hold child that exits within this long of its spawn is taken as a broken spawn and latches.
const QUICK_EXIT_SECS: u64 = 10;

impl KeepAwake {
    pub fn new(setting: &str, owner_pid: u32) -> KeepAwake {
        let mode = match setting {
            "off" => Mode::Off,
            "lanes" => Mode::Lanes,
            "always" => Mode::Always,
            other => {
                eprintln!(
                    "frank-daemon: daemon.keepAwake {other:?} is not off, lanes or always; holding nothing"
                );
                Mode::Off
            }
        };
        KeepAwake {
            mode,
            setting: setting.to_owned(),
            owner_pid,
            forced: None,
            child: None,
            spawned_at: None,
            failed: false,
            released: false,
        }
    }

    /// Reconcile the hold with the decision for `lanes` turns and lanes in flight.
    pub fn tick(&mut self, lanes: u32) {
        if let Some(child) = self.child.as_mut()
            && let status = child.try_wait()
            && !matches!(status, Ok(None))
        {
            self.child = None;
            // Judged by the spawn age at this tick, never by the tick length: a death is only seen
            // at the next tick, so a long `daemon.idleTickMs` must not latch a child that ran.
            if self.spawned_at.is_none_or(|at| at.elapsed() < Duration::from_secs(QUICK_EXIT_SECS)) {
                self.failed = true;
                let how = match &status {
                    Ok(Some(code)) => code.to_string(),
                    Ok(None) => "still running".to_owned(),
                    Err(err) => format!("wait failed: {err}"),
                };
                eprintln!(
                    "frank-daemon: keep awake: the hold child exited at once ({how}); `frank awake on` re-arms it"
                );
                return;
            }
            eprintln!("frank-daemon: keep awake: the hold child exited; respawning it");
        }
        if !wants(self.mode, self.forced, lanes) {
            self.failed = false;
            self.end_child();
            return;
        }
        if self.child.is_some() || self.failed || self.released {
            return;
        }
        match spawn(self.owner_pid) {
            Ok(child) => {
                self.child = child;
                self.spawned_at = Some(Instant::now());
            }
            Err(error) => {
                eprintln!("frank-daemon: keep awake: spawn failed: {error}");
                self.failed = true;
            }
        }
    }

    /// Whether the idle tick must run at its short period for the hold: a hold child to watch for
    /// its death, or a decision that spawns one. A latched hold waits for a decision change instead.
    pub fn needs_tick(&self) -> bool {
        self.child.is_some() || (!self.failed && !self.released && wants(self.mode, self.forced, 0))
    }

    /// `frank awake on|off|status`: set the forced value for `on` and `off`, then report the state.
    pub fn act(&mut self, action: AwakeAction, lanes: u32) -> AwakeState {
        match action {
            AwakeAction::On => self.force(true, lanes),
            AwakeAction::Off => self.force(false, lanes),
            AwakeAction::Status => {}
        }
        self.state(lanes)
    }

    /// Pin the hold. A child that died unseen is observed first, so the explicit request re-arms it.
    fn force(&mut self, on: bool, lanes: u32) {
        self.tick(lanes);
        self.forced = Some(on);
        self.failed = false;
    }

    pub fn state(&mut self, lanes: u32) -> AwakeState {
        self.tick(lanes);
        AwakeState {
            held: self.child.is_some(),
            lanes,
            mode: self.setting.clone(),
        }
    }

    /// End the hold for good, for a reload's exec: it keeps the pid and drops the child handle, so a
    /// child running then is never ended. The idle tick still runs during the awaits before the
    /// exec, so this also stops any later spawn.
    pub(crate) fn release(&mut self) {
        self.released = true;
        self.end_child();
    }

    fn end_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        self.end_child();
    }
}

fn quiet(program: &str, args: &[&str]) -> io::Result<Child> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

#[cfg(target_os = "macos")]
fn spawn(owner_pid: u32) -> io::Result<Option<Child>> {
    let pid = owner_pid.to_string();
    quiet("caffeinate", &["-i", "-s", "-w", pid.as_str()]).map(Some)
}

#[cfg(target_os = "linux")]
fn spawn(owner_pid: u32) -> io::Result<Option<Child>> {
    // The loop ends when the owner pid is reused (start time changes) or the wrapper that spawned
    // this shell is gone (parent pid changes). Reads /proc, does not fork ps: after the closing
    // paren $2 is ppid and $20 is starttime (proc(5) field 22), the field frank-proc linux_row reads.
    let script = format!(
        "f=/proc/{owner_pid}/stat; IFS= read -r line < $f || exit 1; rest=${{line##*)}}; set -- $rest; start=${{20}}; p=$PPID; while IFS= read -r line < $f && rest=${{line##*)}} && set -- $rest && [ \"${{20}}\" = \"$start\" ] && IFS= read -r line < /proc/$$/stat && rest=${{line##*)}} && set -- $rest && [ \"$2\" = \"$p\" ]; do sleep 5; done"
    );
    quiet(
        "systemd-inhibit",
        &[
            "--what=sleep:idle",
            "--who=frank",
            "--why=lanes running",
            "sh",
            "-c",
            script.as_str(),
        ],
    )
    .map(Some)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn spawn(_owner_pid: u32) -> io::Result<Option<Child>> {
    Ok(None)
}


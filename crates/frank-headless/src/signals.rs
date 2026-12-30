//! Signals that end a run. For a chat and `mcp list`, SIGTERM is a supervisor stop and exits
//! successfully; other signals exit with 128 plus the signal number. A print, json or goal turn cut
//! short by any of them exits with 128 plus the signal number. SIGALRM is caught so a timed-out run cleans up its bash
//! process groups.

use frank_settings::daemon::DaemonSettings;
use std::io;

use frank_rpc::daemon::DaemonPaths;
use tokio::signal::unix::{Signal, SignalKind, signal};

const SIGHUP: i32 = 1;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const SIGALRM: i32 = 14;

/// How a run ended because a signal arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shutdown {
    /// For a chat and `mcp list`: zero for SIGTERM, otherwise 128 plus the signal number.
    pub exit_code: i32,
    pub signal: i32,
    /// `signal SIGTERM`, or `signal SIGTERM from pid N (cmd)` when the kernel named the sender.
    /// The only text an exit line is built from.
    pub reason: String,
}

impl Shutdown {
    /// The code of a print, json or goal run whose turn the signal cut short. SIGTERM included, so a
    /// script does not read the killed run as a success.
    pub fn interrupted_exit_code(&self) -> i32 {
        128 + self.signal
    }

    /// The line that names the signal Frank stopped for, printed once the terminal is restored.
    pub fn notice(&self) -> String {
        self.reason.replacen("signal ", "frank: stopped by ", 1)
    }
}

/// The handlers for the signals above. Install them once per run: a second set would split each
/// signal between two receivers.
pub struct Signals {
    hangup: Signal,
    interrupt: Signal,
    terminate: Signal,
    alarm: Signal,
    on_hangup: fn(Shutdown),
}

impl Signals {
    /// Installs the handlers at once, so a stop signal that arrives while the run still loads its
    /// settings is caught and not left to the default disposition, which would end the process with
    /// no exit line.
    pub fn new(on_hangup: fn(Shutdown)) -> io::Result<Self> {
        // The sender handlers go in first: tokio chains to a handler installed before it, but a raw
        // sigaction installed after tokio's would replace tokio's handler.
        frank_proc::signal_sender::install(&[SIGHUP, SIGINT, SIGTERM, SIGALRM])?;
        Ok(Self {
            hangup: signal(SignalKind::hangup())?,
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            alarm: signal(SignalKind::alarm())?,
            on_hangup,
        })
    }

    /// Waits for the next of the signals and says how the run ends. `argv_max_chars` caps the
    /// sender's command line in the exit line (`chat.exitSenderArgvMaxChars`). Cancel-safe: each
    /// `Signal::recv` is, so dropping this future loses no signal.
    pub async fn recv(&mut self, argv_max_chars: usize) -> Shutdown {
        let (number, name) = tokio::select! {
            _ = self.hangup.recv() => (SIGHUP, "SIGHUP"),
            _ = self.interrupt.recv() => (SIGINT, "SIGINT"),
            _ = self.terminate.recv() => (SIGTERM, "SIGTERM"),
            _ = self.alarm.recv() => (SIGALRM, "SIGALRM"),
        };
        let shutdown = Shutdown {
            exit_code: if number == SIGTERM { 0 } else { 128 + number },
            signal: number,
            reason: frank_proc::signal_sender::exit_reason(number, name, argv_max_chars),
        };
        // The watchdog a SIGHUP arms carries the line this run ends with, so a shutdown that stalls
        // past the bound still says why the process left instead of vanishing.
        if number == SIGHUP {
            (self.on_hangup)(shutdown.clone());
        }
        shutdown
    }
}

/// Records each bash process group this run starts under `daemon.dir/groups/`, so a daemon can
/// kill a group whose Frank died by SIGKILL. Best effort: a run whose settings do not load fails
/// on its own path with the real message, so this stays silent.
pub fn record_groups(trust_override: Option<bool>) {
    let Ok(setup) = frank_runtime::runtime::setup::Setup::load(trust_override) else {
        return;
    };
    let Ok(paths) = DaemonPaths::resolve(
        &setup.global_only.settings.get::<DaemonSettings>().dir,
        &setup.agent_dir,
    ) else {
        return;
    };
    frank_proc::process_groups::record_groups_in(paths.groups());
}

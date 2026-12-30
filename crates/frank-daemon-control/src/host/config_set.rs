// Source: none (new code)
//! `frank config set --machine NAME`: which keys `frank host update` takes to a peer, and the one ssh call that sets
//! the peer's own keys there. `frank provider off|on` reaches each peer over the same call.

use std::process::ExitStatus;

use frank_fmt::text::first_nonblank_line;
use frank_proc::shell_quote;
use frank_settings::remote::{Machine, MachinesSettings};

use super::update_plan::frank_command;
use super::{UpdatePlan, machine_named, remote_output};

/// Whether `frank host update` takes `key` to a peer: an agent-scope settings key or one below it (the keys
/// `frank_settings::agent_keys` yields, which the update sends), a `seat.` key (the roles folder is shared) or a
/// models.toml row. Every other key belongs to one machine.
pub fn is_shared_key(key: &str) -> bool {
    let shared_setting = frank_settings::agent_keys().any(|id| {
        key.strip_prefix(id)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    });
    shared_setting || key.starts_with("seat.") || key == "models" || key == "catalog"
}

/// The `[machines]` row a `frank config set --machine` or a `frank provider off|on` runs on, with the plan that says
/// how its `frank` is run.
pub struct ConfigPeer<'a> {
    row: Machine,
    plan: UpdatePlan<'a>,
}

/// What the peer's `frank` printed, whole.
pub struct PeerAnswer {
    pub stdout: String,
    pub stderr: String,
}

/// Why a command on a peer did not succeed.
pub enum PeerFailure {
    /// ssh itself failed, with its reason. A connection lost midway lands here too, so the command may have run.
    Unreachable(String),
    /// The peer's `frank` exited nonzero, with everything it printed.
    Refused(PeerAnswer),
}

impl<'a> ConfigPeer<'a> {
    pub fn find(settings: &'a frank_settings::Settings, name: &str) -> Result<Self, String> {
        Ok(Self::new(settings, machine_named(settings, name)?))
    }

    /// Every `[machines]` row that runs a daemon: a build-only row has none.
    pub fn all(settings: &'a frank_settings::Settings) -> Vec<Self> {
        settings
            .get::<MachinesSettings>()
            .list()
            .into_iter()
            .filter(|row| !row.build_only)
            .map(|row| Self::new(settings, row))
            .collect()
    }

    fn new(settings: &'a frank_settings::Settings, row: Machine) -> Self {
        Self {
            row,
            plan: UpdatePlan::read(&frank_types::build_id(), settings),
        }
    }

    pub fn name(&self) -> &str {
        &self.row.name
    }

    /// Runs `frank config set` with `words` on the peer. A nonzero exit is an error that holds everything the peer
    /// printed.
    pub fn set(&self, words: &[String]) -> Result<PeerAnswer, String> {
        let (status, answer) = self.run("config set", words)?;
        if status.success() {
            return Ok(answer);
        }
        Err(format!(
            "frank config set on {} failed ({status}), so nothing was changed here:\n{}",
            self.row.name,
            format!("{}{}", answer.stdout, answer.stderr).trim_end()
        ))
    }

    /// Runs `frank provider` with `words` on the peer.
    pub fn provider(&self, words: &[String]) -> Result<PeerAnswer, PeerFailure> {
        let (status, answer) = self.run("provider", words).map_err(PeerFailure::Unreachable)?;
        if status.success() {
            return Ok(answer);
        }
        // ssh exits 255 for its own failures, and with the remote command's status otherwise.
        if status.code() == Some(255) {
            let reason = first_nonblank_line(&answer.stderr).unwrap_or("ssh failed");
            return Err(PeerFailure::Unreachable(reason.to_owned()));
        }
        Err(PeerFailure::Refused(answer))
    }

    /// Runs `frank <verb>` with `words` on the peer, in one ssh call, and returns its exit status with what it
    /// printed. The transcript this process carries goes with it, so the peer's change log names the session that
    /// asked. Only a failure to start ssh is an error.
    fn run(&self, verb: &str, words: &[String]) -> Result<(ExitStatus, PeerAnswer), String> {
        let words: Vec<String> = words.iter().map(|word| shell_quote(word)).collect();
        let command = frank_command(&self.row, &self.plan, &format!("{verb} {}", words.join(" ")));
        let script = match std::env::var("LAND_TRANSCRIPT") {
            Ok(transcript) if !transcript.is_empty() => {
                format!("LAND_TRANSCRIPT={} {command}", shell_quote(&transcript))
            }
            _ => command,
        };
        let output = remote_output(&self.row, &self.plan, &script, None)?;
        let answer = PeerAnswer {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        };
        Ok((output.status, answer))
    }
}

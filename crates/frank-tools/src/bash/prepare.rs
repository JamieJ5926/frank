//! What happens to a local command between being judged and being spawned: the profile's
//! refusal of its program, then the rewrite of a flag this machine's program lacks.

use std::ffi::OsStr;
use std::path::Path;

use anyhow::{Result, bail};
use frank_sandbox::{CapabilityResult, Sandbox, SandboxMode};

use super::BashTool;

impl BashTool {
    /// Fails the call when the profile cannot run the program the command starts with, so the
    /// model sees the refusal instead of a shell that dies under the seatbelt. `sandbox` is the
    /// call's own, so a call released from the box is not refused for a program the box stops.
    pub(super) fn refuse_unsupported_program(
        &self,
        sandbox: &Sandbox,
        cwd: &Path,
        command: &str,
    ) -> Result<()> {
        if sandbox.mode() == SandboxMode::Off {
            return Ok(());
        }
        let Some(program) = command.split_ascii_whitespace().next() else {
            return Ok(());
        };
        if let CapabilityResult::Unsupported(refusal) =
            sandbox.policy(cwd).capability_for_program(program)
        {
            bail!("{refusal}");
        }
        Ok(())
    }

    /// The command to spawn: `Sandbox::rewrite_cat`'s, else `command` as it stands. It looks `cat`
    /// up on the PATH the child will see: the call's last `PATH` pair, else Frank's own unless the
    /// child does not inherit it.
    pub(super) fn rewrite_cat(
        &self,
        command: String,
        env: &[(String, String)],
        unset: &[String],
        cwd: &Path,
    ) -> String {
        let inherited;
        let path = match env.iter().rev().find(|(name, _)| name == "PATH") {
            Some((_, value)) => Some(OsStr::new(value)),
            None if unset.iter().any(|name| name == "PATH") => None,
            None => {
                inherited = std::env::var_os("PATH");
                inherited.as_deref()
            }
        };
        self.sandbox
            .rewrite_cat(&command, path, cwd)
            .unwrap_or(command)
    }
}

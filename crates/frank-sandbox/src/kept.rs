//! The paths the user protected (`protectedPaths`): a write to one is refused in every mode, and no
//! approval reaches past it. A command keeps them read-only in its OS box, and a call an approval
//! released from the box runs unboxed once, still with them kept.

use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Result, bail};

use super::protected::under;
use super::write_scope::resolved_target;
use super::{SANDBOX_EXEC, Sandbox, SandboxMode, sb_literal};

/// The profile head of an unboxed command when a kept path must stay read-only: everything is
/// allowed, and the process inspection binaries run outside the sandbox.
const UNBOXED_HEAD: &str = r#"(version 1)(allow default)(allow process-exec* (literal "/bin/ps") (literal "/usr/bin/top") (with no-sandbox))"#;

/// The call ids an approval released from the box. Each id is spent by the one call that takes it.
#[derive(Clone, Debug, Default)]
pub struct Released(Arc<Mutex<HashSet<String>>>);

impl Released {
    /// Releases the call `call_id` from the box, once.
    pub fn add(&self, call_id: &str) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(call_id.to_owned());
    }

    /// Whether `call_id` was released. The release is spent by this call.
    pub fn take(&self, call_id: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(call_id)
    }
}

impl Sandbox {
    /// Keeps `paths` read-only in every mode. Replaces any earlier list.
    pub fn with_kept(mut self, paths: &[PathBuf]) -> Self {
        self.kept = paths.to_vec();
        self
    }

    /// Lets an approval release a call from the box through `released`.
    pub fn with_released(mut self, released: Released) -> Self {
        self.released = Some(released);
        self
    }

    /// Whether an approval can release a call from the box. Only then does bash take `leaveProject`.
    pub fn can_release(&self) -> bool {
        self.released.is_some()
    }

    /// Whether a call that runs in this sandbox can be released from its box by an approval, so a
    /// rerun with `leaveProject` gets the box off. An off box has nothing to release, and `for_call`
    /// never releases a read-only one.
    pub fn releases_call(&self) -> bool {
        self.released.is_some() && !matches!(self.mode, SandboxMode::Off | SandboxMode::ReadOnly)
    }

    /// The sandbox one call runs with. A call an approval released runs unboxed: mode off, with the
    /// kept paths, seat scope, main checkout refusal and `/freeze` limit still in force. Every other
    /// call, and every call in read-only mode, borrows this sandbox. Takes the release, so call it
    /// once per call.
    pub fn for_call(&self, call_id: &str) -> Cow<'_, Sandbox> {
        match &self.released {
            Some(released) if self.mode != SandboxMode::ReadOnly && released.take(call_id) => {
                let mut unboxed = self.clone();
                unboxed.mode = SandboxMode::Off;
                Cow::Owned(unboxed)
            }
            _ => Cow::Borrowed(self),
        }
    }

    /// The directories a command may write: the write roots, the file-only roots and the temp roots.
    pub fn granted_roots(&self) -> Vec<PathBuf> {
        self.write_roots
            .iter()
            .chain(&self.file_only_roots)
            .chain(&self.temp_roots)
            .cloned()
            .collect()
    }

    /// Refuses a write whose target, symlinks resolved, is a kept path, lies inside one, or is a
    /// folder above one.
    pub(super) fn check_kept(&self, rel: &str) -> Result<()> {
        if self.kept.is_empty() {
            return Ok(());
        }
        let target = resolved_target(&self.root, rel)?;
        if self
            .kept
            .iter()
            .any(|kept| under(&target, kept) || under(kept, &target))
        {
            bail!(
                "{} is in a folder the user protected (protectedPaths); only the user can change that",
                target.display()
            );
        }
        Ok(())
    }

    /// The argv of a command in mode off. With no kept path it is empty, and the command runs
    /// unwrapped. With one, macOS runs it under a profile that allows everything but writes to the
    /// kept paths, and Linux runs it under bubblewrap when that is on PATH; without bubblewrap it runs
    /// unwrapped.
    pub(super) fn unboxed_prefix(&self, program: &Path) -> Result<Vec<OsString>> {
        if self.kept.is_empty() {
            return Ok(Vec::new());
        }
        if cfg!(target_os = "macos") {
            if !Path::new(SANDBOX_EXEC).exists() {
                bail!(
                    "{SANDBOX_EXEC} is missing; refusing to run {} with the protected paths writable",
                    program.display()
                );
            }
            let mut profile = String::from(UNBOXED_HEAD);
            profile.push('\n');
            deny_rules(&self.kept, &mut profile)?;
            return Ok(vec![
                OsString::from(SANDBOX_EXEC),
                "-p".into(),
                profile.into(),
                "--".into(),
            ]);
        }
        let Some(bwrap) = &self.bwrap else {
            return Ok(Vec::new());
        };
        let mut argv = vec![
            bwrap.as_os_str().to_owned(),
            "--dev-bind".into(),
            "/".into(),
            "/".into(),
        ];
        read_only_binds(&self.kept, &mut argv);
        argv.push("--".into());
        Ok(argv)
    }
}

/// Appends a write denial for each kept path. The caller appends these after every allow, since the
/// last matching rule wins. A path a profile cannot name is an error, never dropped.
pub(super) fn deny_rules(paths: &[PathBuf], profile: &mut String) -> Result<()> {
    for path in paths {
        let Some(literal) = sb_literal(path) else {
            bail!(
                "sandbox: a protected path cannot be expressed in a Seatbelt profile: {}",
                path.display()
            );
        };
        profile.push_str(&format!("(deny file-write* (subpath \"{literal}\"))\n"));
    }
    Ok(())
}

/// Appends a read-only bind of each kept path that exists. The caller appends these after every
/// writable bind, since a later bind wins. bwrap cannot bind a path that does not exist yet.
pub(super) fn read_only_binds(paths: &[PathBuf], argv: &mut Vec<OsString>) {
    for path in paths.iter().filter(|path| path.exists()) {
        argv.extend([
            "--ro-bind".into(),
            path.as_os_str().to_owned(),
            path.as_os_str().to_owned(),
        ]);
    }
}

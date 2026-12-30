//! Runs git. Every call gets a cleared environment plus only the variables named in its `pass_env` list, copied from the
//! gate's own environment when set. The operator's git takes the list from the command line; the trunk's profile's git
//! takes the profile's `passEnv`. A variable the caller's shell or a hook exported (GIT_DIR, GIT_INDEX_FILE) never
//! reaches git unless it is named.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Result, bail};

use crate::bounded;
use crate::settings::DEFAULT_GIT_TIMEOUT_SECS;

/// An absolute path to a git binary, the names of the variables its calls keep from the gate's environment, and the
/// seconds each call may run before it is killed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Git {
    program: PathBuf,
    pass_env: Vec<String>,
    timeout_secs: u64,
}

impl Git {
    /// The first file named `name` in the directories of `path_var`, searched in order. Its calls keep the variables
    /// named in `pass_env`.
    pub fn find(name: &str, path_var: &OsStr, pass_env: &[String]) -> Result<Self> {
        for dir in std::env::split_paths(path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Ok(Self {
                    program: candidate,
                    pass_env: pass_env.to_vec(),
                    timeout_secs: DEFAULT_GIT_TIMEOUT_SECS,
                });
            }
        }
        bail!("{name} is not on PATH ({})", path_var.to_string_lossy())
    }

    /// The same git, with each of its calls bounded to `secs` seconds.
    pub fn with_timeout(mut self, secs: u64) -> Self {
        self.timeout_secs = secs;
        self
    }

    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.env_clear();
        copy_named(&mut cmd, &self.pass_env);
        cmd.arg("-C").arg(dir).args(args);
        cmd
    }

    /// Runs git in `dir` and returns its output whatever the exit status.
    pub fn run(&self, dir: &Path, args: &[&str]) -> Result<Output> {
        self.run_bounded(dir, args, None)
    }

    /// Runs git in `dir` with `stdin` as its input and returns its output whatever the exit status.
    pub fn run_with_stdin(&self, dir: &Path, args: &[&str], stdin: &[u8]) -> Result<Output> {
        self.run_bounded(dir, args, Some(stdin))
    }

    /// Runs git in `dir` with each `(name, value)` of `env` added to its cleared environment, and returns its output
    /// whatever the exit status. The added names are the caller's own, not the gate's environment.
    pub fn run_with_env(&self, dir: &Path, args: &[&str], env: &[(&str, &String)]) -> Result<Output> {
        let mut cmd = self.command(dir, args);
        for (name, value) in env {
            cmd.env(name, value);
        }
        let what = format!("git {}", args.join(" "));
        bounded::run(&mut cmd, None, self.timeout_secs, &what)
    }

    /// Every call goes through here, so the timeout bounds `run`, `run_with_stdin`, `text`, `ok` and `blob` alike.
    fn run_bounded(&self, dir: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<Output> {
        let what = format!("git {}", args.join(" "));
        bounded::run(&mut self.command(dir, args), stdin, self.timeout_secs, &what)
    }

    /// Runs git and returns its trimmed stdout; a non-zero exit is an error.
    pub fn text(&self, dir: &Path, args: &[&str]) -> Result<String> {
        let out = self.run(dir, args)?;
        if !out.status.success() {
            bail!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Runs git and reports whether it exited zero.
    pub fn ok(&self, dir: &Path, args: &[&str]) -> Result<bool> {
        Ok(self.run(dir, args)?.status.success())
    }

    /// The content of the blob `sha`, as stored. A blob sha names one content for good, so a read by sha cannot
    /// see a later version of the ref it was listed under.
    pub fn blob(&self, dir: &Path, sha: &str) -> Result<String> {
        let out = self.run(dir, &["cat-file", "blob", sha])?;
        if !out.status.success() {
            bail!(
                "blob {sha} is not readable: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// A name as one ref component, so no two names share a ref. Bytes `a-z`, `0-9`, `_` and `-` are kept; every other byte
/// becomes `%` and its two lower-case hex digits. `%` is itself escaped, so the mapping is injective; the output has no `/`,
/// so it is always a leaf of its namespace; and no upper-case or non-ASCII byte survives, so no case folding can merge names.
pub fn ref_component(name: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' => out.push(char::from(byte)),
            _ => {
                // Writing to a String cannot fail.
                let _ = write!(out, "%{byte:02x}");
            }
        }
    }
    out
}

/// Copies each variable named in `names` from the gate's own environment into `cmd`, when the gate's environment sets it.
/// Nothing else is copied: the caller clears the environment first.
pub(crate) fn copy_named(cmd: &mut Command, names: &[String]) {
    for name in names {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
}

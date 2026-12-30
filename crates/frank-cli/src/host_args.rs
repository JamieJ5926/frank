// Source: cd5a1377ec8:crates/frank-cli/src/host_args.rs
//! `frank host` arguments.
//!
//! Source: dsh `packages/host/webserver/src/index.ts:290-300` for the one-gate rule the token
//! serves; the verb shapes follow `frank daemon`. `add`, `rm` and `status` follow herdr's
//! `machine add|status` registry.

use clap::{Args, Subcommand};

#[derive(Debug, Args)]
pub struct HostArgs {
    #[command(subcommand)]
    pub cmd: HostCmd,
}

#[derive(Debug, Subcommand)]
pub enum HostCmd {
    /// Print the running daemon's pid, build, uptime, socket path and session count, then one row
    /// per configured machine with its load from one ssh poll. Each machine whose forward is up is
    /// probed, and its daemon's answer is printed under its row. Then one `balance` line per machine
    /// says where build and lane work goes and why. Exits 1 when no daemon runs.
    Status {
        /// Print the status as one JSON object, with the machines in a `machines` array.
        #[arg(long)]
        json: bool,
    },
    /// Print the host token. The daemon listens only on its local Unix socket today and checks no
    /// token on it.
    Token {
        /// Replace the token with a fresh one. A running daemon serves the new value on its next
        /// connection, so no restart is needed.
        #[arg(long)]
        rotate: bool,
    },
    /// Add a machine that may host lanes to the global settings.toml as `[machines.NAME]`. The
    /// same values again change nothing; a different machine under the same name is refused.
    Add {
        /// The machine's name: ASCII letters, digits, `-` and `_`.
        #[arg(value_name = "NAME")]
        name: String,
        /// The ssh destination, passed to ssh as written.
        #[arg(long, value_name = "DEST")]
        ssh: String,
        /// The absolute path of that machine's daemon socket, on that machine.
        #[arg(long, value_name = "PATH")]
        socket: String,
        /// Lanes the machine runs at once.
        #[arg(long, value_name = "N", default_value_t = 1)]
        slots: u32,
    },
    /// Put this build on each configured machine, or on the one named: the commit this binary was
    /// built from is archived over ssh and built there with cargo at `build.remote.workDir`, then
    /// `frank` and `frank-daemon` are installed under `~/.local/bin` and the daemon starts on the
    /// row's socket. Each machine also gets this machine's agent folder: its roles, rules, texts, base,
    /// playbooks, skills and active profile folder, the settings keys that pick a role's model, and models.toml
    /// without accounts or credential commands. The peer takes a dated backup of its agent folder before the
    /// seed, keeps its own accounts, credential commands and base URLs, and reports what differs from the backup.
    /// Its checkout of this repository is fast-forwarded when that is safe. Prints the build each machine runs. A machine whose daemon already answers
    /// another build is reloaded onto this one in place (`frank daemon reload`). A daemon there on another
    /// build that holds the lock but does not answer its socket cannot be reloaded: the update fails with that reload's error.
    Update {
        /// The machine to update. Omit to update every `[machines]` row.
        #[arg(value_name = "MACHINE")]
        machine: Option<String>,
        /// Print each machine's name, ssh, remote bin dir, remote agent dir, socket and the remote
        /// commands the update would run, then exit. Nothing is run on the machine and nothing is built.
        #[arg(long)]
        dry_run: bool,
        /// `--after-land`: the automatic update `tools/install-verify.sh` sends after a landing. The peer's `update.install` hold is
        /// read before the install: a held peer gets no install and the update fails naming the hold. Without this flag
        /// the install always runs, and only the peer's reload is subject to the hold.
        #[arg(long)]
        after_land: bool,
    },
    /// Remove a machine from the global settings.toml.
    Rm {
        /// The machine to remove.
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// Keep the agent folder that `frank host update` sends on stdin, then fast-forward the checkout of
    /// `--repo-url` here. Run by `frank host update` on the machine being updated.
    #[command(hide = true)]
    Receive {
        /// The backup `frank host backup` made before the seed, which the report compares against.
        #[arg(long, value_name = "PATH")]
        backup: String,
        /// The repository's origin URL, whose checkout on this machine is fast-forwarded.
        #[arg(long, value_name = "URL")]
        repo_url: Option<String>,
        /// The bare repository `frank host update` pushed the build commit to: the checkout is fast-forwarded to its
        /// `refs/frank/host-update/<update-sha>`, and origin is not fetched. Given with `--update-sha`, and only with it.
        #[arg(long, value_name = "PATH")]
        update_source: Option<String>,
        /// The full id of that build commit, which names its ref in the bare repository. Given with `--update-source`,
        /// and only with it.
        #[arg(long, value_name = "SHA")]
        update_sha: Option<String>,
    },
    /// Copy this machine's agent folder into a new dated `_backups` folder and print its path. Run by
    /// `frank host update` before the seed.
    #[command(hide = true)]
    Backup,
}

//! Plain-file orchestrate bookkeeping (`status`, `unit`, `ledger`, `inbox`, `gate`, `frontier`).
//! `unit reconcile [--dry-run | --apply]` is handled in `commands/orch.rs`, since it reads the daemon.
//! From the first word on, every token belongs to the verb's own parser, flags included. Frank's
//! own global flags (`-a`, `--approve`, `--no-approve`/`-na`, `--endpoint`) are read only while
//! they come first, before the verb's words; no orch verb takes any of them.

#[derive(Debug, clap::Args)]
pub struct OrchArgs {
    /// Orch subcommands: status, unit, ledger, inbox, gate, frontier, init.
    #[arg(value_name = "VERB", num_args = 0.., trailing_var_arg = true, allow_hyphen_values = true)]
    pub argv: Vec<String>,
}

// Source: cd5a1377ec8:crates/frank-cli/src/intake_args.rs
use std::path::PathBuf;

/// Flags of `frank intake`: the harness the folder came from, the folder, and the thresholds.
#[derive(Debug, clap::Args)]
pub struct IntakeArgs {
    /// The harness the folder's transcripts came from. Only `claude` is read.
    #[arg(long, value_name = "SOURCE")]
    pub from: String,
    /// The session folder to read. Its `.jsonl` files are read recursively.
    #[arg(value_name = "DIR")]
    pub dir: PathBuf,
    /// Fewest matches a proposal needs to be printed.
    #[arg(long, default_value_t = 2)]
    pub min: u32,
    /// Most transcript files to read, in path order.
    #[arg(long, default_value_t = 64)]
    pub max_files: u32,
    /// Comma-separated 1-based ranks of the proposals to record in the change log. Without it,
    /// nothing is written.
    #[arg(long, value_name = "RANKS")]
    pub accept: Option<String>,
}

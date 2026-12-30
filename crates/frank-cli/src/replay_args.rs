#[derive(Debug, clap::Args)]
pub struct ReplayArgs {
    /// Session file or id to replay.
    #[arg(long, value_name = "PATH")]
    pub session: String,
    /// User turn to replay, counting non-blank user messages from 1.
    #[arg(long, value_name = "N")]
    pub at: u32,
    /// Catalog row, as provider/id. Without it, a chain setting names the route; otherwise the session's model is used.
    #[arg(long, value_name = "ID")]
    pub model: Option<String>,
    /// How many times to replay. Defaults to replay.defaultReps. replay.maxReps caps it.
    #[arg(long = "n", value_name = "N")]
    pub n: Option<u32>,
    /// Text to send instead of that turn's own text.
    #[arg(long, value_name = "TEXT")]
    pub prompt: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct ImportArgs {
    /// Session JSONL file to import.
    #[arg(value_name = "FILE")]
    pub file: std::path::PathBuf,
    /// Read a Claude Code session instead of an omp session.
    #[arg(long, conflicts_with = "from_codex")]
    pub from_claude: bool,
    /// Read a Codex rollout instead of an omp session.
    #[arg(long)]
    pub from_codex: bool,
}

//! The `frank config models` verbs. Parsed here; `commands::models` runs them.

use clap::Subcommand;

/// The `frank config models` verbs. Each write backs `models.toml` up first, and `--dry-run` prints
/// the diff and writes nothing.
#[derive(Debug, Subcommand)]
pub enum ModelsCmd {
    /// Append a `[[models]]` row. Needs `--credential-command`, the argv whose stdout is the key, unless
    /// an account for the provider exists (`frank login` makes one); the row then draws on that account.
    /// With no usable default, chat uses the first enabled row with a resolved account.
    Add {
        /// The model id the provider expects on the wire.
        id: String,
        /// A known provider id, including providers registered with `frank provider add`.
        #[arg(long, value_name = "PROVIDER")]
        provider: String,
        /// The display name. Unset: the id.
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// The wire protocol, e.g. `openai-completions`. Unset: the provider's own `api`, if it names one.
        #[arg(long, value_name = "API")]
        api: Option<String>,
        /// The endpoint URL. Unset: the provider's own `baseUrl`, if it names one.
        #[arg(long, value_name = "URL")]
        base_url: Option<String>,
        /// The context window in tokens.
        #[arg(long, value_name = "N")]
        context: Option<u32>,
        /// The output token cap.
        #[arg(long, value_name = "N")]
        max_tokens: Option<u32>,
        /// The model reasons; needs `--thinking-map` with `max`.
        #[arg(long)]
        reasoning: bool,
        /// Thinking levels as `level=value` pairs, comma separated, e.g. `max=max,xhigh=xhigh`.
        #[arg(long, value_name = "K=V,...")]
        thinking_map: Option<String>,
        /// The credential command as a comma-separated argv, e.g. `security,find-generic-password,-s,x,-w`.
        #[arg(long, value_name = "ARG,...")]
        credential_command: Option<String>,
        /// Input price, per million tokens.
        #[arg(long, value_name = "X")]
        input_price: Option<f64>,
        /// Output price, per million tokens.
        #[arg(long, value_name = "Y")]
        output_price: Option<f64>,
        /// Cache-read price, per million tokens.
        #[arg(long, value_name = "Z")]
        cache_read_price: Option<f64>,
        /// Cache-write price, per million tokens.
        #[arg(long, value_name = "W")]
        cache_write_price: Option<f64>,
        /// Print the diff and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Print one JSON object instead of the text report.
        #[arg(long)]
        json: bool,
    },
    /// Set fields on a row. A row the file lacks is added as an overlay on its shipped row.
    Edit {
        /// The model id.
        id: String,
        /// The provider, needed when two providers share the id.
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        /// `KEY=VALUE`, the value a TOML scalar or inline table; repeatable.
        #[arg(long = "set", value_name = "KEY=VALUE")]
        set: Vec<String>,
        /// Print the diff and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Print one JSON object instead of the text report.
        #[arg(long)]
        json: bool,
    },
    /// Set the cost of a row, per million tokens. Each flag sets one `[models.cost]` field.
    Price {
        /// The model id.
        id: String,
        /// The provider, needed when two providers share the id.
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        /// Input price, per million tokens.
        #[arg(long, value_name = "X")]
        input: Option<f64>,
        /// Output price, per million tokens.
        #[arg(long, value_name = "Y")]
        output: Option<f64>,
        /// Cache-read price, per million tokens.
        #[arg(long, value_name = "Z")]
        cache_read: Option<f64>,
        /// Cache-write price, per million tokens.
        #[arg(long, value_name = "W")]
        cache_write: Option<f64>,
        /// Print the diff and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Print one JSON object instead of the text report.
        #[arg(long)]
        json: bool,
    },
    /// Remove a row from `models.toml`. The removed row is saved under `_backups/models`. A shipped
    /// row the file does not hold cannot be removed.
    Rm {
        /// The model id.
        id: String,
        /// The provider, needed when two providers share the id.
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        /// Print the diff and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Print one JSON object instead of the text report.
        #[arg(long)]
        json: bool,
    },
    /// Print one catalog row as the loader merges it: TOML, or one JSON object with `--json`.
    Show {
        /// The model id.
        id: String,
        /// The provider, needed when two providers share the id.
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<String>,
        /// Print one JSON object instead of TOML.
        #[arg(long)]
        json: bool,
    },
}

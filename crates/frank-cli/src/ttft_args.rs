//! The `frank ttft` flags. Parsed here. The ttft command trusts the result.

use frank_diagnostics::ttft::Request;
use frank_diagnostics::usage::TimeBound;

/// Flags of `frank ttft`. With none set it covers every saved call.
#[derive(Debug, clap::Args)]
pub struct TtftArgs {
    /// Count calls from this time on: `today`, `<n>d`, `<n>h` or a date like `2026-10-01`.
    #[arg(long, value_name = "WHEN", value_parser = crate::args::parse_when)]
    since: Option<TimeBound>,
    /// Only calls whose served model, or requested model when none was served, is this id.
    #[arg(long, value_name = "ID")]
    model: Option<String>,
    /// Print a JSON array, one object per model, instead of the text table.
    #[arg(long)]
    json: bool,
}

impl TtftArgs {
    pub fn request(&self) -> Request {
        Request {
            since: self.since,
            model: self.model.clone(),
            json: self.json,
        }
    }
}

//! The `frank bench` flags. Parsed here. The bench command trusts the result.

use std::path::PathBuf;

use crate::bench::{Part, Request};

/// Flags of `frank bench`. With none set it measures every part three times.
#[derive(Debug, clap::Args)]
pub struct BenchArgs {
    /// Samples per timed command. The table prints the median, min and max.
    #[arg(long, value_name = "N", default_value_t = 3)]
    runs: usize,
    /// Print JSON instead of the table.
    #[arg(long)]
    json: bool,
    /// Measure only these parts.
    #[arg(long, value_name = "PART", value_enum)]
    only: Vec<PartArg>,
    /// Do not append this run to `bench.tsv` under the agent dir.
    #[arg(long)]
    no_tsv: bool,
    /// The checkout the build and landing parts measure. Defaults to the repo around the current directory.
    #[arg(long, value_name = "DIR")]
    repo: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum PartArg {
    Startup,
    Prompt,
    ModelCalls,
    Tools,
    Subagents,
    Sessions,
    Tui,
    DaemonRpc,
    BuildLanding,
    Rivals,
    Toggles,
}

impl From<PartArg> for Part {
    fn from(arg: PartArg) -> Self {
        match arg {
            PartArg::Startup => Part::Startup,
            PartArg::Prompt => Part::Prompt,
            PartArg::ModelCalls => Part::ModelCalls,
            PartArg::Tools => Part::Tools,
            PartArg::Subagents => Part::Subagents,
            PartArg::Sessions => Part::Sessions,
            PartArg::Tui => Part::Tui,
            PartArg::DaemonRpc => Part::DaemonRpc,
            PartArg::BuildLanding => Part::BuildLanding,
            PartArg::Rivals => Part::Rivals,
            PartArg::Toggles => Part::Toggles,
        }
    }
}

impl BenchArgs {
    pub fn request(&self) -> Request {
        Request {
            runs: self.runs,
            json: self.json,
            only: self.only.iter().copied().map(Part::from).collect(),
            no_tsv: self.no_tsv,
            repo: self.repo.clone(),
        }
    }
}

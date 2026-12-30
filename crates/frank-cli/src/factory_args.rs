use clap::{Subcommand, ValueEnum};

#[derive(Debug, Subcommand)]
pub enum FactoryCmd {
    /// Turn the factory on: many agents, and landing their work into this project. It needs a git
    /// project: it settles the check command and where finished work goes, and writes them to the
    /// project's settings file.
    On {
        /// The one shell line that checks the project, for example `cargo test`.
        #[arg(long, value_name = "CMD")]
        check: Option<String>,
        /// Where finished work goes: a local branch, or a pull request.
        #[arg(long, value_name = "WHERE")]
        finish: Option<Finish>,
        /// The branch finished work is merged into (finish branch), or the branch a pull request merges into.
        #[arg(long, value_name = "NAME")]
        branch: Option<String>,
        /// Take every guess and ask nothing, even on a terminal.
        #[arg(long)]
        yes: bool,
    },
    /// Turn the factory off. The project's answers stay in its settings file.
    Off,
    /// Print whether the factory is on, which file decides, and the answers it runs with.
    Status {
        /// Print one JSON object instead of the plain lines.
        #[arg(long)]
        json: bool,
    },
}

/// Where finished work goes. The wire names are `branch` and `pullRequest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Finish {
    Branch,
    #[value(name = "pull-request")]
    PullRequest,
}

impl Finish {
    /// The value the settings file holds for this choice.
    pub fn wire(self) -> &'static str {
        match self {
            Finish::Branch => "branch",
            Finish::PullRequest => "pullRequest",
        }
    }

    /// The choice a settings value names, `None` for any other text.
    pub fn from_wire(text: &str) -> Option<Self> {
        match text {
            "branch" => Some(Finish::Branch),
            "pullRequest" => Some(Finish::PullRequest),
            _ => None,
        }
    }
}

//! The `--prewalk` flag of a print run.

use clap::CommandFactory;
use clap::error::ErrorKind;

use crate::args::Args;

/// The `--prewalk` flag of a print run.
#[derive(Debug, clap::Args)]
pub struct PrewalkArgs {
    /// Start a print run on `prewalk.model` and hand over to the run's own model at the first edit.
    #[arg(long = "prewalk", conflicts_with = "plan_yolo")]
    pub prewalk: bool,
}

/// Refuses `--prewalk` outside a print run.
pub(crate) fn check(args: &Args, print_mode: bool) {
    if args.prewalk.prewalk && !print_mode {
        Args::command().error(ErrorKind::ArgumentConflict, "`--prewalk` needs a message or piped input").exit();
    }
}

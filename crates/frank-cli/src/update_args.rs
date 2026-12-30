use clap::Args;

/// Flags of `frank update`. Fetches `update.remote`/`update.branch`, builds it and installs it.
/// `--check`, `--list`, `--rollback` and `--covers` each run instead of an install.
#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Report whether the branch is ahead of the installed build, and change nothing.
    #[arg(long, conflicts_with_all = ["list", "rollback"])]
    pub check: bool,
    /// Print the builds kept under update.binDir/builds, newest install first: version, sha and install time. Changes nothing.
    #[arg(long, conflicts_with_all = ["rollback", "check"])]
    pub list: bool,
    /// Install the newest kept build, or the kept build whose SHA is given, through the same staged rename as an install; the build it replaces is kept too.
    #[arg(long, value_name = "SHA", num_args = 0..=1, conflicts_with = "check")]
    pub rollback: Option<Option<String>>,
    /// Exit 0 when no build input changed between BUILT and HEAD (the one test `frank update` uses), 1 when a build is needed,
    /// a dirty BUILT or a git error included. Prints nothing and changes nothing; tools/land-branch.sh asks it.
    #[arg(long, value_names = ["BUILT", "HEAD"], num_args = 2, conflicts_with_all = ["check", "list", "rollback"])]
    pub covers: Option<Vec<String>>,
    /// Build and install this commit instead of the head of the update branch (must be an ancestor of it).
    #[arg(long, value_name = "SHA", conflicts_with_all = ["check", "list", "rollback", "covers"])]
    pub sha: Option<String>,
}

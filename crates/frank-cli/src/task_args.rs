use clap::Args;

/// Arguments for `frank task`. One of `--isolation`, `--command` or a message is required, so a bare
/// `frank task` (or a bare `--keep`/`--bounded`) prints usage and exits 2 instead of allocating and
/// removing a lane. The explicit `#[group(skip)]` keeps clap from folding `keep` and `bounded` into
/// the group; the command-level group names the three args that count as work.
#[derive(Debug, Args)]
#[group(skip)]
#[command(group(clap::ArgGroup::new("task_work").required(true).multiple(true).args(["isolation", "command", "messages"])))]
pub struct TaskArgs {
    /// `status` prints the resolved backend; `auto` (default) or `apfs`, `rcopy`, `zfs`, `ssh`
    /// forces one.
    #[arg(long, value_name = "SPEC", default_value = "auto")]
    pub isolation: String,
    /// Leave the lane in place after the run.
    #[arg(long)]
    pub keep: bool,
    /// Use the bounded copy (`isolation.boundedExcludes`) instead of the backend's own clone.
    #[arg(long)]
    pub bounded: bool,
    /// Run this argv in the lane. Every argument after `--command` belongs to the argv, so
    /// `--command` comes last.
    #[arg(long, value_name = "ARGV", num_args = 1.., allow_hyphen_values = true)]
    pub command: Vec<String>,
    /// Message for `frank -p`, run in the lane when no `--command` is given.
    #[arg(value_name = "MESSAGE")]
    pub messages: Vec<String>,
}

use frank_loadbalance::disk::{reclaim_step, reserve_sum_kb};

/// The flags of `frank balance disk`: the figures build-slot.sh's disk floor and reclaim read.
#[derive(Debug, clap::Args)]
pub struct DiskArgs {
    /// Free space in kB.
    #[arg(long, value_name = "KB")]
    pub free_kb: u64,
    /// The disk floor in kB.
    #[arg(long, value_name = "KB")]
    pub floor_kb: u64,
    /// This claim's own reserve in kB.
    #[arg(long, value_name = "KB")]
    pub reserve_kb: u64,
    /// Each live held claim's reserve in kB; repeat for every held claim.
    #[arg(long, value_name = "KB")]
    pub held_kb: Vec<u64>,
    /// The free-space level in kB below which reclaim starts.
    #[arg(long, value_name = "KB")]
    pub reclaim_at_kb: u64,
    /// Whether a reclaim is already running; it continues until free rises above --reclaim-at-kb.
    #[arg(long)]
    pub reclaiming: bool,
}

/// Runs `frank balance disk`: prints `refuse`, `reclaim` or `ok`.
pub(crate) fn disk(args: &DiskArgs) -> Result<(), String> {
    let needed_kb = reserve_sum_kb(args.floor_kb, &args.held_kb, args.reserve_kb);
    let word = if args.free_kb < needed_kb {
        "refuse"
    } else if reclaim_step(args.free_kb, args.reclaim_at_kb, args.reclaiming) {
        "reclaim"
    } else {
        "ok"
    };
    println!("{word}");
    Ok(())
}

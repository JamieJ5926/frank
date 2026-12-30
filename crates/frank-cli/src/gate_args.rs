use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub enum GateArgs {
    /// One row per device: held and free slots, free disk, and load.
    Devices {
        /// Print one compact JSON object instead of the text rows.
        #[arg(long)]
        json: bool,
    },
}

//! The spill directory's sweep interval. `bash.spillSweepSecs` seconds apart, a thread of its own
//! removes the spill files and persisted results past the retention and size caps. The sweep
//! walks the directory, so it runs here and never on the LocalSet thread that writes a spill.
//! `frank-tool-api::spill` stays the one owner of what a sweep removes.

use std::sync::Arc;
use std::time::Duration;

use frank_runtime::runtime::setup::Setup;
use frank_tool_api::spill::{SpillConfig, sweep_spills};

/// Start the interval. The first sweep runs at start, then one every `bash.spillSweepSecs`
/// seconds. The sweep is best effort and prints nothing.
pub fn start(setup: Arc<Setup>) {
    let secs = setup.bash.spill_sweep_secs;
    let thread = std::thread::Builder::new()
        .name("frank-spill-sweep".to_owned())
        .spawn(move || {
            let scratch_dir = setup.agent_dir.join("scratch");
            let config = SpillConfig {
                spill_dir: setup.bash.spill_dir.clone(),
                spill_file_prefix: setup.bash.spill_file_prefix.clone(),
                spill_file_extension: setup.bash.spill_file_extension.clone(),
                spill_max_bytes: setup.bash.spill_max_bytes,
                spill_max_total_bytes: setup.bash.spill_max_total_bytes,
                spill_retain_secs: setup.bash.spill_retain_secs,
                spill_protect_secs: setup.bash.spill_protect_secs,
            };
            loop {
                sweep_spills(&config, &scratch_dir);
                std::thread::sleep(Duration::from_secs(secs));
            }
        });
    if let Err(error) = thread {
        eprintln!("frank-daemon: no thread to sweep spill files: {error}");
    }
}

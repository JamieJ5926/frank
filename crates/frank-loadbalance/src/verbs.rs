//! The one verb table `frank balance` prints.

/// The `frank balance probe` one-line help.
pub const PROBE_ABOUT: &str = "Print what build-slot's remote probe prints for DEST over ssh: `pause`, the four memory and load figures, or nothing when DEST cannot be reached.";

/// The `frank balance place` one-line help.
pub const PLACE_ABOUT: &str = "Print build-slot.sh's placement: for --cmd the machine of build.remote.machines with the most room, from a probe of each, or with figure flags the pure decision for one set of figures.";

/// The `frank balance disk` one-line help.
pub const DISK_ABOUT: &str = "Print build-slot.sh's disk decision: `refuse`, `reclaim` or `ok`. Pure; no ssh or probe.";

/// The `frank balance admit` one-line help.
pub const ADMIT_ABOUT: &str = "Print build-slot.sh's memory booking and admission as `key=value` lines, and with `--wait` queue for memory as the memory queue does.";

/// The `frank balance pause` one-line help.
pub const PAUSE_ABOUT: &str = "Stop new work on MACHINE until resumed, or until `--for` elapses.";

/// The `frank balance drain` one-line help.
pub const DRAIN_ABOUT: &str = "Stop new builds and lanes on MACHINE until resumed; running work finishes.";

/// The `frank balance shrink` one-line help.
pub const SHRINK_ABOUT: &str = "Reserve part of MACHINE's capacity for one holder.";

/// The `frank balance release` one-line help.
pub const RELEASE_ABOUT: &str = "Release the claim one holder holds, on the machine that holds it.";

/// The `frank balance resume` one-line help.
pub const RESUME_ABOUT: &str = "Clear MACHINE's pause, drain and every claim on it.";

/// The `balance` verbs, each with its one-line help, in the order the CLI lists them.
pub const VERBS: &[(&str, &str)] = &[("probe", PROBE_ABOUT), ("place", PLACE_ABOUT), ("disk", DISK_ABOUT), ("pause", PAUSE_ABOUT), ("drain", DRAIN_ABOUT), ("shrink", SHRINK_ABOUT), ("release", RELEASE_ABOUT), ("resume", RESUME_ABOUT), ("admit", ADMIT_ABOUT)];

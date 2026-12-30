//! The machine, host and process-log modules: the host sampler and its gate capacity, where a
//! tool's files and commands live (this machine or an ssh guest), the process log file, and the
//! lease a running process holds on the install generation it runs from.

pub use frank_fs::home_gone;
pub mod generation_lease;
pub mod host;
pub mod machine;
pub mod process_log;

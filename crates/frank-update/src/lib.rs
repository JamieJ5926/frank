//! The frank-update crate owns the binary update, the build queue and the
//! `frank build` and `frank update` commands, and `frank init`. It sits at L3
//! and is the home of the code lifted from frank-coding.
//! The modules below hold that code.

pub mod update;
pub(crate) mod generations;
pub use generations::is_staged_copy;
pub(crate) mod build_inputs;
pub mod build_queue;
pub mod build_cmd;
pub mod update_cmd;
pub mod uninstall;
pub mod init;
#[cfg(target_os = "macos")]
mod work_volume;

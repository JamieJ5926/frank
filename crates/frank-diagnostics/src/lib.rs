//! Diagnostics and reports: the renderers behind `frank doctor`, `status`, `usage`, `backup` and the
//! other slice O commands. Each report takes the caller's resolved values; the update engine, the
//! table renderer and the reply failure text come in through the `seams` and `table` traits, which
//! the CLI implements. Nothing here reads a settings file or the environment outside the reports
//! that name them.

pub mod backup;
pub(crate) mod backup_row;
pub(crate) mod capacity_tsv;
pub(crate) mod cold_row;
pub(crate) mod disk_map;
pub(crate) mod disk_rows;
pub mod doctor;
pub(crate) mod doctor_last_exit;
pub(crate) mod doctor_print;
pub(crate) mod doctor_peers;
pub(crate) mod doctor_placed;
pub mod isolation;
pub(crate) mod offdisk_row;
pub mod ps_table;
pub mod scratch;
pub mod seams;
pub mod silent_faults;
pub mod status;
pub mod status_facts;
pub mod status_milestone;
pub mod store_rows;
pub mod status_all;
mod status_all_tail;
mod status_asks;
mod status_fallbacks;
mod status_progress;
pub mod table;
pub mod ttft;
pub mod usage;
pub mod vault;

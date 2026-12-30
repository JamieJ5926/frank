//! L6 command surfaces: the read-only and small admin `frank` verbs (model, theme and role listings,
//! the seat table and profile commands) lifted from the old `frank-modes` crate.
//! Each module is one verb's text and its own parsing. The settings, runtime and loader state they
//! read comes from the lower crates; nothing here starts a daemon.

pub mod accounts;
mod brief_playbook;
pub mod approvals;
pub mod config_show;
mod config_show_row;
pub mod curation;
pub mod decide;
pub mod first_start;
pub mod judge;
pub mod list_models;
pub mod model_verbs;
pub mod list_themes;
pub mod login;
pub mod profile_cmd;
pub mod profile_edit;
pub mod provider_admin;
pub mod provider_models;
mod providers_d;
pub mod role_show;
mod role_skip;
pub mod role_switch;
pub mod role_table;
mod roots_cmd;
pub mod schedule_cmd;
pub mod seats;
pub mod table;

//! The generic gate. It runs the commands of a language profile file over the exact tree that lands.
//! It names no language tool: those words live in the profile (`profiles/*.toml`).

pub mod bounded;
pub mod change;
pub mod gate;
pub(crate) mod identity;
pub mod gate_steps;
pub mod git;
pub mod land;
pub mod profile;
pub mod project_land;
pub mod record;
pub mod refusal;
pub mod settings;
pub mod ledger;

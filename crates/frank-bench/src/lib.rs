//! The base agent's measuring runner: starts N agents in one process, on one thread, through the
//! scripted provider, and reports their live heap and the process's RSS and thread count. The
//! binary in `main.rs` is a thin wrapper over `run::run` and `run::render`.

pub mod admission;
pub mod alloc;
pub mod config;
pub mod measure;
pub mod provider;
pub mod run;

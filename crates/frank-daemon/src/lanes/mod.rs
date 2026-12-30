//! Lane lifecycle for the daemon: the RAII settle guard, the lanes-in-flight count, and the
//! roster as the wire rows `frank lane list` prints.

pub mod activity;
pub mod agent_tree;
pub mod external;
pub mod git_peer;
pub mod judge_flags;
pub mod outage;
pub mod refill;
mod refill_guard;
mod refill_hold;
mod refill_spend;
pub(crate) mod refill_switch;
pub mod revive;
pub mod runtime;
pub mod report_file;
pub mod settle;
pub(crate) mod settings_watch;
mod unit_seat;
mod worker_process;

pub use agent_tree::rows;
pub use external::lanes_in_flight;
pub use runtime::{DaemonLanes, LaneRuntime};
pub use settle::LaneSettle;

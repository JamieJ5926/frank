//! L4 agent runtime: the one session runtime object (`Chat`) that wires settings, loaded roles and
//! profiles, the prompt, generation, the lane and tool hosts, the judge and the RPC port together.
//! It implements the seams other crates name: `frank_tools_lanes::spawn_host::SpawnHost` and
//! `LaneHost`, `frank_session`'s `SpendGuard` on the spend gate, and `frank_rpc::port::RpcChat` on `Chat`.

pub mod ask;
// The read tool's image probe and attach and its text cut, re-exported so frank-headless reaches them
// through its allowed `frank-runtime` edge (layers.tsv).
pub use frank_fmt::truncate;
pub use frank_tools::image;
pub(crate) mod child_addr;
pub mod context_sections;
pub(crate) mod local_addr;
pub mod goal;
pub mod generation;
pub mod judge;
pub mod kb_map;
pub mod lane_socket_spawner;
pub mod live;
pub mod loaded;
pub mod loaded_root;
pub mod magic;
pub mod overrides;
pub mod panel;
pub mod playbook_reminder;
pub mod plan;
pub mod plan_wait;
pub mod profile_resume;
pub mod profile_table;
pub mod prompt;
mod python_tools;
pub mod relay;
pub mod replay;
pub mod rpc_port;
pub mod runtime;
pub mod secrets;
pub mod shared;
pub mod templates;
pub mod todo_reminder;
mod todo_start;
pub mod trust;
pub mod write_scope;

pub use lane_socket_spawner::SocketLanes;
pub use runtime::Chat;
/// The Landlock wrapper's hidden argv entry; a binary that runs a chat's tools calls it first in `main`.
pub use frank_sandbox::init_landlock_exec;
pub use frank_decision::tasks::{own_text, without_recall_block};

mod lane_host;
pub use lane_host::SessionServices;
mod spawn_host;
mod spend_guard;
pub mod tool_table;

/// Pins both shipped asset directories for a binary that reaches them only through this crate.
pub fn pin_shipped_dirs() {
    frank_fs::assets::pin_shipped_dir();
    frank_theme::chat_theme::pin_shipped_dir();
}

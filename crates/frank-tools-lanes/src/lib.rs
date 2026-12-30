//! The multi-agent and workflow tools: `task` (spawn, adopt, revive, wait on and read back the
//! lanes it starts), `yield` (the lane's report and its landing claim), `board`, `hub`, `ask`,
//! `wait` and `vibe`, with the message store (`msg`) they share and the empty-lane check.
//! Lifted from `frank-coding` at cd5a1377ec8. The run's services reach these tools through
//! `ToolHost::handles`, and the runtime that builds a run supplies them.

pub mod answers;
pub mod empty_lane;
pub mod host;
pub mod judge;
pub mod msg;
pub mod spawn_host;
pub mod tools;

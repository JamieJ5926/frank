//! The `frank lane` verbs: list, show, board, cancel, spawn, send, wait, revive, move, services, the board calls
//! and the where-it-runs line. Lifted from the old frank-modes slice at cd5a1377ec8 (`lane_cmd`,
//! `lane_out`, `where_runs`, and the reattach helpers the verbs share from `held`). The
//! chat is a seam: `chat_view::ChatView` is implemented by the chat, and the verbs take it as a
//! parameter. The rest of the old held turn is the chat's and is not lifted here.

pub mod chat_view;
pub mod experiment_report;
pub mod lane_cmd;
pub mod lane_forget;
pub mod lane_move;
pub mod lane_services;
pub mod lane_out;
mod lane_page;
mod lane_spawn_brief;
mod held;
pub mod revive_cmd;
pub mod where_runs;
mod workflow_tally;

//! The chat screen behind bare `frank`: the terminal loop (`app`), the model (`state`), the input
//! buffer (`input`), the chat's key actions and their bindings (`keymap`), key ids (`keys`), the
//! resolved preferences (`prefs`), the config-to-look copy (`look_map`), the slash-command table
//! (`commands`), and the one client the scene calls (`remote`, which lives in frank-chat-remote
//! with the daemon the session lives on), the `/model` and `/thinking` handlers (`cmd_model`), the
//! `/new` and `/resume` handlers (`cmd_session`), the `/settings` picker (`cmd_settings`), the `/mcp`, `/accounts`,
//! `/usage`, `/seats` and `/login` reports (`cmd_info`), the binary-refresh state machine
//! (`refresh`), the dead-terminal watcher its close is bounded by (`hangup`), the repeating
//! `/loop` prompt (`loop_mode`) and the bounded `/goal` rounds (`goal_mode`).

pub mod app;
mod bash;
mod child_nav;
mod cmd_context;
mod cmd_daemon;
mod cmd_info;
mod cmd_model;
mod cmd_profile;
mod cmd_session;
mod cmd_session_headers;
mod cmd_theme;
mod cmd_tree;
pub mod commands;
pub mod fx_map;
mod goal_mode;
pub mod hangup;
mod journal_watch;
mod look_watch;
mod loop_mode;
pub(crate) mod progress_look;
mod quit_confirm;
pub mod tab_mode;

pub use frank_chat_input::{keymap, keys};
pub use frank_chat_remote::env;
pub use frank_chat_remote::remote;
pub use frank_chat_state::{
    add_provider_prompt, annotate, arrow_target, cmd_settings, cmd_studio, home, hub_view, input, look_map, prefs,
    prompt_log, refresh, state, task_tail, tree_rows,
};

pub use app::run_chat;

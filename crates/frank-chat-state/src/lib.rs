//! The chat's model (W4 of docs/chat-lift.md): the `ChatState` and its sub-states (`state`), the
//! annotate, command-settings, studio, home, hub, prompt-log, task-tail, refresh, look, prefs and
//! tree-row modules that the state reads. The chat program (`frank-chat`) re-exports these at the
//! paths it used before the split.

pub mod add_provider_prompt;
pub mod annotate;
pub mod arrow_target;
pub mod cmd_settings;
pub mod cmd_model;
pub mod cmd_studio;
pub mod home;
pub mod input;
pub mod hub_view;
pub mod look_map;
pub mod prefs;
pub mod prompt_log;
pub mod refresh;
pub mod state;
pub mod studio;
pub mod task_tail;
pub mod tree_rows;

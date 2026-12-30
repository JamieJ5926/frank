//! Named chat themes: the chat look, from TOML files of look values.
//!
//! The default theme (`assets/themes/default.toml`, embedded) sets every look value, so it is the
//! base. The theme the `theme` settings key names applies over it: a built-in from
//! `assets/themes/`, then a user file at `<agent_dir>/themes/<name>.toml`, which wins without a
//! rebuild. A theme file holds look keys only, so it cannot rebind keys or set the chat's
//! preferences, which are settings keys and the keybindings file.
//!
//! The look's vocabulary is `frank_chat_look::ChatLook`, one flat struct that serde reads.
//! This module holds the parts: `themes` is the built-in themes and the name a choice draws with,
//! `look` the task card's token format, `keys` the theme-file key a field has, and `load` layers the
//! files and reads them into the look.

mod keys;
mod load;
mod look;
mod themes;

pub use frank_chat_look::{ChatLook as Look, FxColour, TextWord};
pub use keys::theme_key;
pub use load::{
    RunLook, check_progress_values, hold_run_look, reject_moved_keys, resolve_chat,
    resolve_chat_lenient, resolve_run_chat, resolve_run_chat_lenient, theme_file_keys,
};
pub use look::task_token_format;
pub use themes::{
    AUTO_THEME, TaskLook, built_in_look, default_look, default_task_look, pin_shipped_dir,
    set_light_background, theme_dir, theme_name, theme_names, theme_path,
};

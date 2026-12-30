//! The chat's key actions: one row per `Action` in `keymap`, the canonical spelling of each key id
//! in `keys`, and the resolver that reads `<agent dir>/keybindings.toml`. The crate has no runtime
//! dependency; it holds the key cluster the chat reads, and nothing else.

pub mod keymap;
pub mod keys;

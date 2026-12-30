//! The per-process overrides a command line sets once: `--theme`, `--profile` and `--config`. Each lives in a process-wide slot that is written at startup and read by the
//! settings loaders; none is ever written back to a file.

use super::SettingsOverlay;
use super::chat::TuiMode;
use anyhow::{Context, Result};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Locks one override slot. A poisoned lock still yields its value.
fn lock_slot<T>(slot: &'static Mutex<T>) -> MutexGuard<'static, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The `--theme` override: set once from the command line, applied to the shown layer by
/// `apply_theme_override`, and never written back to a file.
static THEME_OVERRIDE: Mutex<Option<String>> = Mutex::new(None);

/// The `--tui-mode` override: set once from the command line and read by the chat's settings. It is
/// never written back to a file.
static TUI_MODE_OVERRIDE: Mutex<Option<TuiMode>> = Mutex::new(None);

/// The `--profile` override: set once from the command line, read by `Setup::load_in` as the
/// process's profile, and never written back to a file.
static PROFILE_OVERRIDE: Mutex<Option<String>> = Mutex::new(None);

/// Sets the `--profile` override that every `Setup` this process loads starts from: `flag`, else
/// the variable `profileEnv` names in `app.toml`. A blank value counts as no override. The command
/// line calls this once.
pub fn set_profile_override(flag: Option<String>) -> Result<()> {
    let name = match flag {
        Some(name) => Some(name),
        None => std::env::var(profile_env()?).ok(),
    };
    *profile_override_lock() = name.filter(|name| !name.trim().is_empty());
    Ok(())
}

/// `profileEnv`, without building the whole app document, which the settings check before every
/// command has already built and checked. As `frank_config::app::version_agent_dir` does: with no
/// `FRANK_APP_CONFIG` only the embedded `app.toml` above its first table header is parsed, so
/// `profileEnv` must stay above that header. With the variable set the file loads as before.
fn profile_env() -> Result<String> {
    if std::env::var_os("FRANK_APP_CONFIG").is_some() {
        return Ok(frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?.profile_env);
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Key {
        profile_env: String,
    }
    let text = frank_config::app::APP_TOML;
    let head = text.split_once("\n[").map_or(text, |(head, _)| head);
    let key: Key = toml::from_str(head).context("parsing assets/config/app.toml")?;
    Ok(key.profile_env)
}

/// The `--profile` override, or `None` when the command line and the profile variable gave none.
pub fn profile_override() -> Option<String> {
    profile_override_lock().clone()
}

fn profile_override_lock() -> MutexGuard<'static, Option<String>> {
    lock_slot(&PROFILE_OVERRIDE)
}

/// The `--config` overlay: read once from the command line's file, applied by
/// `apply_run_overrides`, and never written back to a file.
static CONFIG_OVERRIDE: Mutex<Option<SettingsOverlay>> = Mutex::new(None);

/// Sets the `--theme` override that `apply_theme_override` applies. The command line calls this once.
pub fn set_theme_override(name: Option<String>) {
    *theme_override_lock() = name;
}

/// Reads `path` as the `--config` overlay and holds it for `apply_run_overrides`. The command
/// line calls this once, before any settings load, so a bad file fails the run before it starts.
pub fn set_config_override(path: Option<&Path>) -> Result<()> {
    let overlay = match path {
        Some(path) => Some(SettingsOverlay::read(path)?),
        None => None,
    };
    *config_override_lock() = overlay;
    Ok(())
}

/// The `--config` overlay, or `None` when the command line gave no `--config`.
pub fn config_override() -> Option<SettingsOverlay> {
    config_override_lock().clone()
}

fn config_override_lock() -> MutexGuard<'static, Option<SettingsOverlay>> {
    lock_slot(&CONFIG_OVERRIDE)
}

/// The `--theme` override, or `None` when the command line gave no `--theme`.
pub fn theme_override() -> Option<String> {
    theme_override_lock().clone()
}

fn theme_override_lock() -> MutexGuard<'static, Option<String>> {
    lock_slot(&THEME_OVERRIDE)
}

/// Sets the `--tui-mode` override. The command line calls this once.
pub fn set_tui_mode_override(mode: Option<TuiMode>) {
    *tui_mode_override_lock() = mode;
}

/// The `--tui-mode` override, or `None` when the command line gave no `--tui-mode`. Read by
/// `apply_run_overrides`.
pub(super) fn tui_mode_override() -> Option<TuiMode> {
    *tui_mode_override_lock()
}

fn tui_mode_override_lock() -> MutexGuard<'static, Option<TuiMode>> {
    lock_slot(&TUI_MODE_OVERRIDE)
}

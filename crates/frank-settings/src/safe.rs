//! The safe floor: a run that reads no settings file and no profile folder.
//!
//! `frank --safe` engages [`Floor::Slim`]: built-in settings defaults and the `slim` profile the seed
//! directory holds. `--safe --last-good` engages [`Floor::LastGood`]: the same defaults, and the profile
//! frozen in `state/last-good-profile` by the last launch that came up clean. The floor is chosen
//! once per process, before any settings load, and every loader that reads a user file asks
//! [`active`] first, so no file can stop a safe run.
//!
//! The floor is engaged by `frank --safe` in the client and by `frank daemon start --safe` in the
//! daemon (`frank-daemon` `serve`). A safe daemon also resumes no lane at start, and writes no pause
//! marker for that: its lanes stay revivable.
//!
//! The record is written the way `durable_write` writes every state file, and the same selection
//! serialises to the same bytes, so recording a launch twice leaves one unchanged file.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use frank_ai::accounts::{AccountCredential, AccountRow};
use frank_ai::catalog::{ModelRow, ProviderRow};
use frank_loader::profile::{
    DEFAULT_PROFILE, LAST_GOOD_FILE, LastGood, Profiles, SAFE_PROFILE, Selected,
};

use frank_fs::durable_write::durable_write;

/// The error a safe run returns when no `--model` and no settings default name a model, and no
/// login account's provider has a `defaultModel`.
pub const NO_SAFE_MODEL: &str = "frank --safe found no model: no login account has a default model; run `frank login anthropic` or pass --model <provider/id>, as in `frank --safe --model <provider/id>`";

/// Which profile a safe run uses.
#[derive(Debug, Clone)]
pub enum Floor {
    /// The `slim` profile the seed directory holds.
    Slim,
    /// The profile the last clean launch recorded.
    LastGood(LastGood),
}

static FLOOR: OnceLock<Floor> = OnceLock::new();

impl Floor {
    /// The floor `--safe` asks for. `last_good` reads the record under `agent_dir`.
    pub fn choose(last_good: bool, agent_dir: &Path) -> Result<Self> {
        if !last_good {
            return Ok(Self::Slim);
        }
        let path = agent_dir.join(LAST_GOOD_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => bail!(
                "--last-good: no last-good profile is recorded at {}: launch frank normally once, \
                 or use --safe alone",
                path.display()
            ),
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        let record = LastGood::parse(&text)
            .map_err(|reason| anyhow::anyhow!("--last-good: {}: {reason}", path.display()))?;
        Ok(Self::LastGood(record))
    }

    /// The one line a safe run prints to say what it is running.
    pub fn line(&self) -> String {
        match self {
            Self::Slim => format!(
                "safe mode: built-in settings; the `{SAFE_PROFILE}` profile when the seed has it, \
                 else the `{DEFAULT_PROFILE}` profile or an empty one; settings files and profile \
                 folders are ignored"
            ),
            Self::LastGood(record) => format!(
                "safe mode: built-in settings and the last-good profile `{}` ({}); \
                 settings files and profile folders are ignored",
                record.name,
                &record.sha256[..12]
            ),
        }
    }

    /// Chooses the floor for this process's agent directory, engages it, and returns it. This is
    /// the one call `--safe` makes, before any settings load.
    pub fn start(last_good: bool) -> Result<Self> {
        let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?;
        let floor = Self::choose(last_good, &frank_config::app::process_agent_dir(&app)?)?;
        engage(floor.clone());
        Ok(floor)
    }

    fn selected(&self, seed: &Path) -> Selected {
        match self {
            Self::Slim => Profiles::seed(seed).select(SAFE_PROFILE),
            Self::LastGood(record) => record.selected(),
        }
    }
}

/// Fixes the floor for this process. The first call wins, so engaging twice changes nothing.
pub fn engage(floor: Floor) {
    let _ = FLOOR.set(floor);
}

/// True when this process runs on the safe floor.
pub fn active() -> bool {
    FLOOR.get().is_some()
}

/// True when this process runs on the last-good floor.
pub fn last_good() -> bool {
    matches!(FLOOR.get(), Some(Floor::LastGood(_)))
}

/// The profile the safe floor selects, or `None` when this is a normal run.
pub fn selected(seed: &Path) -> Option<Selected> {
    FLOOR.get().map(|floor| floor.selected(seed))
}

/// Records `selected` as the last good profile under `agent_dir`. Returns whether the file changed:
/// the same profile recorded again rewrites nothing. A profile that came up with diagnostics is
/// not good and is never recorded.
pub fn record(agent_dir: &Path, selected: &Selected) -> Result<bool> {
    if !selected.diagnostics.is_empty() {
        return Ok(false);
    }
    let path: PathBuf = agent_dir.join(LAST_GOOD_FILE);
    let text = LastGood::of(selected).to_toml();
    if std::fs::read_to_string(&path).is_ok_and(|held| held == text) {
        return Ok(false);
    }
    durable_write(&path, text.as_bytes())?;
    Ok(true)
}

/// The model a safe run starts on when no `--model` names one: the default model of the first
/// login account that reads accounts.toml logins (`Oauth`), in `accounts` order, whose provider is
/// not in `disabled` and has a `defaultModel` with a matching row in `rows`. `None` when no login
/// account qualifies.
pub fn login_model(
    accounts: &[AccountRow],
    providers: &[ProviderRow],
    rows: &[ModelRow],
    disabled: &[String],
) -> Option<ModelRow> {
    accounts
        .iter()
        .filter(|account| matches!(account.credential, AccountCredential::Oauth { .. }))
        .filter(|account| !disabled.contains(&account.provider))
        .find_map(|account| {
            let id = providers
                .iter()
                .find(|provider| provider.id == account.provider)?
                .default_model
                .as_deref()?;
            rows.iter()
                .find(|row| row.model.provider == account.provider && row.model.id == id)
                .cloned()
        })
}


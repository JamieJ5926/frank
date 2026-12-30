//! The secret rules one session masks with (L3): the values behind `secrets.envNames` (from the
//! process environment and the session directory's env files), the
//! credential shapes in `assets/config/secrets-patterns.toml`, the user's extra patterns, and the
//! per-install placeholder key. The obfuscator itself is `frank_agent::secrets`.
//!
//! Source: reference repository `packages/coding-agent/src/secrets/index.ts` @ 4a780a40cd. Reshaped: the
//! entries come from `[secrets]` settings and the built-in shapes file rather than `secrets.yml`,
//! and the key lives in the agent directory the caller names.

use std::path::Path;

use anyhow::{Context, Result};
use frank_agent::secrets::{SecretKey, SecretPattern, Secrets, env_values};
use serde::Deserialize;

use frank_settings;

const PATTERNS_TOML: &str = include_str!("../assets/config/secrets-patterns.toml");

#[derive(Deserialize)]
struct PatternFile {
    patterns: Vec<PatternRow>,
}

#[derive(Deserialize)]
struct PatternRow {
    name: String,
    regex: String,
}

/// The rules a session masks with, or `None` when `secrets.enabled` is off. `cwd` is the
/// session's working directory, whose env files are masked too.
pub fn for_session(
    config: &frank_settings::secrets::SecretsSettings,
    agent_dir: &Path,
    cwd: &Path,
) -> Result<Option<Secrets>> {
    if !config.enabled {
        return Ok(None);
    }
    let values = env_values(&config.env_names, config.min_length, std::env::vars());
    let built_in = built_in()?;
    let patterns: Vec<SecretPattern> = config
        .patterns
        .iter()
        .map(|regex| SecretPattern {
            label: None,
            regex: regex.clone(),
        })
        .collect();
    let key = SecretKey::load_or_create(&agent_dir.join(&config.key_file))?;
    let secrets = Secrets::new(&values, &built_in, &patterns, config.min_length, key)?;
    Ok(Some(secrets.with_env_files(
        cwd,
        &config.env_names,
        config.min_length,
    )))
}

/// The credential shapes every session masks when `secrets.enabled` is on.
fn built_in() -> Result<Vec<SecretPattern>> {
    let file: PatternFile =
        toml::from_str(PATTERNS_TOML).context("parsing assets/config/secrets-patterns.toml")?;
    Ok(file
        .patterns
        .into_iter()
        .map(|row| SecretPattern {
            label: Some(row.name),
            regex: row.regex,
        })
        .collect())
}

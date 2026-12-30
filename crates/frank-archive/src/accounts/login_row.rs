//! Writes one `accounts.toml` row: an OAuth login, or a provider key held in the login keychain.
//! The row is appended to the file's text, so every byte the file held before is kept.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Adds the `[accounts.<label>]` row for an OAuth login to `<agent_dir>/accounts.toml`, creating the
/// file when it is missing, and returns the file's path. A label that already has this `oauthFile`
/// is left as it is. A label that has a different `oauthFile` fails and nothing is written.
pub fn upsert_account(
    agent_dir: &Path,
    label: &str,
    provider: &str,
    oauth_file: &str,
) -> Result<PathBuf> {
    let path = super::file_path(agent_dir)?;
    let (text, table) = read(&path)?;
    if let Some(row) = row(&table, label) {
        let current = row.get("oauthFile").and_then(toml::Value::as_str);
        if current == Some(oauth_file) {
            return Ok(path);
        }
        bail!(
            "account '{label}' in {} already has oauthFile {}; pass --label with another name to add this login",
            path.display(),
            current.unwrap_or("unset")
        );
    }
    append(
        &path,
        text,
        &format!(
            "[accounts.{}]\nprovider = {}\noauthFile = {}\n",
            table_key(label),
            quoted(provider),
            quoted(oauth_file)
        ),
    )
}

/// Adds or replaces the `[accounts.<label>]` row that reads its key from the environment variable
/// `var` (`keyEnv`) in `<agent_dir>/accounts.toml`, creating the file when it is missing, and returns
/// the file's path. No key is a parameter and none reaches the file. A row that already reads `var`
/// is left as it is. A row that holds a key this tool wrote (`storedKey`, another `keyEnv`, or the
/// keychain command Frank wrote in its old form) gets `keyEnv` in its place, and the returned name says
/// which source was replaced. A row with any other credential, a hand-written `credentialCommand` among
/// them, fails and nothing is written, so no command the person wrote is deleted.
pub fn upsert_env_account(
    agent_dir: &Path,
    label: &str,
    provider: &str,
    var: &str,
) -> Result<(PathBuf, Option<&'static str>)> {
    let path = super::file_path(agent_dir)?;
    let (text, table) = read(&path)?;
    if let Some(row) = row(&table, label) {
        if row.get("keyEnv").and_then(toml::Value::as_str) == Some(var) {
            return Ok((path, None));
        }
        let argv: Vec<&str> = row
            .get("credentialCommand")
            .and_then(toml::Value::as_array)
            .map(|argv| argv.iter().filter_map(toml::Value::as_str).collect())
            .unwrap_or_default();
        let replaced = if row.get("storedKey").is_some() {
            "storedKey"
        } else if row.get("keyEnv").is_some() {
            "keyEnv"
        } else if argv.len() > 3 && owned_by_key(&argv, argv[3]) {
            "credentialCommand"
        } else {
            bail!(
                "account '{label}' in {} already has a different credential; give this provider another name",
                path.display()
            );
        };
        return Ok((
            replace_key_source(&path, &text, label, "keyEnv", var)?,
            Some(replaced),
        ));
    }
    let path = append(
        &path,
        text,
        &format!(
            "[accounts.{}]\nprovider = {}\nkeyEnv = {}\n",
            table_key(label),
            quoted(provider),
            quoted(var)
        ),
    )?;
    Ok((path, None))
}

/// Whether the `[accounts.<label>]` row reads its key from an environment variable (`keyEnv`). `false` when
/// the row or the file is missing. Such a row holds no key store item, so removing it needs no key store.
pub fn env_row(agent_dir: &Path, label: &str) -> Result<bool> {
    let path = super::file_path(agent_dir)?;
    let (_, table) = read(&path)?;
    Ok(row(&table, label).is_some_and(|row| row.get("keyEnv").is_some()))
}

/// The `security` argv that older adds wrote as a row's `credentialCommand`. New rows hold
/// `storedKey`; this argv only lets `rm` and the conflict check recognise rows already on disk.
fn key_credential(key_env: &str) -> Vec<String> {
    [
        "security",
        "find-generic-password",
        "-a",
        key_env,
        "-s",
        "frank",
        "-w",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

/// Adds the `[accounts.<label>]` row that draws its key from the login keychain to
/// `<agent_dir>/accounts.toml`, creating the file when it is missing, and returns the file's path.
/// No key material is a parameter and none reaches the file: `key_env` only names the keychain
/// item. A label that already carries that same command is left as it is. A label that has any
/// other content fails and nothing is written, because overwriting another provider's credential
/// would silently break it.
pub fn upsert_key_account(
    agent_dir: &Path,
    label: &str,
    provider: &str,
    key_env: &str,
) -> Result<PathBuf> {
    let path = super::file_path(agent_dir)?;
    let (text, table) = read(&path)?;
    if key_row_present(&path, &table, label, key_env)? {
        let stored = row(&table, label)
            .and_then(|row| row.get("storedKey"))
            .and_then(toml::Value::as_str)
            == Some(key_env);
        if stored {
            return Ok(path);
        }
        // A legacy or environment row for this key: rewrite it to the storedKey form in place, so its other fields survive.
        return replace_key_source(&path, &text, label, "storedKey", key_env);
    }
    append(
        &path,
        text,
        &format!(
            "[accounts.{}]\nprovider = {}\nstoredKey = {}\n",
            table_key(label),
            quoted(provider),
            quoted(key_env)
        ),
    )
}

/// Rewrites the `[accounts.<label>]` row so its key source is `field` set to `value`: the other key
/// sources it held (`credentialCommand`, `storedKey`, `keyEnv`) are removed, while every other field
/// keeps its place. The file is written once, so a failed write leaves the row as it was.
fn replace_key_source(
    path: &Path,
    text: &str,
    label: &str,
    field: &str,
    value: &str,
) -> Result<PathBuf> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let accounts = doc
        .get_mut("accounts")
        .and_then(toml_edit::Item::as_table_like_mut)
        .with_context(|| format!("no [accounts] table in {}", path.display()))?;
    let row = accounts
        .get_mut(label)
        .and_then(toml_edit::Item::as_table_like_mut)
        .with_context(|| format!("account '{label}' in {} is not a table", path.display()))?;
    for old in ["credentialCommand", "storedKey", "keyEnv"] {
        if old != field {
            row.remove(old);
        }
    }
    row.insert(field, toml_edit::value(value));
    frank_fs::durable_write::durable_write(path, doc.to_string().as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path.to_path_buf())
}

/// Fails, writing nothing, when `label` already holds a credential other than the key `key_env`
/// names. A caller that writes a key first runs this before the write, so a conflict leaves no key
/// behind.
pub fn check_key_account(agent_dir: &Path, label: &str, key_env: &str) -> Result<()> {
    let path = super::file_path(agent_dir)?;
    let (_, table) = read(&path)?;
    key_row_present(&path, &table, label, key_env).map(|_| ())
}

/// Removes the `[accounts.<label>]` table from `<agent_dir>/accounts.toml`, keeping every other
/// table, when its credential is the key `key_env` names. A row with another credential fails and
/// stays in place. Returns whether a row was removed; a missing file or label removes nothing.
pub fn remove_account(agent_dir: &Path, label: &str, key_env: &str) -> Result<bool> {
    let path = super::file_path(agent_dir)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let Some(accounts) = doc
        .get_mut("accounts")
        .and_then(toml_edit::Item::as_table_mut)
    else {
        return Ok(false);
    };
    let Some(row) = accounts.get(label) else {
        return Ok(false);
    };
    let stored = row.get("storedKey").and_then(toml_edit::Item::as_str) == Some(key_env);
    let legacy = row
        .get("credentialCommand")
        .and_then(toml_edit::Item::as_array)
        .is_some_and(|argv| {
            let argv: Vec<&str> = argv.iter().filter_map(toml_edit::Value::as_str).collect();
            owned_by_key(&argv, key_env)
        });
    // An environment row holds no keychain item, so removing it deletes nothing but the row.
    let owned = stored || legacy || row.get("keyEnv").is_some();
    if !owned {
        bail!(
            "account row '{label}' in {} holds a credential other than {key_env}; left it in place",
            path.display()
        );
    }
    let removed = accounts.remove(label).is_some();
    if removed {
        frank_fs::durable_write::durable_write(&path, doc.to_string().as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(removed)
}

/// Whether a row other than `label` still holds the key `key_env` names, so removing this provider
/// must keep the key. A missing file has no rows and so no other user.
pub fn key_used_elsewhere(agent_dir: &Path, label: &str, key_env: &str) -> Result<bool> {
    let path = super::file_path(agent_dir)?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let Some(accounts) = doc.get("accounts").and_then(toml_edit::Item::as_table) else {
        return Ok(false);
    };
    Ok(accounts.iter().filter(|(name, _)| *name != label).any(|(_, row)| {
        row.get("storedKey").and_then(toml_edit::Item::as_str) == Some(key_env)
            || row
                .get("credentialCommand")
                .and_then(toml_edit::Item::as_array)
                .is_some_and(|argv| {
                    let argv: Vec<&str> = argv.iter().filter_map(toml_edit::Value::as_str).collect();
                    owned_by_key(&argv, key_env)
                })
    }))
}

/// Whether a credential argv is the one `key_credential` builds for `key_env`, with or without the
/// keychain file that rows written before the keychain move carry after it.
fn owned_by_key(argv: &[&str], key_env: &str) -> bool {
    let prefix = key_credential(key_env);
    (argv.len() == prefix.len() || argv.len() == prefix.len() + 1)
        && argv
            .iter()
            .zip(prefix.iter())
            .all(|(arg, want)| *arg == want.as_str())
}

/// Whether `label` already holds exactly the key `key_env` names. Fails when it holds another
/// credential, so the caller never overwrites it.
fn key_row_present(
    path: &Path,
    table: &toml::Table,
    label: &str,
    key_env: &str,
) -> Result<bool> {
    let Some(row) = row(table, label) else {
        return Ok(false);
    };
    if row.get("storedKey").and_then(toml::Value::as_str) == Some(key_env) {
        return Ok(true);
    }
    // An environment row holds a key of its own, which the stored key replaces.
    if row.get("keyEnv").is_some() {
        return Ok(true);
    }
    let current: Vec<&str> = row
        .get("credentialCommand")
        .and_then(toml::Value::as_array)
        .map(|argv| argv.iter().filter_map(toml::Value::as_str).collect())
        .unwrap_or_default();
    if owned_by_key(&current, key_env) {
        return Ok(true);
    }
    bail!(
        "account '{label}' in {} already has a different credential; give this provider another name",
        path.display()
    )
}

/// The file's text and its parsed tables. A missing file is empty text and no tables.
fn read(path: &Path) -> Result<(String, toml::Table)> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let table = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok((text, table))
}

/// The `[accounts.<label>]` table, when the file already holds one.
fn row<'a>(table: &'a toml::Table, label: &str) -> Option<&'a toml::Value> {
    table
        .get("accounts")
        .and_then(toml::Value::as_table)
        .and_then(|accounts| accounts.get(label))
}

/// Appends `row` after `text`, keeping every byte it holds, and writes the file whole.
fn append(path: &Path, mut text: String, row: &str) -> Result<PathBuf> {
    if !text.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push('\n');
    }
    text.push_str(row);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    frank_fs::durable_write::durable_write(path, text.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path.to_path_buf())
}

/// The label as a TOML table key: bare when every character allows it, quoted otherwise.
fn table_key(label: &str) -> String {
    let bare = !label.is_empty()
        && label
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    if bare {
        label.to_owned()
    } else {
        quoted(label)
    }
}

/// `text` as a TOML basic string, with its escapes.
fn quoted(text: &str) -> String {
    toml::Value::String(text.to_owned()).to_string()
}

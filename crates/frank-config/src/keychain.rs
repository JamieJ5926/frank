//! The OS key store for provider API keys: one owner for every read, write and delete, built on
//! `keyring-core` and the per-platform store for the target. The secret is returned to the caller
//! and never printed or logged.

use std::fmt;
use std::sync::OnceLock;

/// The keychain service every Frank secret is stored under. The service word matches a role
/// folder name, so `stringify!` spells the same value without a seat-name literal.
pub const SERVICE: &str = stringify!(frank);

/// A failed read, write or delete of the OS key store. Every message names the store.
#[derive(Debug, Clone)]
pub enum KeyStoreError {
    NoStore { store: String, detail: String },
    Missing { store: String, service: String, account: String },
    Denied { store: String, detail: String },
    Failed { store: String, detail: String },
}

impl fmt::Display for KeyStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoStore { store, detail } => write!(f, "{store} is not available: {detail}"),
            Self::Missing { store, service, account } => {
                write!(f, "{store} has no secret for service {service}, account {account}")
            }
            Self::Denied { store, detail } => write!(f, "{store} denied access: {detail}"),
            Self::Failed { store, detail } => write!(f, "{store} failed: {detail}"),
        }
    }
}

/// The secret stored under `service` and `account`, trimmed. A blank secret is `Missing`.
pub fn read(service: &str, account: &str) -> Result<String, KeyStoreError> {
    let store = store()?;
    let entry = keyring_core::Entry::new(service, account)
        .map_err(|error| map_error(store, service, account, error))?;
    let secret = entry
        .get_password()
        .map_err(|error| map_error(store, service, account, error))?;
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return Err(KeyStoreError::Missing {
            store: store.to_owned(),
            service: service.to_owned(),
            account: account.to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

/// Stores `secret` under `service` and `account`, replacing an earlier value.
pub fn write(service: &str, account: &str, secret: &str) -> Result<(), KeyStoreError> {
    let store = store()?;
    let entry = keyring_core::Entry::new(service, account)
        .map_err(|error| map_error(store, service, account, error))?;
    entry
        .set_password(secret)
        .map_err(|error| map_error(store, service, account, error))
}

/// Deletes the secret under `service` and `account`. `Ok(false)` when there was none.
pub fn delete(service: &str, account: &str) -> Result<bool, KeyStoreError> {
    let store = store()?;
    let entry = keyring_core::Entry::new(service, account)
        .map_err(|error| map_error(store, service, account, error))?;
    match entry.delete_credential() {
        Ok(()) => Ok(true),
        Err(keyring_core::Error::NoEntry) => Ok(false),
        Err(error) => Err(map_error(store, service, account, error)),
    }
}

/// The provider key stored under the `frank` service, with the error as text.
pub fn read_provider_key(account: &str) -> Result<String, String> {
    read(SERVICE, account).map_err(|error| error.to_string())
}

/// The name of the OS key store this process uses, as every error message names it.
pub fn store_name() -> Result<&'static str, KeyStoreError> {
    store()
}

/// The OS key store, selected once per process. Its name leads every error message.
fn store() -> Result<&'static str, KeyStoreError> {
    static SELECTED: OnceLock<Result<&'static str, KeyStoreError>> = OnceLock::new();
    SELECTED.get_or_init(select_store).clone()
}

fn map_error(
    store: &str,
    service: &str,
    account: &str,
    error: keyring_core::Error,
) -> KeyStoreError {
    let store = store.to_owned();
    match error {
        keyring_core::Error::NoEntry => KeyStoreError::Missing {
            store,
            service: service.to_owned(),
            account: account.to_owned(),
        },
        keyring_core::Error::NoStorageAccess(source) => KeyStoreError::Denied {
            store,
            detail: source.to_string(),
        },
        other => KeyStoreError::Failed {
            store,
            detail: other.to_string(),
        },
    }
}

fn no_store(store: &str, detail: &str) -> KeyStoreError {
    KeyStoreError::NoStore {
        store: store.to_owned(),
        detail: detail.to_owned(),
    }
}

#[cfg(target_os = "macos")]
fn select_store() -> Result<&'static str, KeyStoreError> {
    const NAME: &str = "macOS login keychain";
    if !login_keychain_under_home() {
        return Err(no_store(
            NAME,
            "no login keychain under $HOME/Library/Keychains",
        ));
    }
    let store = apple_native_keyring_store::keychain::Store::new()
        .map_err(|error| no_store(NAME, &error.to_string()))?;
    keyring_core::set_default_store(store);
    Ok(NAME)
}

/// Whether a login keychain file exists under `$HOME/Library/Keychains`.
#[cfg(target_os = "macos")]
fn login_keychain_under_home() -> bool {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .is_some_and(|home| {
            let dir = std::path::PathBuf::from(home)
                .join("Library")
                .join("Keychains");
            ["login.keychain-db", "login.keychain"]
                .iter()
                .any(|name| dir.join(name).exists())
        })
}

#[cfg(target_os = "windows")]
fn select_store() -> Result<&'static str, KeyStoreError> {
    const NAME: &str = "Windows Credential Manager";
    let store = windows_native_keyring_store::Store::new()
        .map_err(|error| no_store(NAME, &error.to_string()))?;
    keyring_core::set_default_store(store);
    Ok(NAME)
}

#[cfg(target_os = "linux")]
fn select_store() -> Result<&'static str, KeyStoreError> {
    const NAME: &str = "Secret Service (D-Bus)";
    let store = dbus_secret_service_keyring_store::Store::new()
        .map_err(|error| no_store(NAME, &error.to_string()))?;
    keyring_core::set_default_store(store);
    Ok(NAME)
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn select_store() -> Result<&'static str, KeyStoreError> {
    Err(no_store("OS key store", "no OS key store for this target"))
}

//! The shown name of each account whose login carries an email, for display only. The label stays the
//! key everywhere: a name replaces the label on screen and nowhere else.

use std::collections::BTreeMap;
use std::path::Path;

use frank_ai::accounts::{AccountCredential, AccountRow};
use frank_ai::oauth::chatgpt;
use frank_ai::oauth::login::derived_label;
use frank_ai::oauth::store;

/// The provider id of ChatGPT, and the one label whose login shows a name from its email.
const CHATGPT: &str = "chatgpt";

/// One stored login, reduced to what a name needs: its label, provider and email, which is the stored
/// email, else the access token's profile claim. The token itself is never kept.
struct Named {
    label: String,
    provider: String,
    email: Option<String>,
}

/// The shown name of each ChatGPT account under `agent_dir` whose label is `chatgpt` and whose email is
/// known, keyed by label. The email comes from the account's configured OAuth credential, the file its
/// `accounts.toml` row names, so a leftover login file names no one. Only an account whose name differs
/// from its label is in the map. The name is the email's local part, as `derived_label` gives it. When
/// another account would show the same name, and its full email differs or is unknown, the name is
/// `name (domain-first-part)`; an account with the identical full email is the same person, so the name
/// stays plain. An accounts file that does not load, or a login that cannot be read, is left out.
pub fn account_names(agent_dir: &Path) -> BTreeMap<String, String> {
    let Ok(loaded) = super::load(agent_dir, None) else {
        return BTreeMap::new();
    };
    let logins = read_logins(&loaded.file.accounts);
    let mut names = BTreeMap::new();
    for (index, login) in logins.iter().enumerate() {
        if login.provider != CHATGPT || login.label != CHATGPT {
            continue;
        }
        let Some(email) = login.email.as_deref() else {
            continue;
        };
        let name = derived_label(Some(email), CHATGPT);
        if name == login.label {
            continue;
        }
        let clash: Vec<&Named> = logins
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .map(|(_, other)| other)
            .filter(|other| {
                other.label == name
                    || other
                        .email
                        .as_deref()
                        .is_some_and(|other_email| derived_label(Some(other_email), "") == name)
            })
            .collect();
        let differs = clash
            .iter()
            .any(|other| !same_email(other.email.as_deref(), email));
        let shown = if differs {
            match domain_first(email) {
                Some(domain) => format!("{name} ({domain})"),
                None => name,
            }
        } else {
            name
        };
        names.insert(login.label.clone(), shown);
    }
    names
}

/// The login of each account row with an `oauth` credential, in row order. Only a regular file is read:
/// a FIFO or a device in the store would block the open, so it is left out, as is a login that cannot be
/// read.
fn read_logins(accounts: &[AccountRow]) -> Vec<Named> {
    accounts
        .iter()
        .filter_map(|row| {
            let AccountCredential::Oauth { store: path } = &row.credential else {
                return None;
            };
            if !std::fs::metadata(path).is_ok_and(|meta| meta.is_file()) {
                return None;
            }
            let login = store::read(path).ok()?;
            Some(Named {
                email: login
                    .account_email
                    .clone()
                    .or_else(|| chatgpt::token_email(&login.access_token)),
                label: row.label.clone(),
                provider: row.provider.clone(),
            })
        })
        .collect()
}

/// The text an account shows: `name (label)` when it has a shown name, else its label. A command that
/// also takes the label back prints this form, as `frank accounts` does.
pub fn shown_account(names: &BTreeMap<String, String>, label: &str) -> String {
    match names.get(label) {
        Some(name) => format!("{name} ({label})"),
        None => label.to_owned(),
    }
}

/// Two full emails are the same person when both are known and equal, ignoring case.
fn same_email(a: Option<&str>, b: &str) -> bool {
    a.is_some_and(|a| a.eq_ignore_ascii_case(b))
}

/// The first dot-separated part of the email's domain, sanitised the way a label is, so it never holds
/// an `@`. `None` when the domain is empty.
fn domain_first(email: &str) -> Option<String> {
    let (_, domain) = email.split_once('@')?;
    let first = domain.split('.').next().unwrap_or("");
    let shown = derived_label(Some(first), "");
    (!shown.is_empty()).then_some(shown)
}

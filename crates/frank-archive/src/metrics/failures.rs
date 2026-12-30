//! Which providers' requests are failing now, and which accounts a provider has now. The daemon's
//! panel feed and the chat's own index read both take them from here.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Result;
use frank_panel_wire::RequestFailure;
use rusqlite::{Connection, Row, params};

use crate::metrics::schema;

/// The `(provider, label)` of every account there is now.
pub type HeldAccounts = BTreeSet<(String, String)>;

/// The accounts of `accounts.toml` and the logins of the `authDir` setting.
pub fn held_accounts(agent_dir: &Path, auth_dir: Option<&str>) -> Result<HeldAccounts> {
    let loaded = crate::accounts::load(agent_dir, crate::accounts::auth_dir(auth_dir))?;
    Ok(loaded
        .file
        .accounts
        .into_iter()
        .map(|account| (account.provider, account.label))
        .collect())
}

/// Whether a row keyed `account` still counts: an empty key names no account, so it always does.
pub fn is_held(held: &HeldAccounts, provider: &str, account: &str) -> bool {
    account.is_empty() || held.contains(&(provider.to_owned(), account.to_owned()))
}

/// One row per `(provider, account)` whose newest finished request failed on the account's own
/// account: the `held` accounts, and each provider's requests sent with no account.
/// A provider with a held account has no account-less row: it now sends with an account.
pub fn request_failures(conn: &Connection, held: &HeldAccounts) -> Result<Vec<RequestFailure>> {
    let mut failures = Vec::new();
    let mut newest = conn.prepare(
        "SELECT outcome, http_status, error_class FROM call \
         WHERE account = ?1 AND provider = ?2 AND copied = 0 AND outcome IN ('ok','error') \
         ORDER BY ts_ms DESC, rowid DESC LIMIT 1",
    )?;
    for (provider, account) in held {
        let mut rows = newest.query(params![account, provider])?;
        if let Some(row) = rows.next()?
            && let Some(reason) = account_failure(row, 0)?
        {
            failures.push(RequestFailure {
                provider: provider.clone(),
                account: Some(account.clone()),
                reason,
            });
        }
    }
    // A skip-scan of the partial index `call_keyless`: seek each next provider, then its newest row.
    // Every read repeats the index's three terms so that it applies. Without the hint the planner
    // takes `call_account` and walks every such row. A read-only connection can see a file that has
    // no `call_keyless` yet, where the hint would not prepare.
    let index = if schema::index_exists(conn, "call_keyless")? {
        "INDEXED BY call_keyless"
    } else {
        ""
    };
    let mut keyless = conn.prepare(&format!(
        "WITH RECURSIVE p(provider) AS ( \
           SELECT min(provider) FROM call {index} \
           WHERE account IS NULL AND copied = 0 AND outcome IN ('ok','error') \
           UNION ALL \
           SELECT (SELECT min(provider) FROM call {index} WHERE provider > p.provider \
             AND account IS NULL AND copied = 0 AND outcome IN ('ok','error')) \
           FROM p WHERE p.provider IS NOT NULL) \
         SELECT c.provider, c.outcome, c.http_status, c.error_class \
         FROM p CROSS JOIN call c ON c.rowid = ( \
           SELECT rowid FROM call {index} WHERE provider = p.provider \
             AND account IS NULL AND copied = 0 AND outcome IN ('ok','error') \
           ORDER BY ts_ms DESC, rowid DESC LIMIT 1)"
    ))?;
    let mut rows = keyless.query([])?;
    while let Some(row) = rows.next()? {
        let provider: String = row.get(0)?;
        if held.iter().any(|(held_provider, _)| *held_provider == provider) {
            continue;
        }
        if let Some(reason) = account_failure(row, 1)? {
            failures.push(RequestFailure {
                provider,
                account: None,
                reason,
            });
        }
    }
    Ok(failures)
}

/// The status and reason of the request in `row`, whose `outcome`, `http_status` and `error_class`
/// columns start at `first`, when it failed and the failure is the account's own: a spent limit, a
/// rate limit or a refused login. A success, or a server, transport or client error, gives `None`.
fn account_failure(row: &Row<'_>, first: usize) -> rusqlite::Result<Option<String>> {
    if row.get::<_, String>(first)? != "error" {
        return Ok(None);
    }
    let reason = match row.get::<_, Option<String>>(first + 2)?.as_deref() {
        Some("limit") => "limit used up",
        Some("rateLimited") => "rate limited",
        Some("unauthorized") => "login refused",
        _ => return Ok(None),
    };
    Ok(Some(match row.get::<_, Option<i64>>(first + 1)? {
        Some(status) => format!("{status} {reason}"),
        None => reason.to_owned(),
    }))
}

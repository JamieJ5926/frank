//! A provider's remaining balance, read from its account endpoint. A catalog row opts in with a
//! `balance` descriptor; the poll in frank-archive calls `fetch_balance` for each account that
//! turned the reading on.

use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value;

use crate::endpoint;

/// How a provider reports its balance: one GET under the row's `baseUrl`, and the dot path to the
/// remaining amount in the JSON body.
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BalanceSpec {
    /// The GET path appended to the provider row's `baseUrl`, such as `/user/balance`.
    pub path: String,
    /// The header that carries the key, such as `Authorization`.
    pub auth_header: String,
    /// The text before the key in that header, such as `Bearer `.
    pub auth_prefix: String,
    /// The dot path to the remaining amount, a number or a numeric string, such as
    /// `balance_infos.0.total_balance`. A segment is an object key, or an index into an array.
    pub json_path: String,
    pub unit: BalanceUnit,
}

#[derive(Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum BalanceUnit {
    Usd,
    Tokens,
}

/// The remaining amount at `spec.json_path` in `body`. Errors name the path and never the body.
pub fn parse_balance(body: &str, spec: &BalanceSpec) -> Result<f64> {
    let json: Value = serde_json::from_str(body).with_context(|| {
        format!(
            "balance response is not JSON (reading '{}')",
            spec.json_path
        )
    })?;
    let mut at = &json;
    for segment in spec.json_path.split('.') {
        at = match at {
            Value::Object(map) => map.get(segment),
            Value::Array(items) => segment.parse::<usize>().ok().and_then(|i| items.get(i)),
            _ => None,
        }
        .ok_or_else(|| anyhow!("balance response has no '{}'", spec.json_path))?;
    }
    match at {
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| anyhow!("balance at '{}' is not a finite number", spec.json_path)),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .with_context(|| format!("balance at '{}' is not a number", spec.json_path)),
        _ => bail!("balance at '{}' is not a number", spec.json_path),
    }
}

/// GET `spec.path` under `base_url` with the key in `spec.auth_header`, and the remaining amount.
/// The request fails when it has not answered within `timeout`.
pub async fn fetch_balance(
    base_url: &str,
    spec: &BalanceSpec,
    key: &str,
    timeout: Duration,
) -> Result<f64> {
    let url = format!("{base_url}{}", spec.path);
    let response = endpoint::client()
        .get(&url)
        .timeout(timeout)
        .header(
            spec.auth_header.as_str(),
            format!("{}{key}", spec.auth_prefix),
        )
        .header("Accept", "application/json")
        .send()
        .await
        .context("balance request failed")?;
    let status = response.status();
    if !status.is_success() {
        bail!("balance failed: HTTP {status}");
    }
    let body = response
        .text()
        .await
        .context("balance response could not be read")?;
    parse_balance(&body, spec)
}


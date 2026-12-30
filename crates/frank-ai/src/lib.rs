//! L1 provider API: model catalog, credentials, the provider stream, and the message transforms
//! a request runs first. A transient provider failure retries with backoff, see `retry`.

pub mod accounts;
pub mod balance;
pub mod cache;
pub mod call;
pub mod catalog;
mod catalog_user;
mod credential_env;
pub mod credentials;
pub mod endpoint;
pub mod idle;
mod image_strip;
pub mod loop_guard;
pub mod oauth;
pub mod openai_completions;
mod openai_responses;
pub mod output_cap;
pub mod provider;
pub mod registry;
pub mod relay;
pub mod retry;
pub mod sse;
pub mod stream;
pub mod transform;
pub mod wire;

pub use reqwest;

use std::time::SystemTime;

use anyhow::{Context, Result};

/// Unix milliseconds now. A token expiry cannot fall back to 0, because 0 reads as 1970 and would
/// call every stored token expired.
pub(crate) fn now_ms_signed() -> Result<i64> {
    let span =
        frank_types::since_epoch(SystemTime::now()).context("the system clock is before 1970")?;
    i64::try_from(span.as_millis()).context("the system clock is out of range")
}

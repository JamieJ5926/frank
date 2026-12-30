//! Prompt receipt: the sha256 of each assembled prompt block and of the posted request body.
//! Source: earlier Frank/crates/frank_session/src/receipt.rs (receipt types, `ReceiptVerdict`,
//! and the `compare` order). The donor's `ts_rs::TS` exports are not carried: this crate has no
//! ts-rs dependency.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The kind of a prompt block the receipt covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PartKind {
    Role,
    Brief,
    Skill,
    Context,
    Tools,
    Other,
}

impl PartKind {
    /// The kind a system-prompt section of `name` is hashed as, so a receipt part and the block it
    /// covers share one name. `prompt::build` names the sections it emits.
    pub fn of_section(name: &str) -> PartKind {
        match name {
            "preamble" => PartKind::Role,
            "tools" => PartKind::Tools,
            "rules" => PartKind::Brief,
            "skills" => PartKind::Skill,
            "docs" | "project_context" | "cwd" => PartKind::Context,
            _ => PartKind::Other,
        }
    }
}

/// One hashed prompt block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiptPart {
    pub kind: PartKind,
    pub source_id: String,
    pub sha256: String,
    pub bytes: u64,
}

/// The hashes of one assembled prompt and of the body posted for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptReceipt {
    pub run_id: String,
    pub parts: Vec<ReceiptPart>,
    pub posted_body_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_trace_id: Option<String>,
}

/// Whether a receipt matches the body the proxy saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "camelCase")]
pub enum ReceiptVerdict {
    Match,
    Diverge { posted: String, proxy: String },
    TraceAbsent,
    ProxyBodyAbsent,
}

/// Hashes each `(kind, source_id, block)` part and the posted body into a receipt with no proxy
/// trace attached yet.
pub fn receipt(run_id: &str, parts: &[(PartKind, &str, &str)], posted_body: &str) -> PromptReceipt {
    PromptReceipt {
        run_id: run_id.to_owned(),
        parts: parts
            .iter()
            .map(|(kind, source_id, block)| ReceiptPart {
                kind: *kind,
                source_id: (*source_id).to_owned(),
                sha256: sha256_hex(block.as_bytes()),
                bytes: block.len() as u64,
            })
            .collect(),
        posted_body_sha256: sha256_hex(posted_body.as_bytes()),
        proxy_trace_id: None,
    }
}

/// Compares a receipt's posted-body hash with the body the proxy recorded. A receipt with no
/// proxy trace is `TraceAbsent`; a missing proxy body is `ProxyBodyAbsent`.
pub fn compare(receipt: &PromptReceipt, proxy_body: Option<&str>) -> ReceiptVerdict {
    if receipt.proxy_trace_id.is_none() {
        return ReceiptVerdict::TraceAbsent;
    }
    if receipt.posted_body_sha256.is_empty() {
        return ReceiptVerdict::ProxyBodyAbsent;
    }
    let Some(proxy_body) = proxy_body else {
        return ReceiptVerdict::ProxyBodyAbsent;
    };
    let proxy = sha256_hex(proxy_body.as_bytes());
    if proxy == receipt.posted_body_sha256 {
        ReceiptVerdict::Match
    } else {
        ReceiptVerdict::Diverge {
            posted: receipt.posted_body_sha256.clone(),
            proxy,
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

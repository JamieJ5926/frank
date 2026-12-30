//! Pairing protocol: a sender who is not allowed gets one code, and the code expires.
//!
//! Source: the upstream channel pairing doc, lines 26-30 (code length, alphabet, the 1 h expiry and the
//! 3 pending cap). These are fixed by the protocol, so they are constants, not settings.

use serde::{Deserialize, Serialize};

use crate::Sender;

pub const PAIRING_TTL_MS: u64 = 3_600_000;
pub const PAIRING_MAX_PENDING: usize = 3;
pub const PAIRING_CODE_LEN: usize = 8;

const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// Eight bytes give eight characters. Each byte picks one of 32 letters, so no 0, O, 1 or I.
pub fn pairing_code(bytes: &[u8; PAIRING_CODE_LEN]) -> String {
    bytes
        .iter()
        .map(|b| char::from(ALPHABET[usize::from(b % 32)]))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingRequest {
    pub code: String,
    pub sender: Sender,
    pub created_ms: u64,
}

impl PairingRequest {
    pub fn new(code: String, sender: Sender, created_ms: u64) -> Self {
        Self {
            code,
            sender,
            created_ms,
        }
    }

    pub fn is_live(&self, now_ms: u64) -> bool {
        now_ms < self.created_ms.saturating_add(PAIRING_TTL_MS)
    }
}


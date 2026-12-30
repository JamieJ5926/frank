//! PKCE (RFC 7636) and the anti-CSRF `state` of a loopback login. Two logins use this: a provider
//! login (`login`, `claude`) and an MCP server's OAuth (`frank-mcp` `mcp::oauth`).

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use sha2::{Digest, Sha256};

/// The PKCE verifier and its S256 challenge. The verifier is 96 random bytes, which encode to 128
/// URL-safe characters, the length RFC 7636 allows at its maximum.
pub fn pkce() -> (String, String) {
    let mut bytes = [0u8; 96];
    rand::thread_rng().fill_bytes(&mut bytes);
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

/// The anti-CSRF `state` the callback must echo back.
pub fn state() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

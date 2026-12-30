//! FNV-1a, the hash behind every derived name Frank writes: an inbox file, a snapshot directory, a
//! socket path, a build record, a supervisor spec, a rollup revision, an MCP tool name and a ZFS
//! dataset suffix.
//!
//! One owner, so the offset basis and the prime cannot drift between those callers: the 64-bit
//! constants appear once here, private, and the 32-bit ones beside them. FNV-1a is used rather than a
//! cryptographic hash because none of these names is a security boundary and a stable, dependency
//! free function keeps them identical across Rust versions and processes.
//!
//! Source: in-tree `crates/frank-coding/src/supervisor.rs` (the `Fnv` struct, now `Fnv1a64`) and the
//! hand-rolled copies in `frank-coding` and `frank-rpc`; the algorithm is Fowler, Noll and Vo's
//! FNV-1a with the standard 32-bit and 64-bit offset basis and prime.

/// FNV-1a's 32-bit offset basis.
const OFFSET_BASIS_32: u32 = 0x811c_9dc5;
/// FNV-1a's 32-bit prime.
const PRIME_32: u32 = 0x0100_0193;
/// FNV-1a's 64-bit offset basis.
const OFFSET_BASIS_64: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a's 64-bit prime.
const PRIME_64: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a over `bytes`, 32 bits wide.
pub fn fnv1a_32(bytes: &[u8]) -> u32 {
    bytes.iter().fold(OFFSET_BASIS_32, |hash, &byte| {
        (hash ^ u32::from(byte)).wrapping_mul(PRIME_32)
    })
}

/// Streaming form of `fnv1a_32`: the same bytes written in pieces give the same result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fnv1a32(u32);

impl Default for Fnv1a32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Fnv1a32 {
    /// A hash at the offset basis.
    pub fn new() -> Self {
        Self(OFFSET_BASIS_32)
    }

    /// Every byte written so far.
    pub fn finish(&self) -> u32 {
        self.0
    }
}

impl std::io::Write for Fnv1a32 {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = buf.iter().fold(self.0, |hash, &byte| {
            (hash ^ u32::from(byte)).wrapping_mul(PRIME_32)
        });
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// FNV-1a over `bytes`, 64 bits wide.
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    fnv1a_64_seeded(OFFSET_BASIS_64, bytes)
}

/// FNV-1a over `bytes`, 64 bits wide, continuing from `seed` instead of the offset basis. Two
/// lengths of one value hashed under two seeds give two independent results.
pub fn fnv1a_64_seeded(seed: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(seed, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(PRIME_64)
    })
}

/// The cache-routing digest of one conversation: the FNV-1a 64-bit hash of its session id.
/// Session ids are UUIDv7s already sent on other routes, so this is routing stability, not
/// secrecy: one session sends one key on every turn, retry and resume, and another session
/// sends a different one. A chat that saves nothing (`None`) has no identity to digest and
/// gets no key.
pub fn prompt_cache_key(session_id: Option<&str>) -> Option<u64> {
    session_id.map(|id| fnv1a_64(id.as_bytes()))
}

/// A 64-bit FNV-1a built from fields rather than one byte slice. Each variable-length field is
/// prefixed with its length, so two different field lists never feed the same bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fnv1a64(u64);

impl Default for Fnv1a64 {
    fn default() -> Self {
        Self::new()
    }
}

impl Fnv1a64 {
    /// A hash at the offset basis.
    pub fn new() -> Self {
        Self(OFFSET_BASIS_64)
    }

    /// Add `bytes` as they are.
    pub fn absorb(&mut self, bytes: &[u8]) {
        self.0 = fnv1a_64_seeded(self.0, bytes);
    }

    /// Add `value` as its little-endian bytes: a fixed-width field.
    pub fn number(&mut self, value: u64) {
        self.absorb(&value.to_le_bytes());
    }

    /// Add `bytes` behind their length: a variable-length field.
    pub fn field(&mut self, bytes: &[u8]) {
        self.number(bytes.len() as u64);
        self.absorb(bytes);
    }

    /// Every byte absorbed so far.
    pub fn finish(&self) -> u64 {
        self.0
    }
}

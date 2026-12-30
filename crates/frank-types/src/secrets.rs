//! Secret-masking values shared by the settings and the obfuscator.

/// The shortest secret a rule masks. A shorter value would redact ordinary words.
pub const DEFAULT_MIN_LENGTH: usize = 8;

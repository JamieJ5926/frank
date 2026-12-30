//! The `ps` to `pgrep` rewrite: the command shapes the sandbox maps, and the `pgrep` pattern each
//! one becomes. Moved out of `lib.rs` to keep that file under its size baseline.

/// The `pgrep -fl` pattern for a `ps` shape, or `None` when the command is not one of the mapped
/// shapes.
pub(crate) fn ps_pattern(command: &str) -> Option<&str> {
    // Only blanks separate words, so a newline or other control byte stays inside a word that no
    // shape maps; a command boundary is never rewritten.
    let words: Vec<&str> = command
        .split([' ', '\t'])
        .filter(|word| !word.is_empty())
        .collect();
    match words.as_slice() {
        [program] if is_ps(program) => Some("."),
        [program, flag] if is_ps(program) && matches!(*flag, "aux" | "-ef") => Some("."),
        ["ps", "aux" | "-ef", "|", "grep", pattern] if is_plain_word(pattern) => Some(pattern),
        _ => None,
    }
}

fn is_ps(program: &str) -> bool {
    matches!(program, "ps" | "/bin/ps")
}

/// A word `pgrep` reads as the pattern and not as an option.
fn is_plain_word(word: &str) -> bool {
    !word.is_empty()
        && !word.starts_with('-')
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

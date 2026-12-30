/// Single-quotes one word for a POSIX shell: `don't` becomes `'don'\''t'`.
pub fn shell_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

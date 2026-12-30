//! The key a snake_case field has in a theme or settings file.

/// The key a snake_case field has in a theme or settings file: its name in camelCase.
pub fn theme_key(field: &str) -> String {
    let mut key = String::with_capacity(field.len());
    let mut upper = false;
    for ch in field.chars() {
        if ch == '_' {
            upper = true;
        } else if upper {
            key.extend(ch.to_uppercase());
            upper = false;
        } else {
            key.push(ch);
        }
    }
    key
}

use crate::env_allowed;

/// Expands `$VAR` and `${VAR}` in one value, leaving `$$` as a literal `$`.
pub(crate) fn expand(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        let Some(dollar) = rest.find('$') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..dollar]);
        index += dollar;
        if index + 1 >= text.len() {
            out.push('$');
            index += 1;
            continue;
        }
        match bytes[index + 1] {
            b'$' => {
                out.push('$');
                index += 2;
            }
            b'!' => {
                out.push('!');
                index += 2;
            }
            b'{' => {
                let tail = &text[index + 2..];
                match tail.find('}') {
                    None => {
                        out.push('$');
                        index += 1;
                    }
                    Some(close) => {
                        let name = &tail[..close];
                        if !is_ident(name) {
                            out.push_str(&text[index..index + 2 + close + 1]);
                        } else {
                            match binding(name) {
                                Some(value) => out.push_str(&value),
                                None => return String::new(),
                            }
                        }
                        index += 2 + close + 1;
                    }
                }
            }
            byte if byte.is_ascii_alphabetic() || byte == b'_' => {
                let tail = &bytes[index + 1..];
                let mut length = 0;
                while length < tail.len()
                    && (tail[length].is_ascii_alphanumeric() || tail[length] == b'_')
                {
                    length += 1;
                }
                match binding(&text[index + 1..index + 1 + length]) {
                    Some(value) => out.push_str(&value),
                    None => return String::new(),
                }
                index += 1 + length;
            }
            _ => {
                out.push('$');
                index += 1;
            }
        }
    }
    out
}

/// `${NAME}` identifier: ASCII letters, digits and underscores, never starting with a digit.
fn is_ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    name.chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// The value a `$VAR` binding expands to, or `None` when the name is refused or unset.
fn binding(name: &str) -> Option<String> {
    if !env_allowed(name) {
        return None;
    }
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

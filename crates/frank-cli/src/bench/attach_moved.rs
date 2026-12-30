/// The bytes of a pty stream with every escape sequence dropped, so a styled label reads as text.
pub(super) fn printable(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let Some(&byte) = rest.first() {
        if byte != 0x1b {
            out.push(byte);
            rest = &rest[1..];
            continue;
        }
        rest = &rest[1..];
        match rest.first() {
            Some(b'[') => {
                rest = &rest[1..];
                while let Some(&byte) = rest.first() {
                    rest = &rest[1..];
                    if (0x40..=0x7e).contains(&byte) {
                        break;
                    }
                }
            }
            Some(b']') => {
                rest = &rest[1..];
                while let Some(&byte) = rest.first() {
                    rest = &rest[1..];
                    if byte == 0x07 {
                        break;
                    }
                    if byte == 0x1b && rest.first() == Some(&b'\\') {
                        rest = &rest[1..];
                        break;
                    }
                }
            }
            Some(_) => rest = &rest[1..],
            None => break,
        }
    }
    out
}

pub(super) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return !haystack.is_empty();
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

//! The body excerpt a `<mail-pointer>` row and the panel's inbox rows show.

/// The opening of a `<mail-pointer>` closing tag; a body carrying one is stripped before the fold.
const POINTER_CLOSE: &str = "</mail-pointer";

/// The body's first `chars` characters with whitespace runs folded to one space, `…` when cut. The
/// closing tag is stripped before the cut, so the excerpt can never end a `<mail-pointer>` early.
pub fn excerpt(body: &str, chars: usize) -> String {
    if chars == 0 {
        return String::new();
    }
    // Stripping is a fixpoint of removing every closing tag, and a removal can pull text back past
    // characters already folded, so this fast path is only for a body with no tag to strip.
    if body.contains(POINTER_CLOSE) {
        return excerpt_stripped(body, chars);
    }
    let mut out =
        String::with_capacity(body.len().min(chars.saturating_mul(4).saturating_add(4)));
    let mut pending_space = false;
    let mut count = 0usize;
    for c in body.chars() {
        if c.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if count == chars {
            out.push('…');
            return out;
        }
        if pending_space {
            out.push(' ');
            count += 1;
            pending_space = false;
            if count == chars {
                out.push('…');
                return out;
            }
        }
        out.push(c);
        count += 1;
    }
    out
}

/// `excerpt` for a body that contains a closing tag: strip every tag, repeat while one remains.
fn excerpt_stripped(body: &str, chars: usize) -> String {
    let mut stripped = body.to_owned();
    while stripped.contains(POINTER_CLOSE) {
        stripped = stripped.replace(POINTER_CLOSE, "");
    }
    let folded = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.chars().count() <= chars {
        return folded;
    }
    let mut cut: String = folded.chars().take(chars).collect();
    cut.push('…');
    cut
}

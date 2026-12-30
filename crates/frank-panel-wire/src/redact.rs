//! Url redaction for the panel rows that show a url.

/// A url as a panel row may show it: no userinfo, no query and no fragment, so a key carried in
/// the url never reaches a row. The scheme, host and path stay.
///
/// The userinfo is the text before the last `@` of the authority. The authority starts at the first
/// `//` (or slash pair mixing `/` and `\`) that has no slash or `@` before it, which covers
/// `jdbc:postgresql://u:p@h`. Failing that, it starts after leading whitespace, an optional valid
/// `scheme:` that a slash follows, and any run of slashes. It ends at the first `/`. The userinfo is dropped in every such
/// form, so `//u:p@h`, `/u:p@h`, `https:u:p@h`, ` https://u:p@h` and `https:\/\/u:p@h` all lose it.
/// The output is never longer than the input. A url with no `@` is returned as it was written, minus
/// its query and fragment.
///
/// Not promised: a secret in the path (`https://h/v1/key`), a secret in the query or fragment
/// beyond the cut, and a percent-encoded `%40` standing for `@` when there is no literal `@`,
/// because then the authority has no userinfo to drop.
pub fn redact_url(url: &str) -> String {
    let bare = url.split(['?', '#']).next().unwrap_or_default();
    let body = bare.trim_start();
    let lead = &bare[..bare.len() - body.len()];
    let (run_start, authority_start) = authority_start(body);
    let head = &body[..run_start];
    let run = &body[run_start..authority_start];
    let authority_end = body[authority_start..]
        .find('/')
        .map_or(body.len(), |i| authority_start + i);
    let authority = &body[authority_start..authority_end];
    let Some(at) = authority.rfind('@') else {
        return bare.to_owned();
    };
    // A scheme is only read where a slash follows it, so a scheme always has a slash run, and that
    // run is written back as the `//` a url names its authority with.
    let kept_slashes = if head.is_empty() { run } else { "//" };
    format!(
        "{lead}{head}{kept_slashes}{}{}",
        &authority[at + 1..],
        &body[authority_end..]
    )
}

/// Where the authority of `body` starts, as the byte index where the slash run before it begins
/// and the index just after that run.
fn authority_start(body: &str) -> (usize, usize) {
    let bytes = body.as_bytes();
    let is_slash = |b: &u8| *b == b'/' || *b == b'\\';
    let pair = (0..bytes.len().saturating_sub(1))
        .find(|&i| is_slash(&bytes[i]) && is_slash(&bytes[i + 1]));
    let run_start = match pair {
        Some(i) if !body[..i].contains(['/', '\\', '@']) => i,
        _ => body
            .split_once(':')
            // A scheme is followed by a slash; `sk-live:x@h` has a username where a scheme would be.
            .filter(|(scheme, after)| {
                is_scheme(scheme) && after.starts_with(['/', '\\'])
            })
            .map_or(0, |(scheme, _)| scheme.len() + 1),
    };
    let run_end = run_start + bytes[run_start..].iter().take_while(|b| is_slash(b)).count();
    (run_start, run_end)
}

/// Whether `text` is a url scheme: an ASCII letter, then letters, digits, `+`, `-` or `.`.
fn is_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

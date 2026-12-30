//! The `cat -A` to `cat -et` rewrite. BSD `cat` has no `-A`. A strict reader picks out the option
//! words of real `cat` commands; a command it cannot read is left as written.

use std::ffi::OsStr;
use std::ops::Range;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// The macOS system `cat`, the one program this rewrite is for.
const SYSTEM_CAT: &str = "/bin/cat";

/// `command` with the `-A` of each macOS `cat` spelled `et`, or `None` when nothing changes. `path`
/// is the `PATH` the command will run with.
pub(crate) fn rewrite(command: &str, path: Option<&OsStr>, cwd: &Path) -> Option<String> {
    let mut edits = cat_edits(command)?;
    if edits.is_empty() {
        return None;
    }
    if edits.iter().any(|(_, bare)| *bare) && !path.is_some_and(|path| is_system_cat(path, cwd)) {
        edits.retain(|(_, bare)| !bare);
    }
    if edits.is_empty() || !system_cat_refuses_a() {
        return None;
    }
    let mut out = command.to_owned();
    // Last first, so the earlier ranges stay valid.
    for (range, _) in edits.into_iter().rev() {
        let word = command[range.clone()].replace('A', "et");
        out.replace_range(range, &word);
    }
    Some(out)
}

/// Whether the first executable `cat` on `path` is `SYSTEM_CAT`.
fn is_system_cat(path: &OsStr, cwd: &Path) -> bool {
    std::env::split_paths(path)
        .map(|dir| cwd.join(dir).join("cat"))
        .find(|candidate| crate::is_executable_file(candidate))
        .and_then(|cat| cat.canonicalize().ok())
        .is_some_and(|cat| cat == Path::new(SYSTEM_CAT))
}

fn system_cat_refuses_a() -> bool {
    static REFUSES: OnceLock<bool> = OnceLock::new();
    *REFUSES.get_or_init(|| {
        Command::new(SYSTEM_CAT)
            .arg("-A")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| !status.success())
    })
}

/// The ranges of the option words that hold an `A`, each with whether its command is a bare `cat`
/// (looked up on `PATH`). `None` when any part of the command is outside what this reads.
fn cat_edits(command: &str) -> Option<Vec<(Range<usize>, bool)>> {
    let bytes = command.as_bytes();
    let mut edits = Vec::new();
    // The edits of the current `cat`'s option run, dropped if a later option is not one of its own.
    let mut run: Vec<(Range<usize>, bool)> = Vec::new();
    // `Some(bare)` while the words read are still the leading options of a `cat`.
    let mut cat = None;
    let mut at_start = true;
    let mut empty = true;
    let mut i = 0;
    while i < bytes.len() {
        let next = bytes.get(i + 1).copied();
        match bytes[i] {
            b' ' | b'\t' => i += 1,
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'&' if next == Some(b'>') => {
                if bytes.get(i + 2) == Some(&b'>') {
                    return None;
                }
                edits.append(&mut run);
                (cat, at_start, empty) = (None, false, false);
                i += 2;
            }
            b'<' | b'>' => {
                let len = match (bytes[i], next) {
                    (b'<', Some(b'<' | b'&' | b'>')) | (b'>', Some(b'|')) => return None,
                    (b'>', Some(b'>')) => 2,
                    (b'>', Some(b'&')) if bytes.get(i + 2).is_some_and(u8::is_ascii_digit) => 2,
                    (b'>', Some(b'&')) => return None,
                    _ => 1,
                };
                edits.append(&mut run);
                (cat, at_start, empty) = (None, false, false);
                i += len;
            }
            separator @ (b'\n' | b';' | b'&' | b'|') => {
                let doubled = separator != b'\n' && next == Some(separator);
                if (separator == b';' && doubled)
                    || (separator == b'|' && next == Some(b'&'))
                    || (matches!(separator, b'&' | b'|') && empty)
                {
                    return None;
                }
                edits.append(&mut run);
                (cat, at_start, empty) = (None, true, true);
                i += if doubled { 2 } else { 1 };
            }
            _ => {
                let (end, plain) = word_end(bytes, i)?;
                let word = &command[i..end];
                if word.starts_with("PATH=") || word.starts_with("PATH+=") {
                    return None;
                }
                if at_start {
                    if is_reserved(word) {
                        return None;
                    }
                    cat = match word {
                        "cat" => Some(true),
                        SYSTEM_CAT => Some(false),
                        _ => None,
                    };
                } else if let Some(bare) = cat {
                    match word.strip_prefix('-') {
                        Some(letters) if plain && !letters.is_empty() && letters != "-" => {
                            if !letters.bytes().all(|b| b"belnstuvA".contains(&b)) {
                                run.clear();
                                cat = None;
                            } else if letters.contains('A') {
                                run.push((i..end, bare));
                            }
                        }
                        _ => {
                            edits.append(&mut run);
                            cat = None;
                        }
                    }
                }
                (at_start, empty) = (false, false);
                i = end;
            }
        }
    }
    edits.append(&mut run);
    Some(edits)
}

/// Where the word starting at `i` ends, and whether it is free of quotes, escapes and expansions.
fn word_end(bytes: &[u8], mut i: usize) -> Option<(usize, bool)> {
    let mut plain = true;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'<' | b'>' => break,
            b'(' | b')' | b'`' => return None,
            b'\'' => {
                i += 2 + bytes[i + 1..].iter().position(|&b| b == b'\'')?;
                plain = false;
            }
            b'"' => {
                i += 1;
                loop {
                    match *bytes.get(i)? {
                        b'"' => break,
                        b'\\' => i += 2,
                        b'`' => return None,
                        b'$' => match bytes.get(i + 1) {
                            Some(b'(') => return None,
                            Some(b'{') => i = braced_end(bytes, i)?,
                            _ => i += 1,
                        },
                        _ => i += 1,
                    }
                }
                i += 1;
                plain = false;
            }
            b'\\' => {
                if matches!(bytes.get(i + 1), None | Some(b'\n')) {
                    return None;
                }
                i += 2;
                plain = false;
            }
            b'$' => {
                i = match *bytes.get(i + 1)? {
                    b'{' => braced_end(bytes, i)?,
                    b'?' => i + 2,
                    b if is_name_byte(b) => i + 2,
                    _ => return None,
                };
                plain = false;
            }
            _ => i += 1,
        }
    }
    Some((i, plain))
}

/// The end of the `${NAME}` at `i`, or `None` for any other `${` form.
fn braced_end(bytes: &[u8], i: usize) -> Option<usize> {
    let name = bytes[i + 2..]
        .iter()
        .take_while(|&&b| is_name_byte(b))
        .count();
    let close = i + 2 + name;
    (name > 0 && bytes.get(close) == Some(&b'}')).then_some(close + 1)
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_reserved(word: &str) -> bool {
    matches!(
        word,
        "if" | "then"
            | "elif"
            | "else"
            | "fi"
            | "for"
            | "while"
            | "until"
            | "do"
            | "done"
            | "case"
            | "esac"
            | "select"
            | "function"
            | "time"
            | "coproc"
            | "in"
            | "!"
            | "{"
            | "}"
            | "[["
    )
}

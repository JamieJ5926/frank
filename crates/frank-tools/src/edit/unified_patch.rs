//! Port of jsdiff 8.0.4 `structuredPatch` and `formatPatch`, used under the BSD-3-Clause licence.
//! Copyright (c) 2009-2015, Kevin Decker <kpdecker@gmail.com>
//! See THIRD_PARTY_NOTICES.md.
//!
//! Unified patch ported from jsdiff 8.0.4 `structuredPatch` and `formatPatch`
//! (`libesm/patch/create.js`) with `FILE_HEADERS_ONLY`. Hunk boundaries and the always-explicit
//! `,n` counts must match jsdiff byte for byte.

use super::line_diff::Part;

const NO_NEWLINE: &str = "\\ No newline at end of file";

struct Hunk<'a> {
    old_start: usize,
    old_lines: usize,
    new_start: usize,
    new_lines: usize,
    lines: Vec<(char, &'a str)>,
}

pub(super) fn unified_patch(path: &str, parts: &[Part<'_>], context: usize) -> String {
    // jsdiff appends an empty part so that a hunk left open by the last change is closed.
    let sentinel = Part {
        added: false,
        removed: false,
        lines: Vec::new(),
    };
    let parts: Vec<&Part<'_>> = parts.iter().chain(std::iter::once(&sentinel)).collect();

    let mut hunks = Vec::new();
    let mut open: Option<Hunk<'_>> = None;
    let (mut old_line, mut new_line) = (1usize, 1usize);
    for (i, part) in parts.iter().enumerate() {
        let count = part.lines.len();
        if part.added || part.removed {
            let hunk =
                open.get_or_insert_with(|| open_hunk(&parts, i, old_line, new_line, context));
            hunk.lines.extend(
                part.lines
                    .iter()
                    .map(|line| (if part.added { '+' } else { '-' }, *line)),
            );
            if part.added {
                new_line += count;
            } else {
                old_line += count;
            }
        } else {
            if let Some(mut hunk) = open.take() {
                if count <= context * 2 && i + 2 < parts.len() {
                    hunk.lines
                        .extend(part.lines.iter().map(|line| (' ', *line)));
                    open = Some(hunk);
                } else {
                    let context_size = count.min(context);
                    hunk.lines
                        .extend(part.lines[..context_size].iter().map(|line| (' ', *line)));
                    hunk.old_lines = old_line - hunk.old_start + context_size;
                    hunk.new_lines = new_line - hunk.new_start + context_size;
                    hunks.push(hunk);
                }
            }
            old_line += count;
            new_line += count;
        }
    }

    let mut out = vec![format!("--- {path}"), format!("+++ {path}")];
    for hunk in &hunks {
        let mut old_start = hunk.old_start;
        let mut new_start = hunk.new_start;
        // jsdiff's `formatPatch` writes an empty range one line before its start.
        if hunk.old_lines == 0 {
            old_start -= 1;
        }
        if hunk.new_lines == 0 {
            new_start -= 1;
        }
        out.push(format!(
            "@@ -{old_start},{} +{new_start},{} @@",
            hunk.old_lines, hunk.new_lines
        ));
        for &(prefix, line) in &hunk.lines {
            match line.strip_suffix('\n') {
                Some(text) => out.push(format!("{prefix}{text}")),
                None => {
                    out.push(format!("{prefix}{line}"));
                    out.push(NO_NEWLINE.to_owned());
                }
            }
        }
    }

    let mut patch = out.join("\n");
    patch.push('\n');
    patch
}

/// A hunk opens with the last `context` lines of the part before it, as context.
fn open_hunk<'a>(
    parts: &[&Part<'a>],
    i: usize,
    old_line: usize,
    new_line: usize,
    context: usize,
) -> Hunk<'a> {
    let mut hunk = Hunk {
        old_start: old_line,
        old_lines: 0,
        new_start: new_line,
        new_lines: 0,
        lines: Vec::new(),
    };
    if i > 0 {
        let prev = parts[i - 1].lines.as_slice();
        let lead = context.min(prev.len());
        hunk.lines
            .extend(prev[prev.len() - lead..].iter().map(|line| (' ', *line)));
        hunk.old_start -= lead;
        hunk.new_start -= lead;
    }
    hunk
}

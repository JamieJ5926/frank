//! `docs://<path>` reads one of Frank's own docs pages. The binary embeds the pages with
//! `frank-docs` and installs them through `prompt::install_doc_source`, so a page reads the same
//! from any directory and never depends on a Frank checkout being on disk. The prompt carries the
//! index and the model reads a page on demand. `docs://<path>#anchor` reads only the section under
//! the heading with that GitHub anchor.

use anyhow::{Result, bail};
use frank_tool_api::doc_lookup::DocLookup;

use crate::addr::{AddrCtx, Read, SchemeEntry};

pub const ENTRY: SchemeEntry = SchemeEntry {
    name: "docs",
    read: Read::Now(read),
    write: None,
    source: None,
};

pub(super) fn read(ctx: &AddrCtx<'_>, rest: &str) -> Result<String> {
    let Some(docs) = ctx.docs else {
        bail!("docs:// is not served in this run");
    };
    page(docs, rest)
}

/// The page or `page#anchor` section `path` names, or the error that lists the pages the binary
/// carries or the page's anchors.
fn page(docs: &dyn DocLookup, path: &str) -> Result<String> {
    let path = path.trim();
    if path.is_empty() {
        bail!(
            "docs:// needs a page path, such as docs://docs/how-frank-works.md. Known pages: {}",
            known(docs)
        );
    }
    let (path, anchor) = match path.split_once('#') {
        Some((path, anchor)) => (path, Some(anchor)),
        None => (path, None),
    };
    let Some(text) = docs.page(path) else {
        bail!("no docs page named `{path}`. Known pages: {}", known(docs));
    };
    let Some(anchor) = anchor else {
        return Ok(text.to_owned());
    };
    match section(text, anchor) {
        Ok(section) => Ok(section.to_owned()),
        Err(anchors) => bail!(
            "no heading `#{anchor}` in {path}. Headings: {}",
            anchors
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The text from the heading with GitHub anchor `anchor` up to the next heading of the same or a
/// higher level, or every anchor of `page` when none matches.
fn section<'a>(page: &'a str, anchor: &str) -> Result<&'a str, Vec<String>> {
    let mut anchors: Vec<String> = Vec::new();
    // Byte offset and level of the wanted heading, once seen.
    let mut found: Option<(usize, usize)> = None;
    // Marker and length of the open code fence.
    let mut fence: Option<(char, usize)> = None;
    let mut offset = 0;
    for line in page.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let body = line.trim_end_matches(['\n', '\r']);
        let unindented = body.trim_start_matches(' ');
        let indented_code = body.len() - unindented.len() > 3;
        if let Some((marker, len)) = fence {
            let rest = unindented.trim_start_matches(marker);
            if !indented_code && unindented.len() - rest.len() >= len && rest.trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if indented_code {
            continue;
        }
        if let Some(marker @ ('`' | '~')) = unindented.chars().next() {
            let len = unindented.len() - unindented.trim_start_matches(marker).len();
            if len >= 3 {
                fence = Some((marker, len));
                continue;
            }
        }
        let rest = unindented.trim_start_matches('#');
        let level = unindented.len() - rest.len();
        if !(1..=6).contains(&level) || !(rest.is_empty() || rest.starts_with(' ')) {
            continue;
        }
        if let Some((from, wanted)) = found {
            if level <= wanted {
                return Ok(&page[from..start]);
            }
            continue;
        }
        let id = unique_anchor(rest, &anchors);
        if id == anchor {
            found = Some((start, level));
        }
        anchors.push(id);
    }
    match found {
        Some((from, _)) => Ok(&page[from..]),
        None => Err(anchors),
    }
}

/// GitHub's anchor for a heading's text, suffixed `-1`, `-2`, ... past the ids already `taken`.
fn unique_anchor(heading: &str, taken: &[String]) -> String {
    let base: String = heading
        .trim()
        .trim_end_matches('#')
        .trim_end()
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect();
    let mut id = base.clone();
    let mut n = 0;
    while taken.contains(&id) {
        n += 1;
        id = format!("{base}-{n}");
    }
    id
}

/// Every page path, for the error that names them.
fn known(docs: &dyn DocLookup) -> String {
    docs.paths().join(", ")
}

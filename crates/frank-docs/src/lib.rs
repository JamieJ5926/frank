//! `frank-docs`: Frank's README and `docs/**/*.md` pages. The pages embedded at build time are the
//! fallback, for a binary with no install beside it. An install copies the same tree into `pages`
//! next to the installed binaries, and `page` reads that copy, so a docs-only change reaches
//! `docs://` and the prompt's docs index without a Rust build. Only a binary depends on this crate
//! and hands the pages to the runtime's prompt source, so a docs edit recompiles this leaf and the binaries,
//! never the crates between them.
//!
//! A later install swaps that folder under a running process. A page not read by then answers the embedded
//! copy, this build's own text, never the newer install's.

use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

// The build script concatenates independent, byte-aligned LZ77 streams in `COMPRESSED`.
// `PAGE_INDEX` gives each page's path, compressed offset and decoded byte length.
include!(concat!(env!("OUT_DIR"), "/pages.rs"));

fn embedded_page(at: usize) -> Option<&'static str> {
    static EMBEDDED: [OnceLock<Option<String>>; PAGE_INDEX.len()] =
        [const { OnceLock::new() }; PAGE_INDEX.len()];
    EMBEDDED[at]
        .get_or_init(|| {
            let (_, start, len) = PAGE_INDEX[at];
            let end = PAGE_INDEX
                .get(at + 1)
                .map_or(COMPRESSED.len(), |&(_, offset, _)| offset);
            decompress(&COMPRESSED[start..end], len)
        })
        .as_deref()
}

/// Decodes one page's LZ77 bitstream as written by `build.rs`. `None` when the bytes are not UTF-8.
fn decompress(c: &[u8], len: usize) -> Option<String> {
    let mut out = Vec::with_capacity(len);
    let mut bit = 0usize;
    let mut read = |n: u32| -> u32 {
        let mut v = 0u32;
        for k in 0..n {
            v |= (((c[bit >> 3] >> (bit & 7)) & 1) as u32) << k;
            bit += 1;
        }
        v
    };
    while out.len() < len {
        if read(1) == 0 {
            out.push(read(8) as u8);
        } else {
            let lv = read(4) as usize;
            let len = if lv < 15 { lv + 4 } else { read(8) as usize + 4 };
            let class = read(2);
            let off = read(7 + 7 * class) as usize + 1;
            for _ in 0..len {
                let b = out[out.len() - off];
                out.push(b);
            }
        }
    }
    String::from_utf8(out).ok()
}

/// The directory an install copies the pages into: `README.md` and `docs/**/*.md` at
/// their repository paths, beside the installed binaries. `tools/install-verify.sh` refreshes it
/// from the commit it installs, so the pages and the binary come from one commit.
const INSTALLED: &str = "pages";

/// The page paths, fixed at the first use, and where their texts come from.
struct Table {
    /// The installed copy and the file that was at `paths[i]` when it was listed, or `None` for the pages
    /// embedded at build time.
    installed: Option<(PathBuf, Vec<Stamp>)>,
    paths: Vec<&'static str>,
    /// The installed text of `paths[i]`, once it has been read.
    texts: Vec<OnceLock<&'static str>>,
}

/// What tells a listed file from whatever takes its path later: a swapped folder holds other files, and a
/// write in place moves the change time.
#[derive(PartialEq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    changed: (i64, i64),
}

impl Stamp {
    fn of(file: &fs::Metadata) -> Self {
        Self {
            dev: file.dev(),
            ino: file.ino(),
            len: file.len(),
            changed: (file.ctime(), file.ctime_nsec()),
        }
    }
}

/// The installed copy when one sits beside the executable, else the pages embedded at build time.
/// Only the paths and their stamps are collected here, so a run holds the text of no page it did not ask for.
fn table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        let listed = installed_dir().and_then(|dir| list(&dir).map(|pages| (dir, pages)));
        let (installed, paths): (_, Vec<_>) = match listed {
            Some((dir, pages)) => {
                let (paths, stamps): (Vec<_>, Vec<_>) = pages.into_iter().unzip();
                (Some((dir, stamps)), paths)
            }
            None => (None, PAGE_INDEX.iter().map(|&(path, _, _)| path).collect()),
        };
        let texts = paths.iter().map(|_| OnceLock::new()).collect();
        Table {
            installed,
            paths,
            texts,
        }
    })
}

/// Every page path, sorted.
pub fn paths() -> &'static [&'static str] {
    &table().paths
}

/// The text of the page `path` names, read on the first call that asks for it and kept from then on.
/// A read that fails, or that finds another file than the one listed, answers the page embedded at
/// build time. `None` for a path that is not in `paths`, and where that answer is due for a page the
/// build did not embed or whose embedded bytes are not UTF-8.
pub fn page(path: &str) -> Option<&'static str> {
    let table = table();
    let at = table.paths.iter().position(|page| *page == path)?;
    let Some((dir, stamps)) = &table.installed else {
        return embedded_page(at);
    };
    if let Some(text) = table.texts[at].get() {
        return Some(*text);
    }
    match read_listed(&dir.join(path), &stamps[at]) {
        Some(text) => Some(*table.texts[at].get_or_init(|| text.leak())),
        None => PAGE_INDEX
            .iter()
            .position(|&(page, _, _)| page == path)
            .and_then(embedded_page),
    }
}

/// The text of `path` while it is still the file that was listed. The stamp is taken from the handle
/// that was read, after the read, so no swap or write can slip in between.
fn read_listed(path: &Path, listed: &Stamp) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    (Stamp::of(&file.metadata().ok()?) == *listed).then_some(text)
}

/// The installed copy's directory: `pages` beside the executable, with a symlink to the binary
/// resolved first so a launcher in another directory still finds it.
fn installed_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = fs::canonicalize(&exe).unwrap_or(exe);
    Some(exe.parent()?.join(INSTALLED))
}

/// Every page path under `dir` with its file's stamp, or `None` when `README.md` or the
/// `docs` tree is missing, so a half-copied tree falls back to the pages embedded at build time. The
/// paths are leaked: the table lives as long as the process does.
fn list(dir: &Path) -> Option<Vec<(&'static str, Stamp)>> {
    let mut pages = Vec::new();
    for name in ["README.md"] {
        let file = fs::metadata(dir.join(name))
            .ok()
            .filter(|file| file.is_file())?;
        pages.push((PathBuf::from(name), Stamp::of(&file)));
    }
    walk(dir, &dir.join("docs"), &mut pages)?;
    pages.sort_by(|a, b| a.0.cmp(&b.0));
    pages
        .into_iter()
        .map(|(path, stamp)| {
            let page: &'static str = path.to_str()?.to_owned().leak();
            Some((page, stamp))
        })
        .collect()
}

/// Collects every `.md` file under `dir`, as paths relative to `root`.
fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Stamp)>) -> Option<()> {
    for entry in fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        let file = fs::metadata(&path);
        if file.as_ref().is_ok_and(|file| file.is_dir()) {
            walk(root, &path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "md") {
            out.push((
                path.strip_prefix(root).ok()?.to_path_buf(),
                Stamp::of(&file.ok()?),
            ));
        }
    }
    Some(())
}

//! Internal address schemes for `read`. Each scheme file owns one `SchemeEntry`, listed in
//! `registry`; no URL object,
//! no class, no process-global router. Local schemes (`skill://`, `rule://`, `local://`,
//! `artifact://`, `docs://`) come first; the rest are lifted from old Frank and wired to earlier Frank's
//! settings and child registry. `http(s)://` is not a table entry: `read` routes it to webfetch
//! before `split`.

mod artifact;
mod docs;
mod local;
mod proc;
mod registry;
mod xd;
/// The trimmed URL when `path` is an http(s) URL. `read` sends those to webfetch, not to a scheme.
pub fn url_of(path: &str) -> Option<&str> {
    let path = path.trim();
    (path.starts_with("http://") || path.starts_with("https://")).then_some(path)
}
pub use local::resolve_root;

use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use futures_util::future::LocalBoxFuture;

use self::registry::SCHEMES;
use crate::env::AddrScheme;
use crate::jobs::Jobs;
use frank_fs::path_utils::{self, Selector};
use frank_tool_api::doc_lookup::DocLookup;
use frank_tool_api::spill::Spill;

/// Everything the address schemes read from besides the per-call context. Built once per tool.
#[derive(Clone)]
pub struct AddrSources {
    /// The session's background jobs, exposed through `proc://`.
    pub jobs: Option<Arc<Jobs>>,
    pub agent_dir: PathBuf,
    /// The project directory the forge CLI runs in. `new` leaves it empty; `with_cwd` sets it.
    pub cwd: PathBuf,
}

impl AddrSources {
    pub fn new(agent_dir: &Path) -> Self {
        Self {
            jobs: None,
            agent_dir: agent_dir.to_path_buf(),
            cwd: PathBuf::new(),
        }
    }

    pub fn with_jobs(mut self, jobs: Arc<Jobs>) -> Self {
        self.jobs = Some(jobs);
        self
    }

    pub fn with_cwd(mut self, cwd: &Path) -> Self {
        self.cwd = cwd.to_path_buf();
        self
    }
}

pub struct AddrCtx<'a> {
    pub local_root: &'a Path,
    pub spill: &'a Spill,
    /// `None` when the read tool has no host, which leaves only the schemes that need no settings.
    pub sources: Option<&'a AddrSources>,
    /// The run's `fr://` devices. `None` for a read tool built outside a run.
    pub devices: Option<&'a Rc<crate::device::Devices>>,
    /// The docs seam `docs://<path>` reads through. `None` makes `docs` an unknown scheme.
    pub docs: Option<&'a dyn DocLookup>,
}

impl<'a> AddrCtx<'a> {
    pub fn sources(&self) -> Result<&'a AddrSources> {
        self.sources
            .ok_or_else(|| anyhow::anyhow!("this read tool has no address sources"))
    }
}

/// How a scheme's text is produced. A read that may wait on a slow disk is awaited, so it holds
/// no serving thread.
#[derive(Clone, Copy)]
pub enum Read {
    Now(fn(&AddrCtx<'_>, &str) -> Result<String>),
    Awaited(for<'a> fn(&'a AddrCtx<'a>, &'a str) -> LocalBoxFuture<'a, Result<String>>),
}

// The write field is the contract's function type. An alias would only rename it.
#[allow(clippy::type_complexity)]
pub struct SchemeEntry {
    pub name: &'static str,
    pub read: Read,
    pub write: Option<fn(&AddrCtx<'_>, &str, &str) -> Result<()>>,
    /// Filesystem path a `sed` recovery command can open. `None` when the scheme has no file
    /// behind it (memory, child results, forge output). Same containment rules as `read`.
    pub source: Option<fn(&AddrCtx<'_>, &str) -> Result<PathBuf>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Split {
    File {
        path: String,
        selector: Option<Selector>,
    },
    Address {
        name: &'static str,
        rest: String,
        selector: Option<Selector>,
    },
}

/// Splits `path` into a file or an address. A base scheme counts only when `docs` says the run
/// has the docs seam; a pack scheme counts from `packs`, and is checked before the unknown-scheme
/// message.
pub fn split(path: &str, docs: bool, packs: &[Rc<dyn AddrScheme>]) -> Result<Split> {
    if let Some(name) = scheme_of(path) {
        // `file://` is an existing path form (see `expand_path`), not an address.
        if name == "file" {
            let (path, selector) = path_utils::split_selector(path)?;
            return Ok(Split::File { path, selector });
        }
        let known = match base_entry(name, docs) {
            Some(scheme) => scheme.name,
            None => match pack_of(packs, name, docs) {
                Some(pack) => pack.name(),
                None => return Err(unknown_scheme(name, docs, packs)),
            },
        };
        let (rest, selector) = path_utils::split_selector(&path[name.len() + "://".len()..])?;
        return Ok(Split::Address {
            name: known,
            rest,
            selector,
        });
    }
    let (path, selector) = path_utils::split_selector(path)?;
    Ok(Split::File { path, selector })
}

/// Reads a base scheme. A pack scheme is read through `pack_of`, not here.
pub async fn read_address(name: &str, rest: &str, ctx: &AddrCtx<'_>) -> Result<String> {
    let Some(scheme) = base_entry(name, ctx.docs.is_some()) else {
        return Err(unknown_scheme(name, ctx.docs.is_some(), &[]));
    };
    match scheme.read {
        Read::Now(read) => read(ctx, rest),
        Read::Awaited(read) => read(ctx, rest).await,
    }
}

/// The pack scheme `name` names, which `read` serves through its `read` method. A base scheme of the
/// run wins over a pack of the same name, as `split` resolves it.
pub fn pack_of<'a>(
    packs: &'a [Rc<dyn AddrScheme>],
    name: &str,
    docs: bool,
) -> Option<&'a Rc<dyn AddrScheme>> {
    if base_entry(name, docs).is_some() {
        return None;
    }
    packs.iter().find(|pack| pack.name() == name)
}

/// The file a `sed` recovery command can open, or `None` when the scheme has no file behind it.
pub fn source_path(name: &str, rest: &str, ctx: &AddrCtx<'_>) -> Result<Option<PathBuf>> {
    let Some(scheme) = base_entry(name, ctx.docs.is_some()) else {
        return Err(unknown_scheme(name, ctx.docs.is_some(), &[]));
    };
    scheme.source.map(|source| source(ctx, rest)).transpose()
}

/// The file or directory an address stands for, using the same scheme lookup `read` uses.
/// `Ok(None)` when the scheme has no file behind it (e.g. `agent://`).
pub fn address_source(
    split: &Split,
    packs: &[Rc<dyn AddrScheme>],
    ctx: &AddrCtx<'_>,
) -> Result<Option<PathBuf>> {
    let Split::Address { name, rest, .. } = split else {
        return Ok(None);
    };
    match pack_of(packs, name, ctx.docs.is_some()) {
        Some(pack) => pack.source(rest),
        None => source_path(name, rest, ctx),
    }
}

/// The text an address stands for, using the same scheme lookup `read` uses.
pub async fn address_read(
    split: &Split,
    packs: &[Rc<dyn AddrScheme>],
    ctx: &AddrCtx<'_>,
) -> Result<String> {
    let Split::Address { name, rest, .. } = split else {
        bail!("not an address")
    };
    match pack_of(packs, name, ctx.docs.is_some()) {
        Some(pack) => pack.read(rest).await,
        None => read_address(name, rest, ctx).await,
    }
}

/// Joins `rest` under `root` and refuses anything that leaves it, by the same rules as
/// `local://`: `..` may not climb past the root, absolute paths are refused, and an existing
/// target must canonicalize inside the canonical root. A missing target passes so the caller
/// can report it as not found.
pub(super) fn contained(root: &Path, rest: &str, scheme: &str) -> Result<PathBuf> {
    let relative = Path::new(rest);
    let mut depth: usize = 0;
    for component in relative.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    bail!("{scheme}:// path escapes {}: {rest}", root.display());
                }
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!(
                    "{scheme}:// path must be relative to {}: {rest}",
                    root.display()
                );
            }
        }
    }
    if depth == 0 {
        bail!("{scheme}:// path names the root itself, not a file: {rest}");
    }
    let target = root.join(relative);
    match std::fs::canonicalize(&target) {
        Ok(real_target) => {
            let real_root = std::fs::canonicalize(root)
                .with_context(|| format!("failed to resolve {scheme} root {}", root.display()))?;
            if !real_target.starts_with(&real_root) {
                bail!("{scheme}:// path escapes {}: {rest}", root.display());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("failed to resolve {scheme}://{rest}"));
        }
    }
    Ok(target)
}

/// Refuses a path spelled as an address, which `write` and `edit` would otherwise join to the
/// working directory and make a directory named after the scheme. No scheme that reaches here takes
/// a write: `write` handles its own `proc://`, `agent://`, `fr://` and `conflict://` first.
/// `file://` is a path, and the leading `@` `expand_path` strips does not hide a scheme.
pub(crate) fn refuse_write(path: &str) -> Result<()> {
    match scheme_of(path.strip_prefix('@').unwrap_or(path)) {
        Some(name) if name != "file" => bail!(
            "`{name}://` addresses cannot be written. Use a plain path, database.db:table[:key], \
             bundle.zip:member, conflict://<N>, agent://<child-id>, fr://<name> or proc://<id>."
        ),
        _ => Ok(()),
    }
}

/// The text before `://` when it is a URL scheme: an ASCII letter, then letters, digits, `+`,
/// `.` or `-`. Anything else (a colon in a file name, a `/` before `://`) is not a scheme.
pub fn scheme_of(path: &str) -> Option<&str> {
    let name = &path[..path.find("://")?];
    let mut chars = name.chars();
    if !chars.next()?.is_ascii_alphabetic() {
        return None;
    }
    chars
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        .then_some(name)
}

/// The base scheme `name` names in this run. `docs` is served only when the run has the docs seam.
fn base_entry(name: &str, docs: bool) -> Option<&'static SchemeEntry> {
    SCHEMES
        .iter()
        .find(|s| s.name == name && (s.name != "docs" || docs))
        .copied()
}

fn unknown_scheme(name: &str, docs: bool, packs: &[Rc<dyn AddrScheme>]) -> anyhow::Error {
    let known: Vec<&str> = SCHEMES
        .iter()
        .filter(|s| s.name != "docs" || docs)
        .map(|s| s.name)
        .chain(packs.iter().map(|pack| pack.name()))
        .collect();
    anyhow::anyhow!(
        "unknown address scheme `{name}`. Known schemes: {}",
        known.join(", ")
    )
}

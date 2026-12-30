use std::path::{Path, PathBuf};

use super::{Read, SchemeEntry};
use anyhow::{Context, Result, bail};

pub const ENTRY: SchemeEntry = SchemeEntry {
    name: "local",
    read: Read::Now(read),
    write: None,
    source: Some(source_path),
};

pub(super) fn source_path(ctx: &super::AddrCtx<'_>, rest: &str) -> Result<PathBuf> {
    let root = ctx.local_root;
    if rest.is_empty() {
        bail!("local:// needs a path under {}", root.display());
    }
    super::contained(root, rest, "local")
}

pub(super) fn read(ctx: &super::AddrCtx<'_>, rest: &str) -> Result<String> {
    let target = source_path(ctx, rest)?;
    std::fs::read_to_string(&target).with_context(|| {
        format!(
            "failed to read local://{rest} in {}",
            ctx.local_root.display()
        )
    })
}

pub fn resolve_root(configured: &Path, scratch_dir: &Path, root_session_id: &str) -> PathBuf {
    if configured.as_os_str().is_empty() {
        scratch_dir.join("local").join(root_session_id)
    } else {
        configured.to_path_buf()
    }
}

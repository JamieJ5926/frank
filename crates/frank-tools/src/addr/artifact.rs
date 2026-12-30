use std::path::PathBuf;

use super::{Read, SchemeEntry};
use anyhow::Context;

pub const ENTRY: SchemeEntry = SchemeEntry {
    name: "artifact",
    read: Read::Now(read),
    write: None,
    source: Some(source_path),
};

pub(super) fn source_path(ctx: &super::AddrCtx<'_>, rest: &str) -> anyhow::Result<PathBuf> {
    ctx.spill
        .handle_path(rest)
        .ok_or_else(|| anyhow::anyhow!("not an artifact handle: {rest}"))
}

pub(super) fn read(ctx: &super::AddrCtx<'_>, rest: &str) -> anyhow::Result<String> {
    let path = source_path(ctx, rest)?;
    std::fs::read_to_string(&path).with_context(|| format!("reading artifact {rest}"))
}

//! `read fr://` and `read fr://<name>`: the mounted tool devices. A bare `fr://` lists every
//! device with its one-line summary; a name gives that tool's docs and schema, which is what the
//! request does not carry. Running one is `write`, not `read`, so this scheme has no `write`.
//!
//! Source: a reference harness's xdev.ts (the device listing and
//! docs render).

use anyhow::{Result, bail};

use super::{AddrCtx, Read, SchemeEntry};

pub const ENTRY: SchemeEntry = SchemeEntry {
    name: "fr",
    read: Read::Now(read),
    write: None,
    source: None,
};

pub fn read(ctx: &AddrCtx<'_>, rest: &str) -> Result<String> {
    let Some(devices) = ctx.devices else {
        bail!("no tool devices are mounted in this run");
    };
    let name = rest.trim().trim_matches('/');
    if name.is_empty() {
        return Ok(devices.listing());
    }
    match devices.get(name) {
        Some(device) => Ok(device.docs()),
        None => bail!("{}", devices.refusal(name)),
    }
}

// The refusal-hold sidecar: each unit whose READY head the lander refused, so the pool does not
// launch it again while it waits on that head.

use std::path::Path;

/// The sidecar that holds each unit whose READY head the lander refused: one unit id per line.
const HELD: &str = "refill-held.tsv";

/// The ids of the units a refused head holds, read from the sidecar. A missing sidecar holds none.
pub fn held(store_dir: &Path) -> Result<Vec<String>, String> {
    match std::fs::read_to_string(store_dir.join(HELD)) {
        Ok(text) => Ok(text
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!("reading {HELD}: {error}")),
    }
}

/// Hold `id`: its READY head was refused, so the pool does not launch the unit again until the hold is released.
/// The sidecar is read and rewritten with no lock of its own: this module has no store-lock API. The only
/// callers are the pool owner's settle and tick, which hold `STORE_GATE` in `refill.rs` around each store
/// job, so two writes in this process do not interleave.
pub fn hold(store_dir: &Path, id: &str) -> Result<(), String> {
    let mut ids = held(store_dir)?;
    if ids.iter().any(|held| held == id) {
        return Ok(());
    }
    ids.push(id.to_owned());
    write_held(store_dir, &ids)
}

/// Release the hold on `id`, a head dropped or landed by hand.
pub fn release_hold(store_dir: &Path, id: &str) -> Result<(), String> {
    let mut ids = held(store_dir)?;
    let before = ids.len();
    ids.retain(|held| held != id);
    if ids.len() == before {
        return Ok(());
    }
    write_held(store_dir, &ids)
}

fn write_held(store_dir: &Path, ids: &[String]) -> Result<(), String> {
    let text: String = ids.iter().map(|id| format!("{id}\n")).collect();
    frank_fs::durable_write::durable_write(&store_dir.join(HELD), text.as_bytes())
        .map_err(|error| format!("writing {HELD}: {error:#}"))
}

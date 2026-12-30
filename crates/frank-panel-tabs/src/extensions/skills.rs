//! The `SKILL.md` preview the Selected pane shows, without its front matter. The read of a skill is
//! kept per path, cap and mtime, so it is read again only after the file changes. At most two skills
//! are kept, so alternating between two stays cached and a third selection drops the older one. A
//! matching entry is not statted again until a second has passed.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

type Key = (PathBuf, usize);

/// an earlier issue names one second, so a saved skill shows up on the next draw after that; this is not a settings key.
const STAT_FRESH: Duration = Duration::from_secs(1);

struct Slot {
    key: Key,
    mtime: SystemTime,
    statted: Instant,
    text: String,
}

static PREVIEW: Mutex<[Option<Slot>; 2]> = Mutex::new([None, None]);

/// The first `cap` bytes of the skill file at `path`, cut back to a char boundary, without a
/// leading front matter block. A leading `~/` expands to the home directory. A zero cap, or a file
/// that cannot be read, gives an empty preview, and a zero cap never touches the file.
pub fn preview(path: &str, cap: usize) -> String {
    if cap == 0 {
        return String::new();
    }
    let key = (expand(path), cap);
    let mut slots = PREVIEW
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let hit = slots
        .iter()
        .position(|slot| slot.as_ref().is_some_and(|slot| slot.key == key));
    if let Some(slot) = hit.and_then(|i| slots[i].as_mut())
        && slot.statted.elapsed() < STAT_FRESH
    {
        return slot.text.clone();
    }
    let Ok(mtime) = fs::metadata(&key.0).and_then(|meta| meta.modified()) else {
        return String::new();
    };
    let now = Instant::now();
    if let Some(slot) = hit.and_then(|i| slots[i].as_mut())
        && slot.mtime == mtime
    {
        slot.statted = now;
        return slot.text.clone();
    }
    let text = read_head(&key.0, cap);
    // The empty slot first, else the one statted longest ago (`None` sorts before any `Some`).
    let i = hit.unwrap_or_else(|| {
        slots
            .iter()
            .enumerate()
            .min_by_key(|(_, slot)| slot.as_ref().map(|slot| slot.statted))
            .map_or(0, |(i, _)| i)
    });
    slots[i] = Some(Slot {
        key,
        mtime,
        statted: now,
        text: text.clone(),
    });
    text
}

fn expand(path: &str) -> PathBuf {
    frank_panel_wire::project::expand_home(path).unwrap_or_else(|| PathBuf::from(path))
}

fn read_head(path: &Path, cap: usize) -> String {
    let Ok(file) = File::open(path) else {
        return String::new();
    };
    let mut bytes = Vec::new();
    if file.take(cap as u64).read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    // The cap can land inside a multi-byte character; keep only the whole characters before it.
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) => std::str::from_utf8(&bytes[..error.valid_up_to()]).unwrap_or_default(),
    };
    body(text).to_owned()
}

/// `text` without its leading `---` front matter block, whose name and description the skill's row
/// already shows. A block the cap cut off before its closing `---` leaves nothing to preview.
fn body(text: &str) -> &str {
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return text;
    };
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        at += line.len();
        if line.trim_end() == "---" {
            return rest[at..].trim_start_matches(['\r', '\n']);
        }
    }
    ""
}

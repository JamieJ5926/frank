//! v2's gate directory, as old Frank's Gates tab reads it. The tab keeps its own disk reader: it
//! probes `.local-slots/slot-N` links for the build slots, `.gate.lock` for the landing lock, and a
//! receipts source for recorded runs, all under the gate root the chat hands the column with `set_gate_paths`. This
//! writes those paths from `[gate]`, so the reader watches the slots `tools/build-slot.sh` claims
//! and the state dir `tools/land-branch.sh` keeps; that script writes none of the files the tab
//! reads there (`.gate.lock`, receipts).

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use frank_settings::{Settings, gate::GateSettings};

use super::super::Ui;

/// Old Frank's own slot record directory under the build slot dir (gates.rs `local_slots`).
const SLOT_RECORDS: &str = ".local-slots";

/// The most slots the reader's own list keeps (gates.rs `local_slots` caps at 64).
const MAX_SLOTS: u32 = 64;

/// The paths last handed to the column: a publish hands them over only when they change.
static PUBLISHED: Mutex<Option<Published>> = Mutex::new(None);

struct Published {
    root: PathBuf,
    slots: PathBuf,
    capacity: u32,
}

pub(super) fn publish(ui: &Ui<'_>) {
    publish_paths(ui.agent_dir, ui.loaded_settings);
}

/// Hands the column the gate paths from `[gate]`, once per change. Shared by the chat and
/// `frank --tab`, so the two never disagree on what the Gates tab reads.
pub(crate) fn publish_paths(agent_dir: &Path, settings: &Settings) {
    let root_value = frank_settings::gate::derived_value(settings, "gate.root");
    let Some(root) = resolve(agent_dir, &root_value) else {
        return;
    };
    let slots_value = frank_settings::gate::derived_value(settings, "gate.slotDir");
    let slots = resolve(agent_dir, &slots_value)
        .map(|dir| dir.join(SLOT_RECORDS))
        .unwrap_or_default();
    let capacity = settings.get::<GateSettings>().slots.min(MAX_SLOTS);
    let mut published = PUBLISHED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if published
        .as_ref()
        .is_some_and(|last| last.root == root && last.slots == slots && last.capacity == capacity)
    {
        return;
    }
    frank_sidebar::set_gate_paths(
        Some(root.clone()),
        Some(slots.clone()),
        (capacity > 0).then_some(capacity as usize),
    );
    *published = Some(Published {
        root,
        slots,
        capacity,
    });
}

/// The absolute path a `[gate]` value names: `~` expands, and a relative path resolves against the
/// agent directory, as the other path settings do. An empty value names nothing.
pub fn resolve(agent_dir: &Path, value: &str) -> Option<PathBuf> {
    if value.is_empty() {
        return None;
    }
    let expanded = match value.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            PathBuf::from(std::env::var_os("HOME")?).join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(value),
    };
    Some(if expanded.is_absolute() {
        expanded
    } else {
        agent_dir.join(expanded)
    })
}

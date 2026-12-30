//! One report row per session the daemon holds: what `frank daemon ps` prints, what `Sessions`
//! answers, and the feed's `sessions` section.
//!
//! A row is read from the entry alone, so an unloaded session costs nothing and never wakes up.
//! The state is the entry's own, so a row cannot report a session running when no turn holds it.
//! Tokens and cost come from the loaded session's running totals over its branch's assistant
//! replies; an unloaded session reports none.

use std::collections::HashMap;
use std::path::PathBuf;

use frank_types::LaneState;
use frank_panel_wire::{RootView, SessionRowView};
use frank_session::session::store_caps::foreign_lease_build;

use crate::registry::Registry;

pub fn summaries<'a>(
    registry: &Registry,
    lanes: impl IntoIterator<Item = (Option<&'a str>, LaneState)>,
) -> Vec<SessionRowView> {
    let running = running_children(lanes);
    let roots_guard = registry.roots();
    let roots = roots_guard.specs();
    registry
        .entries()
        .into_iter()
        .map(|entry| {
            let descriptor = entry.descriptor();
            // A held session is a root when the root registry names its id.
            let root = roots
                .iter()
                .find(|spec| spec.session_id.as_deref() == Some(descriptor.id.as_str()))
                .map(|spec| RootView {
                    label: spec.label.clone(),
                    session_file: descriptor
                        .session_file
                        .as_ref()
                        .map(|path| path.to_string_lossy().into_owned()),
                });
            let (tokens, cost_nano_usd) = entry.chat().map_or((None, None), |chat| {
                let totals = chat.usage_totals();
                (totals.tokens, totals.cost_nano_usd)
            });
            SessionRowView {
                id: descriptor.id.clone(),
                name: descriptor.title.clone(),
                first_message: None,
                state: entry.state(),
                last_event_ms: descriptor.updated_ms,
                message_count: None,
                project: descriptor.cwd.to_string_lossy().into_owned(),
                repo_dir: Some(registry.repo_dir(&descriptor.cwd)),
                model: Some(descriptor.model.clone()),
                tokens,
                cost_nano_usd,
                children: running.get(descriptor.id.as_str()).copied().unwrap_or(0),
                asking: entry.asking(),
                build: None,
                root,
            }
        })
        .collect()
}

/// A row's `build`, as the loop can settle it from the registry, or the transcript whose lease file
/// a blocking thread must read: the registry holds `Rc`s, so only owned paths leave the loop.
pub enum BuildSource {
    Known(Option<String>),
    Lease(PathBuf),
}

impl BuildSource {
    /// The row's build. A `Lease` reads a lease file, so it runs on a blocking thread.
    pub fn resolve(self) -> Option<String> {
        match self {
            Self::Known(build) => build,
            Self::Lease(path) => foreign_lease_build(&path).unwrap_or_else(|| Some(own_build())),
        }
    }
}

/// Plans each row's `build` for the `Sessions` answer alone: the feed's tick, whose rows draw no
/// build, does not call it. Only an unloaded session with a transcript needs a lease read.
pub fn build_sources(registry: &Registry, rows: &[SessionRowView]) -> Vec<BuildSource> {
    rows.iter()
        .map(|row| match registry.session(&row.id) {
            None => BuildSource::Known(None),
            Some(entry) => {
                if entry.chat().is_some() {
                    return BuildSource::Known(Some(own_build()));
                }
                let session_file = entry.descriptor().session_file.clone();
                match session_file {
                    Some(path) => BuildSource::Lease(path),
                    None => BuildSource::Known(Some(own_build())),
                }
            }
        })
        .collect()
}

fn own_build() -> String {
    frank_types::build_id().sha.to_owned()
}

/// How many lanes under each session are still running, which its row reads as its live children, from
/// the id each lane counts under and its state. One pass over the lanes, so the rows cost no walk of them
/// each.
fn running_children<'a>(
    lanes: impl IntoIterator<Item = (Option<&'a str>, LaneState)>,
) -> HashMap<&'a str, u32> {
    let mut running = HashMap::new();
    for (owner, state) in lanes {
        if let Some(owner) = owner
            && matches!(state, LaneState::Running | LaneState::Unknown)
        {
            *running.entry(owner).or_default() += 1;
        }
    }
    running
}

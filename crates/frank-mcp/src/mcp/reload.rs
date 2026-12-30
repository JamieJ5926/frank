//! What a reload reports for the MCP rows: the result of one surface, and the row diff the
//! extension registry computes against the running rows.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::supervisor::{Binary, ChildKey};

/// What a reload did to one surface.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SurfaceResult {
    /// The file did not change.
    #[default]
    Unchanged,
    /// The file changed but failed to load, so the previous value stays. `error` is what the
    /// user must fix.
    Kept {
        /// The load error the user must fix.
        error: String,
    },
    /// The file changed and loaded. The changed entries split by when they take effect.
    Applied {
        /// Entries that took effect now: a setting id, file name, seat, skill or theme each.
        live: Vec<String>,
        /// Entries that take effect on the next turn, named the same way.
        next_turn: Vec<String>,
        /// Entries that take effect when the next agent is built, named the same way.
        new_agent: Vec<String>,
        /// Entries that take effect only when the process starts, named the same way.
        new_process: Vec<String>,
    },
}

/// The mcp.json name of an enabled row that has a `frank` object. Kernels and the TS host are not
/// rows.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RowKey(Arc<str>);

impl RowKey {
    pub fn new(name: impl Into<Arc<str>>) -> Self {
        Self(name.into())
    }

    pub fn name(&self) -> &str {
        &self.0
    }

    pub fn child(&self) -> ChildKey {
        ChildKey::Ext(Arc::clone(&self.0))
    }
}

/// A row the registry runs now: the config it was admitted under and its binary fingerprint.
pub struct RunningRow<'a, C> {
    pub config: &'a C,
    pub binary: Binary,
}

/// What a reload does to one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowChange {
    Started,
    Stopped,
    Restarted,
}

impl RowChange {
    pub fn verb(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Stopped => "stopped",
            Self::Restarted => "restarted",
        }
    }
}

/// The row changes a reload makes. An unchanged row is absent.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RowDiff(BTreeMap<RowKey, RowChange>);

impl RowDiff {
    /// A row on both sides restarts when its config or its binary fingerprint differs.
    pub fn between<C: PartialEq>(
        running: &BTreeMap<RowKey, RunningRow<'_, C>>,
        wanted: &BTreeMap<RowKey, &C>,
    ) -> Self {
        let mut changes = BTreeMap::new();
        for (key, row) in running {
            let change = match wanted.get(key) {
                None => RowChange::Stopped,
                Some(config)
                    if **config != *row.config || row.binary.started != row.binary.on_disk =>
                {
                    RowChange::Restarted
                }
                Some(_) => continue,
            };
            changes.insert(key.clone(), change);
        }
        for key in wanted.keys() {
            if !running.contains_key(key) {
                changes.insert(key.clone(), RowChange::Started);
            }
        }
        Self(changes)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn stops(&self) -> impl Iterator<Item = &RowKey> {
        self.0
            .iter()
            .filter(|(_, change)| matches!(change, RowChange::Stopped | RowChange::Restarted))
            .map(|(key, _)| key)
    }

    pub fn starts(&self) -> impl Iterator<Item = &RowKey> {
        self.0
            .iter()
            .filter(|(_, change)| matches!(change, RowChange::Started | RowChange::Restarted))
            .map(|(key, _)| key)
    }

    /// A failed start drops out of the diff. A failed restart leaves its row stopped.
    pub fn settle(self, failed: &BTreeSet<RowKey>) -> Self {
        Self(
            self.0
                .into_iter()
                .filter_map(|(key, change)| {
                    if !failed.contains(&key) {
                        return Some((key, change));
                    }
                    match change {
                        RowChange::Started => None,
                        RowChange::Restarted | RowChange::Stopped => {
                            Some((key, RowChange::Stopped))
                        }
                    }
                })
                .collect(),
        )
    }

    pub fn iter(&self) -> impl Iterator<Item = (&RowKey, RowChange)> {
        self.0.iter().map(|(key, change)| (key, *change))
    }

    /// Lays the row changes over the `Children` surface that the MCP diff filled. A kept surface
    /// passes through unchanged.
    pub fn onto(&self, children: SurfaceResult) -> SurfaceResult {
        let (mut live, next_turn, new_agent) = match children {
            SurfaceResult::Kept { .. } => return children,
            SurfaceResult::Unchanged => (Vec::new(), Vec::new(), Vec::new()),
            SurfaceResult::Applied {
                live,
                next_turn,
                new_agent,
                ..
            } => (live, next_turn, new_agent),
        };
        live.extend(
            self.iter()
                .map(|(key, change)| format!("{} {}", change.verb(), key.name())),
        );
        if live.is_empty() && next_turn.is_empty() && new_agent.is_empty() {
            return SurfaceResult::Unchanged;
        }
        SurfaceResult::Applied {
            live,
            next_turn,
            new_agent,
            new_process: Vec::new(),
        }
    }
}

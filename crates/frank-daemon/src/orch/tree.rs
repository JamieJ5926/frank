//! Session roster: admission order, parent links, depth, and the total-lane ceiling.
//!
//! The roster is identity and shape only. Concurrency lives in [`crate::orch::permit`]
//! and lifecycle lives in [`crate::orch::registry`].

use std::collections::BTreeMap;

/// One admitted lane in the roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeLane {
    pub id: String,
    /// The seat name this lane runs; a lane may not spawn its own seat.
    pub definition: String,
    pub parent: Option<String>,
    /// Root lanes sit at depth zero.
    pub depth: u16,
}

/// Refusal from [`SessionTree::register`] or [`SessionTree::register_child`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeError {
    Duplicate(String),
    ParentGone(String),
    SelfRecursion(String),
    DepthExceeded { id: String, depth: u16, max: u16 },
    TotalExceeded { max: usize },
}

impl std::fmt::Display for TreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TreeError::Duplicate(id) => write!(f, "lane already registered: {id}"),
            TreeError::ParentGone(id) => write!(f, "parent lane is unavailable: {id}"),
            TreeError::SelfRecursion(id) => write!(f, "lane cannot spawn its own definition: {id}"),
            TreeError::DepthExceeded { id, depth, max } => {
                write!(f, "lane {id} depth {depth} exceeds ceiling {max}")
            }
            TreeError::TotalExceeded { max } => write!(f, "lane total ceiling {max} reached"),
        }
    }
}

impl std::error::Error for TreeError {}

/// Admission-ordered roster of every lane in the session.
#[derive(Debug)]
pub struct SessionTree {
    max_depth: u16,
    max_total: usize,
    /// Lanes registered here that wait for room and so take no place under `max_total`.
    waiting: usize,
    lanes: BTreeMap<String, TreeLane>,
    order: Vec<String>,
}

impl SessionTree {
    pub fn new(max_depth: u16, max_total: usize) -> Self {
        Self {
            max_depth,
            max_total,
            waiting: 0,
            lanes: BTreeMap::new(),
            order: Vec::new(),
        }
    }

    pub fn max_depth(&self) -> u16 {
        self.max_depth
    }

    /// The total-lane ceiling later admissions are held to; 0 is no ceiling. Lanes already admitted stay.
    pub fn set_max_total(&mut self, max_total: usize) {
        self.max_total = max_total;
    }

    pub fn set_waiting(&mut self, waiting: usize) {
        self.waiting = waiting;
    }

    pub fn len(&self) -> usize {
        self.lanes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lanes.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&TreeLane> {
        self.lanes.get(id)
    }

    /// Depth of a registered lane, root at zero.
    pub fn depth_of(&self, id: &str) -> Option<u16> {
        self.lanes.get(id).map(|lane| lane.depth)
    }

    /// Register a root lane (no parent) or any lane with an explicit parent id.
    pub fn register(
        &mut self,
        id: &str,
        definition: &str,
        parent: Option<&str>,
    ) -> Result<TreeLane, TreeError> {
        if let Some(parent) = parent {
            return self.register_child(id, parent, definition, false);
        }
        self.admit(id, definition, None, 0)
    }

    /// Register a lane under `parent`. Self-recursion by seat name is refused unless `allow_self_seat`.
    pub fn register_child(
        &mut self,
        id: &str,
        parent: &str,
        child_definition: &str,
        allow_self_seat: bool,
    ) -> Result<TreeLane, TreeError> {
        let parent_lane = self
            .lanes
            .get(parent)
            .ok_or_else(|| TreeError::ParentGone(parent.to_owned()))?;
        if !allow_self_seat
            && parent_lane
                .definition
                .eq_ignore_ascii_case(child_definition)
        {
            return Err(TreeError::SelfRecursion(id.to_owned()));
        }
        let depth = parent_lane.depth.saturating_add(1);
        self.admit(id, child_definition, Some(parent.to_owned()), depth)
    }

    /// Register a running lane whose parent holds no slot: the parent settled while the lane still runs,
    /// so the tree no longer has it. The lane keeps the parent link and the depth its row stores. A parent
    /// admitted later links by id, so the lane stays under it.
    pub fn register_orphan(
        &mut self,
        id: &str,
        definition: &str,
        parent: &str,
        depth: u16,
    ) -> Result<TreeLane, TreeError> {
        self.admit(id, definition, Some(parent.to_owned()), depth)
    }

    fn admit(
        &mut self,
        id: &str,
        definition: &str,
        parent: Option<String>,
        depth: u16,
    ) -> Result<TreeLane, TreeError> {
        if self.lanes.contains_key(id) {
            return Err(TreeError::Duplicate(id.to_owned()));
        }
        // 0 is no ceiling. A bare `len() >= 0` comparison would refuse every lane.
        if self.max_total != 0 && self.lanes.len().saturating_sub(self.waiting) >= self.max_total {
            return Err(TreeError::TotalExceeded {
                max: self.max_total,
            });
        }
        if depth > self.max_depth {
            return Err(TreeError::DepthExceeded {
                id: id.to_owned(),
                depth,
                max: self.max_depth,
            });
        }
        let lane = TreeLane {
            id: id.to_owned(),
            definition: definition.to_owned(),
            parent,
            depth,
        };
        self.lanes.insert(id.to_owned(), lane.clone());
        self.order.push(id.to_owned());
        Ok(lane)
    }

    /// Remove a lane that was admitted but could not be made durable.
    pub fn unregister(&mut self, id: &str) {
        self.lanes.remove(id);
        self.order.retain(|known| known != id);
    }

    /// Lanes in admission order.
    pub fn roster(&self) -> impl Iterator<Item = &TreeLane> + '_ {
        self.order.iter().filter_map(|id| self.lanes.get(id))
    }
}

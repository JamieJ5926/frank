//! The running count every surface prints: leads, units and workers, with the words for them.

use std::collections::BTreeMap;

/// The running lanes by tier. `waiting` is the part of them that waits, and `machines` the count by the machine
/// name each lane's row carries; a lane whose row names no machine is in its tier and in no machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Running {
    pub leads: usize,
    pub units: usize,
    pub workers: usize,
    pub waiting: usize,
    pub machines: BTreeMap<String, usize>,
}

impl Running {
    /// Every running lane.
    pub fn total(&self) -> usize {
        self.leads + self.units + self.workers
    }

    /// `2 leads · 5 units · 6 workers`: leads only when one runs, and `nothing running` when none of them does.
    pub fn words(&self) -> String {
        if self.total() == 0 {
            return "nothing running".to_owned();
        }
        let named =
            |count: usize, one: &str| format!("{count} {one}{}", if count == 1 { "" } else { "s" });
        let rest = format!(
            "{} · {}",
            named(self.units, "unit"),
            named(self.workers, "worker")
        );
        if self.leads == 0 {
            rest
        } else {
            format!("{} · {rest}", if self.leads == 1 { "1 lead".to_owned() } else { format!("{} leads", self.leads) })
        }
    }

    /// `2L 5U 6W`: leads only when one runs.
    pub fn short(&self) -> String {
        if self.leads == 0 {
            format!("{}U {}W", self.units, self.workers)
        } else {
            format!("{}L {}U {}W", self.leads, self.units, self.workers)
        }
    }
}

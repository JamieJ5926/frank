use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Machine {
    pub id: String,
    pub resources: Vec<Resource>,
    pub state: MachineState,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineState {
    Open,
    Draining,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Resource {
    pub kind: ResourceKind,
    pub capacity: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    BuildSlot,
    /// A model server's share of model work on the machine that holds this resource. The
    /// `Resource.capacity` is the share in thousandths: `(share * 1000).round() as u64`.
    ModelShare {
        provider: String,
        share: f64,
    },
}

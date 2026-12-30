use serde::{Deserialize, Serialize};

use crate::port::CycleDirection;

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CycleModel {
    /// Which way to step; a request without the field steps forward.
    #[serde(default)]
    pub direction: CycleDirection,
}

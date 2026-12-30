use serde::{Deserialize, Serialize};

/// This daemon's checkout of the repository `repo` (a remote URL), from its `[repos]`
/// settings. Answered by `ServerMsg::Checkout`, or `repo_unmapped`. A peer needs the path to
/// push a base commit to the checkout and to fetch a lane's branch from it; the daemon that
/// owns the setting is the one source of it.
///
/// `models`, when a placing daemon sends them, are the models a lane placed here walks, in route order.
/// This daemon then checks that its own catalog and accounts give one of them a readable credential, as
/// the lane's route would, and refuses with the failure when none does, so the placer never starts a
/// lane that fails at its first call. Left out, the op is the checkout alone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Checkout {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

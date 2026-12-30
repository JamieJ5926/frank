//! The session's record of its prewalk pass: a `prewalk_pass` entry for each change of state. It
//! is kept as an unknown entry, so an older binary reads the file and carries it along.

use super::*;
use crate::session::prewalk::{HandOver, PrewalkPass};

const PASS: &str = "prewalk_pass";

impl SessionManager {
    /// Where the prewalk pass stands on the current branch: the latest `prewalk_pass` entry, or
    /// `Off` when there is none. A walking pass the user has since picked a model in is over.
    pub fn prewalk_pass(&self) -> Result<PrewalkPass> {
        let mut picked = false;
        for entry in self
            .entries_of_kinds(true, |kind| {
                matches!(kind, Kind::Unknown | Kind::ModelChange)
            })?
            .iter()
            .rev()
        {
            match &**entry {
                SessionEntry::ModelChange(change) => picked |= change.source == ModelSource::User,
                SessionEntry::Unknown(entry) if entry.kind == PASS => {
                    let pass = serde_json::from_value(Value::Object(
                        entry.rest.clone().into_iter().collect(),
                    ))
                    .with_context(|| format!("decoding {PASS} entry {}", entry.id))?;
                    return Ok(match pass {
                        PrewalkPass::Walking { .. } if picked => PrewalkPass::HandedOver {
                            reason: HandOver::Picked,
                        },
                        pass => pass,
                    });
                }
                _ => {}
            }
        }
        Ok(PrewalkPass::Off)
    }

    /// Appends the state the prewalk pass is now in.
    pub fn append_prewalk_pass(&mut self, pass: &PrewalkPass) -> Result<String> {
        let rest = serde_json::from_value(serde_json::to_value(pass)?)?;
        self.append_record(PASS, rest)
    }
}

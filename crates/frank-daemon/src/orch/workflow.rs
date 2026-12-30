//! The workflow check's verdict for a lane, recorded on the lane row when the lane settles.
//!
//! The check reads the lane's transcript against the playbook its brief named. It is computed off the
//! daemon loop after the lane settles and stored by `Orch::record_workflow`. It never alters the lane's
//! outcome: the verdict is information the row carries.

use std::path::Path;

use frank_runtime::generation::Generation;
use frank_loader::workflow_check::{DEFAULT_WORDS, Subject, check};
use frank_types::WorkflowVerdict;

/// The verdict for a lane of `seat` whose session file is `transcript`, using the seat, playbooks,
/// skills and settings of `generation`, which the caller reads from the files as they stand now.
pub fn verdict(seat: &str, transcript: Option<&Path>, generation: &Generation) -> WorkflowVerdict {
    let Some(transcript) = transcript else {
        return WorkflowVerdict::Unchecked {
            reason: "the lane has no session file".to_owned(),
        };
    };
    let seat = generation
        .seats
        .seats
        .iter()
        .find(|row| row.name == seat);
    let seat_has_todo = match frank_tools_lanes::tools::task::seat_has_todo(generation, seat) {
        Ok(has_todo) => has_todo,
        Err(error) => {
            return WorkflowVerdict::Unchecked {
                reason: format!("the seat's tool set does not resolve: {error:#}"),
            };
        }
    };
    let subject = Subject {
        transcript,
        playbooks: &generation.playbooks,
        skills: &generation.skills,
        seat_has_todo,
        // The verdict runs once the lane has settled, so no step is pending.
        active: false,
        factory: generation.settings().get::<frank_settings::factory::FactorySettings>().enabled,
        research_online: generation.settings().get::<frank_settings::research::ResearchSettings>().online,
        // This verdict reads the lane's own transcript only; `frank lane check` also reads its started children.
        children: &[],
    };
    check(&subject, false, DEFAULT_WORDS).verdict
}

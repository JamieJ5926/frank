use frank_loader::playbook_header::{Gate, Playbook};

use super::super::brief_check;
use crate::spawn_host::SpawnHost;

/// Refuses a `no-<seat>` token that turns off a seat the spawning lane's playbook makes required: its
/// header sets `<seat>_gate: required`. An optional or off gate adds no refusal here. The playbook is
/// the one `own_brief`, the brief of the lane that holds `line`, names; a lane whose brief names none,
/// or a playbook that is not loaded, adds none.
pub(super) fn refuse_required_seat(
    host: &dyn SpawnHost,
    own_brief: Option<&str>,
    agent: &str,
    line: &super::workers::WorkersLine,
) -> Result<(), String> {
    let Some(named) = own_brief.and_then(brief_check::playbook_of) else {
        return Ok(());
    };
    let stem = named.strip_suffix(".md").unwrap_or(&named);
    let Some(file) = host.playbooks().iter().find(|file| file.name() == stem) else {
        return Ok(());
    };
    let text = std::fs::read_to_string(file.path())
        .map_err(|error| format!("{}: {error}", file.path().display()))?;
    let header = Playbook::parse(stem, file.path(), &text)?;
    let gate = match agent {
        "planner" => header.gates.planner,
        "reviewer" => header.gates.reviewer,
        "verifier" => header.gates.verifier,
        _ => return Ok(()),
    };
    if gate == Gate::Required && line.forbidden().any(|seat| seat == agent) {
        return Err(format!(
            "Workers: no-{agent} refused: {stem}.md sets {agent}_gate: required"
        ));
    }
    Ok(())
}

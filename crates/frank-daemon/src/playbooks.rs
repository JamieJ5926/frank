//! `Op::Playbooks`: the playbooks a run in a folder loads, read through that run's own `Setup`.

use std::path::Path;

use anyhow::{Context as _, Result};
use frank_loader::playbook::{PlaybookFile, title_and_use};
use frank_loader::profile::BASE_DIR;
use frank_rpc::commands::playbooks::{PlaybookOrigin, PlaybookRow, Playbooks};
use frank_runtime::runtime::setup::Setup;

/// The skill whose `- **<title>.** <use>` lines say when each playbook fits.
const PLAYBOOKS_SKILL: &str = "playbooks";

/// The rows for `request`, in the order the folder's run loads them. A `name` no playbook has
/// gives no rows. Reads files, so it runs on a blocking thread.
pub(crate) fn list(request: &Playbooks) -> Result<Vec<PlaybookRow>> {
    let setup = Setup::read_in(request.cwd.clone(), None)?;
    let playbooks = setup.playbooks_collecting(&mut Vec::new())?;
    let list = setup
        .skills_collecting(&mut Vec::new(), &[])?
        .iter()
        .find(|skill| skill.name == PLAYBOOKS_SKILL)
        .and_then(|skill| std::fs::read_to_string(&skill.file_path).ok())
        .unwrap_or_default();
    playbooks
        .iter()
        .filter(|playbook| {
            request
                .name
                .as_deref()
                .is_none_or(|name| playbook.name() == name)
        })
        .map(|playbook| {
            row(
                &setup,
                &request.cwd,
                playbook,
                &list,
                request.name.is_some(),
            )
        })
        .collect()
}

fn row(
    setup: &Setup,
    cwd: &Path,
    playbook: &PlaybookFile,
    list: &str,
    whole: bool,
) -> Result<PlaybookRow> {
    let path = playbook.path();
    let file = std::fs::read_to_string(path)
        .with_context(|| format!("reading playbook {}", path.display()))?;
    // A file whose frontmatter does not parse still shows, as it is written.
    let body = frank_loader::frontmatter::parse(&file)
        .map(|parsed| parsed.body)
        .unwrap_or_else(|_| file.clone());
    let origin =
        if path.starts_with(setup.seed()) || path.starts_with(setup.agent_dir.join(BASE_DIR)) {
            PlaybookOrigin::Builtin
        } else if path.starts_with(cwd) && !path.starts_with(&setup.agent_dir) {
            PlaybookOrigin::Project
        } else {
            PlaybookOrigin::Yours
        };
    Ok(PlaybookRow {
        name: playbook.name().to_owned(),
        about: title_and_use(&body, list).unwrap_or_else(|| playbook.name().to_owned()),
        origin,
        path: path.to_path_buf(),
        body: whole.then_some(body),
        file: whole.then_some(file),
    })
}

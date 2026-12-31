use std::path::{Path, PathBuf};

use frank_lanes::children::LaneSpawnError;
use frank_loader::Seat;
use frank_loader::playbook::PlaybookFile;
use frank_loader::template::Globals;
use frank_settings::task::TaskSettings;
use frank_types::InputModality;

use crate::spawn_host::{ProjectLookup, SpawnHost};
use frank_fs::path_utils::resolve_to_cwd;

use super::Subagents;
use super::brief_check;
use super::panel_bind::panel_lines;
use super::params::{Form, TaskItem, agent_of, is_none_playbook, non_empty, relayed_ids, relayed_level};
use super::spawn::{Brief, ResearchSectionInputs, VERIFIER_SEAT};

/// The tool result text a spawn call returns. A refused item (`"lane": null`) names its reason
/// here, so the model that called `task` reads the refusal instead of believing the spawn
/// happened; the card reads the same reasons from the call's `details` (`launch_errors`).
pub(super) fn spawn_text(
    started: &[serde_json::Value],
    refused: &[(String, LaneSpawnError)],
    total: usize,
    notes: &[String],
) -> String {
    let mut text = format!(
        "Spawned children: {}",
        serde_json::to_string(started).unwrap_or_default()
    );
    if !refused.is_empty() {
        text.push_str(&format!(
            ". Refused {} of {} items:\n{}",
            refused.len(),
            total,
            refused
                .iter()
                .map(|(id, error)| format!("{id}: {}", error.message()))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    if !notes.is_empty() {
        text.push_str(&format!("\nNotes:\n{}", notes.join("\n")));
    }
    text
}

/// The item fields `lane_model_refusal` refuses whatever a lane writes in them, under the panel
/// `relayed` to it: `preset`, `profile` and `models` always, `model` and `reviewers` with no panel, `effort`
/// with no panel entry that carries a level. The lane's `task` schema leaves them out; change this
/// with the refusal.
pub(super) fn lane_refused_fields(relayed: &[String]) -> Vec<&'static str> {
    let mut fields = vec!["preset", "profile", "models"];
    if relayed.is_empty() {
        fields.extend(["model", "reviewers"]);
    }
    if !relayed_ids(relayed).iter().any(|id| relayed_level(relayed, id).is_some()) {
        fields.push("effort");
    }
    fields
}

/// The text a `task` item gives the child it spawns: its `brief_text` with the lines `brief_lines`
/// appends, then the `delegable:` scope `frank_loader` renders. The lane model gate scans this, so
/// the scan and the spawn read one text.
pub(super) fn child_text(goal: String, delegable: Option<&str>) -> String {
    let mut text = goal;
    if let Some(scope) = delegable {
        text.push_str("\ndelegable: ");
        text.push_str(scope);
    }
    text
}

/// The refusal a lane gets for a `task` item that sets a model it may not choose.
/// `preset`, `profile` and `models` are always refused; `model` is refused unless it is an id the lane's own brief names;
/// `reviewers` is refused unless every id is relayed. The brief is the text the item would produce,
/// so a panel line (`reviewers:` or `panel for <seat>:`) without the default marker, or a `Workers:` model binding in it, is
/// refused, whatever route wrote it.
/// A lane runs on the root's grant for the seat, else its `[modelRoles]` row, and only the root chat chooses a model. Names
/// every refused field on one line.
pub(super) fn lane_model_refusal(
    item: &TaskItem,
    brief: &str,
    relayed: &[String],
    seats: &[String],
) -> Option<String> {
    let seat = agent_of(item);
    let mut refused = Vec::new();
    let effort_relayed = match (non_empty(item.effort.as_deref()), non_empty(item.model.as_deref())) { (Some(effort), Some(model)) => relayed_level(relayed, model).as_deref() == Some(effort), _ => false };
    if non_empty(item.effort.as_deref()).is_some() && !effort_relayed { refused.push("effort".to_owned()); }
    if non_empty(item.preset.as_deref()).is_some() { refused.push("preset".to_owned()); }
    if non_empty(item.profile.as_deref()).is_some() { refused.push("profile".to_owned()); }
    let relayed_bare = relayed_ids(relayed);
    if let Some(model) = non_empty(item.model.as_deref()).filter(|m| !relayed_bare.iter().any(|id| id == m)) {
        refused.push(format!("model `{model}`"));
    }
    if let Some(ids) = &item.reviewers {
        if ids.is_empty() { refused.push("reviewers `[]`".to_owned()); }
        else if let Some(id) = ids.iter().find(|id| !relayed.contains(*id)) { refused.push(format!("reviewers `{id}`")); }
    }
    if let Some(pairs) = super::grants::models_pairs(item) { refused.push(format!("models `{pairs}`")); }
    if !refused.is_empty() {
        return Some(format!(
            "a lane cannot set {} for seat `{seat}`: a lane runs on the root's grant for the seat, else its `[modelRoles]` row and a model is chosen by the root. Drop {} and let the seat decide.",
            refused.join(", "),
            refused.join(" and "),
        ));
    }
    let named = panel_lines(brief, true).into_iter().filter(|line| !line.default).flat_map(|line| line.ids);
    if let Some(id) = named.into_iter().find(|id| !relayed.contains(id)) {
        return Some(format!(
            "a lane cannot name `{id}` on a reviewers: or panel for <seat>: line in a brief it passes down: a lane runs on the root's grant for the seat, else its `[modelRoles]` row and a model is chosen by the root. Drop the panel line and let the seat decide.",
        ));
    }
    let binding = super::workers::WorkersLine::parse(brief, seats)?
        .models
        .into_iter()
        .next()?;
    Some(format!(
        "a lane cannot bind `{}={}` in the brief's Workers: line: a lane runs on the root's grant for the seat, else its `[modelRoles]` row and a model is chosen by the root. Drop the Workers: model tokens and let each seat decide.",
        binding.0, binding.1,
    ))
}

/// The playbooks a run looks a name up in, in order: the `.frank/playbooks` folder of each absolute
/// directory it runs in that is trusted, then the sender's list, which ends with the shipped ones.
pub struct RunPlaybooks {
    pub playbooks: Vec<PlaybookFile>,
    /// Each directory the lookup read, with its playbooks folder and whether that folder was read.
    pub projects: Vec<ProjectFolder>,
}

/// One directory a run starts in, and its playbooks folder. An untrusted folder is named here, never read.
pub struct ProjectFolder {
    pub dir: PathBuf,
    pub folder: PathBuf,
    pub trusted: bool,
}

/// The lookup of `run_playbooks`' one place: the `cwd`, `repo` or `--cwd` directories that are absolute
/// are read through `project`; the sender's `sender` list follows, so a project's entry wins a name
/// the sender or the shipped set also holds. A folder whose lookup fails is not read, and its error is
/// printed: the run that starts there reports the same error itself, so the brief is not refused for it.
pub fn run_playbooks(
    sender: &[PlaybookFile],
    dirs: [Option<&Path>; 2],
    project: ProjectLookup,
) -> RunPlaybooks {
    let mut playbooks = Vec::new();
    let mut projects: Vec<ProjectFolder> = Vec::new();
    for dir in dirs.into_iter().flatten().filter(|dir| dir.is_absolute()) {
        if projects.iter().any(|known| known.dir.as_path() == dir) {
            continue;
        }
        let found = match project(dir) {
            Ok(found) => found,
            Err(error) => {
                eprintln!("frank: warning: the playbooks of {} are not read: {error:#}", dir.display());
                continue;
            }
        };
        playbooks.extend(found.playbooks);
        projects.push(ProjectFolder {
            dir: dir.to_path_buf(),
            folder: found.folder,
            trusted: found.trusted,
        });
    }
    playbooks.extend(sender.iter().cloned());
    RunPlaybooks { playbooks, projects }
}

impl RunPlaybooks {
    /// The text a refusal of `name` gains when an untrusted project this run skipped holds it: the
    /// project's directory and the way to trust it. Empty when no such project holds the name.
    pub fn unknown_hint(&self, name: &str) -> String {
        let file = format!("{}.md", frank_loader::brief::playbook_stem(name));
        self.projects
            .iter()
            .find(|project| !project.trusted && project.folder.join(&file).is_file())
            .map_or_else(String::new, |project| {
                format!(
                    "; the project at {} isn't trusted yet: `/trust yes` in a chat opened in that folder, then retry",
                    project.dir.display()
                )
            })
    }
}

/// The brief an item carries: its own words, or the skeleton of the playbook it names, filled with
/// the parts it writes and the playbook's own steps. Every brief gets a `playbook:` line first unless
/// its own words name one (the item's `playbook`, else `default`, as `default_playbook` gives), then
/// `with_playbook` puts the playbook's lead on top. A named brief's `task` text follows the skeleton. `briefs` is the agent's `briefs/` folder, whose skeleton beats the seed's; `seed` the rest. The names are looked up through `run_playbooks` for the item's `cwd` and `repo`.
pub(super) fn brief_text(
    item: &TaskItem,
    playbooks: &[PlaybookFile],
    project: ProjectLookup,
    chat_cwd: &Path,
    briefs: Option<&Path>,
    seed: &Path,
    globals: &Globals<'_>,
    default: &str,
) -> Result<Brief, String> {
    // A `machine` item runs on a peer, which holds its own copies: no local directory is read for it.
    // Otherwise a relative `cwd` is resolved against the chat's directory, as `cwd_of` resolves it for the
    // spawn; one that does not resolve is skipped here, and the spawn reports it.
    let (cwd, repo) = if non_empty(item.machine.as_deref()).is_some() {
        (None, None)
    } else {
        (
            non_empty(item.cwd.as_deref()).and_then(|text| resolve_to_cwd(text, chat_cwd).ok()),
            non_empty(item.repo.as_deref()).map(Path::new),
        )
    };
    let run = run_playbooks(playbooks, [cwd.as_deref(), repo], project);
    let own = match item.form()? {
        Form::Text(text) => text.to_owned(),
        Form::Named(named) => brief_check::playbook_brief(
            named.playbook,
            &named.parts,
            named.free,
            &run.playbooks,
            briefs,
            seed,
            globals,
        )
        .map_err(|error| format!("{error}{}", run.unknown_hint(named.playbook)))?,
    };
    let (line, defaulted) = if brief_check::playbook_of(&own).is_some() {
        (None, false)
    } else if let Some(name) = item.playbook() {
        (Some(name).filter(|name| !is_none_playbook(name)), false)
    } else if default.is_empty() {
        (None, false)
    } else {
        (Some(default), true)
    };
    let text = line.map_or_else(|| own.clone(), |name| format!("playbook: {name}\n{own}"));
    let text = with_playbook(text, item.machine.as_deref(), &run, globals)?;
    Ok(Brief {
        own,
        text,
        defaulted,
    })
}

/// `text` under the lead of the playbook its `playbook:` line names: the playbook's text, or
/// tools/launch-unit.sh's read-first line where `sent_body` gives none. A brief that names no playbook,
/// `none` or `n/a` comes back as it was. The task tool and `frank lane spawn` both send through this.
/// `machine` names a peer whose copy this run cannot read. `run` is the lookup `run_playbooks` made for
/// the child's `cwd` and `repo`.
pub fn with_playbook(text: String, machine: Option<&str>, run: &RunPlaybooks, globals: &Globals<'_>) -> Result<String, String> {
    let globals = &globals.for_brief(&text);
    // `n/a` is read off the whole token: `playbook_of` keeps only the part after its `/`.
    let not_applicable = frank_loader::workflow_check::playbook_named(&text)
        .is_some_and(|token| frank_loader::brief::playbook_stem(token).eq_ignore_ascii_case("n/a"));
    let text = match brief_check::playbook_of(&text).filter(|f| !not_applicable && !is_none_playbook(frank_loader::brief::playbook_stem(f))) {
        Some(file) => {
            // A host that lists no playbooks cannot tell a misspelt name from a real one.
            let lead = if run.playbooks.is_empty() {
                None
            } else {
                let playbook = frank_loader::brief::playbook_named(&run.playbooks, &file)
                    .map_err(|error| format!("{error}{}", run.unknown_hint(&file)))?;
                sent_body(machine, run, playbook, &text, globals)?
            };
            let lead = lead.unwrap_or_else(|| {
                format!("Read playbooks/{}.md as your first action, before any other tool call.", frank_loader::brief::playbook_stem(&file))
            });
            format!("{lead}\n{text}")
        }
        None => text,
    };
    Ok(text)
}

/// The lead that carries `playbook`'s text in the child's first message, in place of the read order.
/// `None` keeps the order: the child is sent to a `machine`; a trusted project it runs in holds another
/// copy of the playbook; the file is a sender project's and a trusted project it runs in lacks it; the body
/// is over the `[tools]` cap; or the file is unreadable. A file a trusted project it runs in holds is that
/// project's own, so only another copy that exists there keeps the order. An untrusted project's copy is
/// never read, so it does not count.
fn sent_body(
    machine: Option<&str>,
    run: &RunPlaybooks,
    playbook: &PlaybookFile,
    text: &str,
    globals: &Globals<'_>,
) -> Result<Option<String>, String> {
    if non_empty(machine).is_some() {
        return Ok(None);
    }
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys).map_err(|error| format!("{error:#}"))?;
    let folder = Path::new(&app.project_config_dir).join(&app.playbooks_dir_name);
    let file = playbook.path();
    let name = playbook.name();
    // A file a trusted run project holds is that project's own: its folder lacking a copy is no reason to read.
    let own_project = run
        .projects
        .iter()
        .any(|project| project.trusted && file.starts_with(&project.folder));
    let from_project = !own_project && file.parent().is_some_and(|dir| dir.ends_with(&folder));
    for project in run.projects.iter().filter(|project| project.trusted) {
        let own = project.folder.join(format!("{name}.md"));
        if (from_project || own.exists()) && own != file {
            return Ok(None);
        }
    }
    // An unreadable file keeps the read order, whose read reports the error.
    let Ok(body) = frank_loader::brief::playbook_body(playbook, globals) else {
        return Ok(None);
    };
    let body = body.trim();
    let note = format!("The full text of playbooks/{name}.md is in this message and counts as read: follow it, and do not open the file, even where a line below says to read it.");
    // A brief built from the playbook's skeleton already carries the body.
    if text.contains(body) {
        return Ok(Some(note));
    }
    if body.len() > app.tools.max_bytes || body.lines().count() > app.tools.max_lines {
        return Ok(None);
    }
    // The brief's own label stays first, whatever the body holds.
    let label = frank_loader::workflow_check::playbook_named(text).unwrap_or(name);
    Ok(Some(format!("playbook: {label}\n{note}\n<playbook>\n{body}\n</playbook>\n")))
}

/// The `# Research first` section a writer child's brief ends with, only for a child that can itself
/// spawn (`can_spawn`): a worker without the `task` tool gets none. It is added only when the brief
/// check is on: a child started without the check (`vibe_spawn`, `task.briefCheck` off) gets its
/// brief as written.
pub(super) fn research_for(
    scope: brief_check::Scope,
    can_spawn: bool,
    checks_brief: bool,
    task: &TaskSettings,
    agent_dir: &Path,
    seed: &Path,
    factory: bool,
) -> Result<Option<String>, frank_loader::brief::BriefError> {
    if !(can_spawn
        && checks_brief
        && task.brief_check
        && task.research_first
        && scope == brief_check::Scope::Writer)
    {
        return Ok(None);
    }
    frank_loader::brief::shipped_text_rendered(agent_dir, seed, "research_section.md", factory)
        .map(Some)
}

pub fn research_section_of(
    inputs: ResearchSectionInputs<'_>,
) -> Result<Option<String>, frank_loader::brief::BriefError> {
    let ResearchSectionInputs {
        catalog,
        agent_dir,
        seed,
        seat,
        defaults,
        reader_roles,
        max_depth,
        task,
        factory,
    } = inputs;
    let scope = brief_check::seat_scope(catalog, Some(seat), defaults, reader_roles, None);
    let can_spawn = super::preset_playbook::seat_can_spawn(catalog, Some(seat), defaults, reader_roles, 1, max_depth);
    research_for(scope, can_spawn, true, task, agent_dir, seed, factory)
}

/// Whether a seat reviews or verifies. A one-item call to one is a panel or check job, which the
/// inline gate never refuses: a reviewer reads a small diff on purpose.
pub(super) fn reviews_or_verifies(seat: &str, review_seat: &str) -> bool {
    seat == review_seat || seat == VERIFIER_SEAT
}

/// The first model in `seat`'s launch chain whose catalog row takes image input.
pub(super) fn image_model(subagents: &Subagents, host: &dyn SpawnHost, seat: &Seat) -> Option<String> {
    let disabled = &host.settings().disabled_providers;
    subagents.launch_models(host, seat).into_iter().find(|id| {
        host.find_model(id).is_ok_and(|row| {
            row.model.input.contains(&InputModality::Image) && !disabled.contains(&row.model.provider)
        })
    })
}

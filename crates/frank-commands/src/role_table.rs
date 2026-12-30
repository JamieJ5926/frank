//! `frank role table`: the setup a run uses, then one line per seat, per review panel member and per
//! `task.presets` entry that names a model. The setup lines name the setup, the reviews, the review
//! rounds and the default budget, each with the place it came from. Each table row shows the model
//! and where it came from, the level asked and where it came from, the level used after the clamp to
//! the model's offered levels, and the offered levels. A row whose asked level is not the used one
//! carries `asked-not-used` in the WARN column.
//!
//! A seat's model is the one a new agent of it starts on ([`seat_models`]): the chain the runtime's
//! `launch_models` resolves, walked as a lane's route walks it (`Generation::seat_start`), else the
//! default model. An entry written as `@alias` names the `modelRoles` row it resolves to, so MODEL FROM
//! gives that row's place. The asked
//! level follows `role_show`'s order: the `settings` level, else the `role.toml` reasoning, else the
//! `agent.md` header's level. `levels_field` and the runtime clamp are `role_show`'s and the runtime's.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, anyhow};
use frank_ai::catalog::{self, ModelRow};
use frank_loader::models::expand_alias;
use frank_loader::profile::{PROFILE_FILE, Profile};
use frank_loader::{RoleFolder, Seat, fold_extends, scan};
use frank_runtime::generation::Generation;
use frank_runtime::runtime::launch_models;
use frank_runtime::runtime::setup::{ProfilePlace, Setup};
use frank_settings::lanes::LanesSettings;
use frank_settings::task::{Review, TaskSettings};
use frank_settings::{Loaded, Origin};
use frank_tui::table::{Align, lines};
use frank_types::ThinkingLevel;

use crate::role_show::levels_field;

/// Prints the role table. Errors when the settings do not load. Returns `true` when a row carries
/// `asked-not-used` in the WARN column, so the caller can exit non-zero after the table is printed.
pub fn run(trust_override: Option<bool>) -> Result<bool> {
    let (report, warned) = text(trust_override)?;
    match io::stdout().lock().write_all(report.as_bytes()) {
        Ok(()) => Ok(warned),
        // A reader that closed the pipe (`frank role table | head`) is not a failure.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(warned),
        Err(error) => Err(error.into()),
    }
}

/// The setup lines, a blank line, then the table for every seat, panel member and preset, ending in
/// a newline, and whether any row warns.
fn text(trust_override: Option<bool>) -> Result<(String, bool)> {
    let setup = Arc::new(Setup::load(trust_override)?);
    let models = seat_models(&Generation::load(Arc::clone(&setup))?);
    let loaded = &setup.loaded;
    let settings = &loaded.settings;
    let mut problems = Vec::new();
    let seats = seat_folders(&setup, &mut problems);
    let task = settings.get::<TaskSettings>();
    let review_seat = &settings.get::<LanesSettings>().review_seat;
    let mut out = String::new();
    for line in setup_lines(&setup, review_seat) {
        out.push_str(&line);
        out.push('\n');
    }
    for diagnostic in &setup.selected_profile().diagnostics {
        out.push_str(&format!("warning: {diagnostic}\n"));
    }
    out.push('\n');
    let mut rows = vec![header()];
    for (name, folder) in &seats {
        let (asked, from) = seat_asked(folder, loaded);
        rows.push(match models.get(name) {
            Some(Ok(SeatModel {
                row,
                from: place,
                refusal,
            })) => {
                let model = row.model.key().to_string();
                let mut line = cells("seat", name, &model, &place.word, asked, &from, Some(row));
                if let (Some(refusal), Some(warn)) = (refusal, line.last_mut()) {
                    *warn = if warn.is_empty() {
                        refusal.clone()
                    } else {
                        format!("{refusal}; {warn}")
                    };
                }
                line
            }
            stopped => {
                // Seats that stop for one reason, such as no login, share its line.
                if let Some(Err(error)) = stopped {
                    let line = format!("{error:#}");
                    if !problems.contains(&line) {
                        problems.push(line);
                    }
                }
                cells("seat", name, "-", "-", asked, &from, None)
            }
        });
    }
    let panel_from = place_word(loaded, loaded.origin(&format!("task.panels.{review_seat}")));
    for entry in task.review_panel(review_seat) {
        let (id, level) = frank_settings::task_reviewers::split_reviewer(entry);
        let row = catalog::find(id, &setup.agent_dir).ok();
        let preset = task
            .presets
            .values()
            .find(|preset| preset.model.as_deref() == Some(id) && preset.effort.is_some());
        let (asked, from) = match level {
            Some(level) => (Some(level), "reviewers entry".to_owned()),
            None => match (preset, seats.get(review_seat.as_str())) {
                (Some(preset), _) => (preset.effort, "preset effort".to_owned()),
                (None, Some(seat)) => seat_asked(seat, loaded),
                (None, None) => (None, "-".to_owned()),
            },
        };
        rows.push(cells("panel", entry, id, &panel_from, asked, &from, row.as_ref()));
    }
    let preset_from = place_word(loaded, loaded.origin("task.presets"));
    for (name, preset) in &task.presets {
        let Some(model) = &preset.model else {
            continue;
        };
        let row = catalog::find(model, &setup.agent_dir).ok();
        let from = if preset.effort.is_some() { "preset effort" } else { "-" };
        rows.push(cells("preset", name, model, &preset_from, preset.effort, from, row.as_ref()));
    }
    for line in lines(&rows, &[Align::Left; 9]) {
        out.push_str(&line);
        out.push('\n');
    }
    for problem in &problems {
        out.push_str(&format!("{problem}\n"));
    }
    let warned = rows
        .iter()
        .skip(1)
        .any(|row| row.last().is_some_and(|warn| !warn.is_empty()));
    Ok((out, warned))
}

/// The folder of every seat the table has a row for, by name. What the scan reports goes to `problems`.
pub fn seat_folders(setup: &Setup, problems: &mut Vec<String>) -> BTreeMap<String, RoleFolder> {
    // `scan` is ascending precedence, so the last folder of a name is the one that runs.
    let mut seats = BTreeMap::new();
    for folder in scan(&setup.role_roots(), problems).into_iter().flatten() {
        seats.insert(folder.name.clone(), folder);
    }
    seats
}

/// The four lines the table opens with: the setup, the reviews, the review rounds and the default
/// budget, each followed by the place it came from.
fn setup_lines(setup: &Setup, review_seat: &str) -> Vec<String> {
    let loaded = &setup.loaded;
    let settings = &loaded.settings;
    let task = settings.get::<TaskSettings>();
    let selected = setup.selected_profile();
    let place = match setup.profile_place() {
        ProfilePlace::Run => "this run",
        ProfilePlace::Project => "project",
        ProfilePlace::Default => "default",
    };
    let review_place = place_word(loaded, loaded.origin("task.review"));
    let panel = task.review_panel(review_seat);
    let (reviews, review_from) = match task.review {
        Review::None => ("none".to_owned(), review_place),
        Review::One => ("one".to_owned(), review_place),
        Review::Panel if panel.is_empty() => ("one".to_owned(), review_place),
        Review::Panel => (
            format!("panel: {}", panel.join(", ")),
            place_word(loaded, loaded.origin(&format!("task.panels.{review_seat}"))),
        ),
    };
    let levels: Vec<(String, u32, String)> = settings
        .priority
        .iter()
        .map(|(name, level)| {
            let from = place_word(loaded, loaded.origin(&format!("priority.{name}.reviewRounds")));
            (name.clone(), level.review_rounds, from)
        })
        .collect();
    let budget = settings.get::<LanesSettings>().default_budget;
    let budget_from = place_word(loaded, loaded.origin("lanes.defaultBudget"));
    let budget_text = if budget <= 0.0 {
        format!("none ({budget_from})")
    } else {
        format!("${budget} per agent ({budget_from})")
    };
    vec![
        format!("{:<9}{} ({place})", "setup", selected.name),
        format!("{:<9}{reviews} ({review_from})", "reviews"),
        format!("{:<9}{}", "rounds", rounds_text(&levels)),
        format!("{:<9}{budget_text}", "budget"),
    ]
}

/// The review rounds of each priority level, in map order. When every level comes from one place
/// the place follows the list once; otherwise each level names its own.
fn rounds_text(levels: &[(String, u32, String)]) -> String {
    let Some((_, _, first)) = levels.first() else {
        return "none".to_owned();
    };
    let shared = levels.iter().all(|(_, _, from)| from == first);
    let items: Vec<String> = levels
        .iter()
        .map(|(name, rounds, from)| {
            if shared {
                format!("{name} {rounds}")
            } else {
                format!("{name} {rounds} ({from})")
            }
        })
        .collect();
    if shared {
        format!("{} ({first})", items.join(", "))
    } else {
        items.join(", ")
    }
}

/// The place word of a settings key: `project`, `settings`, `setup NAME`, `--config`, or `built-in`
/// when no layer set it.
fn place_word(loaded: &Loaded, origin: Option<&Origin>) -> String {
    match origin {
        None => "built-in".to_owned(),
        Some(Origin::Overlay) => "--config".to_owned(),
        Some(Origin::Profile(name)) => format!("setup {name}"),
        Some(Origin::File(_)) if origin == loaded.project_origin() => "project".to_owned(),
        Some(Origin::File(_)) => "settings".to_owned(),
    }
}

fn header() -> Vec<String> {
    ["KIND", "NAME", "MODEL", "MODEL FROM", "ASKED", "FROM", "USED", "OFFERS", "WARN"]
        .map(str::to_owned)
        .to_vec()
}

/// One table row. `USED` and `WARN` are `-` and empty when the model row is not in the catalog.
fn cells(
    kind: &str,
    name: &str,
    model: &str,
    model_from: &str,
    asked: Option<ThinkingLevel>,
    from: &str,
    row: Option<&ModelRow>,
) -> Vec<String> {
    let used = asked
        .zip(row)
        .map(|(asked, row)| frank_ai::catalog::clamp_level(asked, &frank_ai::catalog::supported_levels(row)));
    let warn = match (asked, used) {
        (Some(asked), Some(used)) if asked != used => "asked-not-used",
        _ => "",
    };
    vec![
        kind.to_owned(),
        name.to_owned(),
        model.to_owned(),
        model_from.to_owned(),
        asked.map_or_else(|| "-".to_owned(), |level| level.name().to_owned()),
        from.to_owned(),
        used.map_or_else(|| "-".to_owned(), |level| level.name().to_owned()),
        row.map_or_else(|| "-".to_owned(), levels_field),
        warn.to_owned(),
    ]
}

/// The level a seat asks for and the place it came from: the `thinkingLevelsByRole` level, else the
/// `role.toml` reasoning, else the `agent.md` header's level.
pub fn seat_asked(folder: &RoleFolder, loaded: &Loaded) -> (Option<ThinkingLevel>, String) {
    if let Some(level) = loaded
        .settings
        .thinking_levels_by_role
        .get(&folder.name)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .and_then(ThinkingLevel::from_name)
    {
        let from = place_word(loaded, loaded.origin(&format!("thinkingLevelsByRole.{}", folder.name)));
        return (Some(level), from);
    }
    match (&folder.spec.reasoning, folder.agent.thinking_level) {
        (Some(effort), _) => (
            ThinkingLevel::from_name(effort.as_str()),
            folder.sources.field("reasoning").unwrap_or("-").to_owned(),
        ),
        (None, Some(level)) => (Some(level), "agent.md".to_owned()),
        (None, None) => (None, "-".to_owned()),
    }
}

/// The model a new agent of a seat starts on, and the place that names it. `frank role list` and
/// `frank role table` both print this answer.
pub struct SeatModel {
    pub row: ModelRow,
    pub from: Place,
    /// The refusal the lane gives the seat when its route cannot start, such as every row of its chain
    /// being switched off. `row` is then the chain's first row, the model the refusal names.
    pub refusal: Option<String>,
}

/// A place that names a model: its word in the table, and its file when it has one.
pub struct Place {
    word: String,
    file: Option<PathBuf>,
}

impl Place {
    /// Where the settings key `key` was set.
    fn setting(loaded: &Loaded, key: &str) -> Self {
        Self {
            word: place_word(loaded, loaded.origin(key)),
            file: loaded.source(key).map(Path::to_path_buf),
        }
    }

    /// The `modelRoles` row an `@alias` entry names. `None` when `entry` is a model id.
    fn alias(loaded: &Loaded, entry: &str) -> Option<Self> {
        let alias = entry.trim().strip_prefix('@')?;
        Some(Self::setting(loaded, &format!("modelRoles.{alias}")))
    }

    /// The file, else the word of a place that has none.
    pub fn file_or_word(&self) -> String {
        self.file
            .as_ref()
            .map_or_else(|| self.word.clone(), |file| file.display().to_string())
    }
}

/// The model a new agent of each seat `generation` loads starts on, by seat name. A seat that cannot
/// start is the reason: the loader skipped its folder, or no model is set up for it to run on.
pub fn seat_models(generation: &Generation) -> BTreeMap<String, Result<SeatModel>> {
    let roots = generation.setup.role_roots();
    let found = scan(&roots, &mut Vec::new());
    let folders: BTreeMap<String, RoleFolder> = fold_extends(&found, roots.max_extends_depth)
        .into_iter()
        .flatten()
        .map(|folder| (folder.name.clone(), folder))
        .collect();
    let seats = &generation.seats;
    let loaded = seats.seats.iter().map(|seat| {
        let model = seat_model(generation, seat, folders.get(&seat.name));
        (seat.name.clone(), model)
    });
    let skipped = seats
        .skipped
        .iter()
        .map(|seat| (seat.name.clone(), Err(anyhow!(seat.reason.clone()))));
    loaded.chain(skipped).collect()
}

/// The model a new agent of `seat` starts on: the row its lane's route starts on over the chain a
/// launch resolves, else the default row a lane takes. `folder` is the seat's folded folder, read for
/// the place only.
fn seat_model(
    generation: &Generation,
    seat: &Seat,
    folder: Option<&RoleFolder>,
) -> Result<SeatModel> {
    let launch = launch_models(seat, None, generation);
    if let Some(start) = generation.seat_start(&launch.models)? {
        let from = named_at(generation, seat, folder, start.entry);
        let refusal = start.refusal.map(|error| format!("{error:#}"));
        return Ok(SeatModel {
            row: start.row,
            from,
            refusal,
        });
    }
    let row = generation.default_row()?;
    let set = generation.settings().default_model.as_deref();
    let from = if set.is_some_and(|id| !id.is_empty()) {
        Place::setting(&generation.setup.loaded, "defaultModel")
    } else {
        Place {
            word: "built-in".to_owned(),
            file: None,
        }
    };
    Ok(SeatModel {
        row,
        from,
        refusal: None,
    })
}

/// The place whose entry gave `seat` the `model` its launch resolved to. `launch_models` returns no
/// place, so this finds the entry that reads as `model`, looking in the order the launch does: the
/// seat's playbook header, the setup's rows, the seat's own entries, then its `modelRoles` row.
fn named_at(
    generation: &Generation,
    seat: &Seat,
    folder: Option<&RoleFolder>,
    model: &str,
) -> Place {
    let loaded = &generation.setup.loaded;
    let gives = |entry: &String| {
        expand_alias(entry, &loaded.settings.model_roles).as_deref() == Some(model)
    };
    let selected = generation.setup.selected_profile();
    let profile = &selected.profile;
    let setup_row = |table: &str, name: &str| Place {
        word: format!("setup {}", selected.name),
        file: setup_file(profile, table, name),
    };
    let playbook = seat
        .spec
        .playbook
        .as_deref()
        .and_then(|name| selected.playbook(name, &mut Vec::new()));
    if let Some(playbook) = &playbook {
        if let Some(entry) = playbook.model.as_ref().filter(|entry| gives(entry)) {
            return Place::alias(loaded, entry).unwrap_or_else(|| Place {
                word: format!("playbook {}", playbook.name),
                file: Some(playbook.path.clone()),
            });
        }
        if profile.playbooks.get(&playbook.name).is_some_and(|rows| rows.iter().any(gives)) {
            return setup_row("playbooks", &playbook.name);
        }
    }
    if profile.models.get(&seat.name).is_some_and(|rows| rows.iter().any(gives)) {
        return setup_row("models", &seat.name);
    }
    match seat.models.iter().position(gives) {
        Some(index) => Place::alias(loaded, &seat.models[index])
            .unwrap_or_else(|| seat_file(seat, folder, index)),
        None => Place::setting(loaded, &format!("modelRoles.{}", seat.name)),
    }
}

/// The `profile.toml` that holds the setup's `[table]` row `name`: the nearest one along its `extends`
/// chain, whose row wins. `None` for a row the seed ships.
fn setup_file(profile: &Profile, table: &str, name: &str) -> Option<PathBuf> {
    profile.dirs.iter().map(|dir| dir.join(PROFILE_FILE)).find(|file| {
        std::fs::read_to_string(file)
            .ok()
            .and_then(|text| text.parse::<toml::Table>().ok())
            .is_some_and(|rows| rows.get(table).is_some_and(|rows| rows.get(name).is_some()))
    })
}

/// The role folder file that holds entry `index` of the seat's own models. The `fallback_chain`
/// entries come last in that list. A plugin's seat has no folder here, so its place is its own path.
fn seat_file(seat: &Seat, folder: Option<&RoleFolder>, index: usize) -> Place {
    let fallbacks = seat.spec.fallback_chain.as_ref().map_or(0, Vec::len);
    let field = if index + fallbacks < seat.models.len() {
        "model"
    } else {
        "fallback_chain"
    };
    let sources = folder.map(|folder| &folder.sources);
    Place {
        word: sources
            .and_then(|sources| sources.field(field))
            .unwrap_or("agent.md")
            .to_owned(),
        file: sources
            .and_then(|sources| sources.field_path(field))
            .map(Path::to_path_buf)
            .or_else(|| seat.dir.clone()),
    }
}

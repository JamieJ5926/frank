//! The models part of the setup page: which model does which job, and which models he can give one.
//!
//! A job is a `modelRoles` row, or a seat that names its model itself. Seats that name the same row
//! share one job, because one change moves all of them.

use std::path::Path;

use anyhow::Result;
use frank_archive::{accounts, providers};
use frank_loader::models::expand_alias;
use frank_loader::profile::Profiles;
use frank_loader::{RETIRED_SEATS, RoleRoots, Seat, Seats};
use frank_panel_wire::CredentialInfo;
use frank_settings::Loaded;
use frank_settings::task_reviewers::split_model_level;

/// The `modelRoles` row of the chat he talks to.
pub const MAIN_CHAT: &str = "root";

/// One job as the page shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// The `modelRoles` row a change writes, or the seat's name when `fixed` says why none does.
    pub role: String,
    pub name: String,
    pub what: String,
    /// The model it has now, without any `@level`. Empty when nothing names one.
    pub model: String,
    /// No settings file or profile sets the model.
    pub model_default: bool,
    pub thinking: Option<String>,
    /// `thinkingLevelsByRole` has no row, so the level is the job's own.
    pub thinking_default: bool,
    /// The models it moves to when its own runs out, in order.
    pub fallback: Vec<String>,
    /// The other jobs that move with this one.
    pub also: Vec<String>,
    /// A model other jobs move to, not one a job starts on.
    pub spare: bool,
    /// Why the model can't be changed here.
    pub fixed: Option<String>,
}

/// One catalog model: `why` is empty when he has an account for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    pub id: String,
    pub why: Option<String>,
}

/// The settings a new agent reads: the global file with the active profile laid over it and the
/// providers that are off by default switched off.
fn settings(agent_dir: &Path) -> Result<(Loaded, frank_loader::profile::Profile)> {
    let file = agent_dir.join(frank_settings::FILE);
    let mut loaded = frank_settings::load(&file, &file, false)?;
    let seed = frank_settings::assets::seed_dir(&loaded.settings)?;
    let profile = Profiles::load(agent_dir, &seed)
        .select(&loaded.settings.active_profile)
        .profile;
    loaded.apply_profile(&profile.settings, false)?;
    let auth_dir = accounts::auth_dir(loaded.settings.auth_dir.as_deref());
    let kept = accounts::kept_provider_ids(agent_dir, auth_dir)?.ids;
    let explicit = loaded.origin("enabledProviders").is_some();
    frank_settings::apply_preset_defaults_keeping(agent_dir, &mut loaded.settings, explicit, &kept)?;
    Ok((loaded, profile))
}

fn seats(agent_dir: &Path, roles: &str) -> Seats {
    Seats::load(&RoleRoots {
        agent_dir: agent_dir.to_path_buf(),
        project: None,
        untrusted_project: None,
        roles: roles.to_owned(),
        // Only role folders are read: the old flat agent files have no configured name here.
        agents: roles.to_owned(),
        // A cycle is reported on its own, so no depth limit is needed to show the rows.
        max_extends_depth: usize::MAX,
    })
}

/// Every job. Reads files only.
pub fn jobs(agent_dir: &Path) -> Result<Vec<Job>> {
    let (loaded, profile) = settings(agent_dir)?;
    let settings = &loaded.settings;
    let rows = &settings.model_roles;
    let seats = seats(agent_dir, &settings.roles_dir).seats;
    let shown = |entry: &str| {
        let model = expand_alias(entry, rows).unwrap_or_default();
        split_model_level(&model).0.to_owned()
    };
    let level = |role: &str, own: Option<&Seat>| {
        let saved = settings.thinking_levels_by_role.get(role);
        let level = saved
            .cloned()
            .or_else(|| own.and_then(|seat| seat.thinking_level).map(|level| level.name().to_owned()))
            .or_else(|| (role == MAIN_CHAT).then(|| settings.default_thinking_level.name().to_owned()));
        (level, saved.is_none())
    };
    // A row, the model its own entry names, and whether a file sets it.
    let row_model = |role: &str| match rows.get(role) {
        Some(model) => (
            split_model_level(model.trim()).0.to_owned(),
            loaded.origin(&format!("modelRoles.{role}")).is_none(),
        ),
        None => (
            settings.default_model.clone().unwrap_or_default(),
            true,
        ),
    };

    let mut jobs: Vec<Job> = Vec::new();
    let mut spares: Vec<(String, String)> = Vec::new();
    for seat in seats.iter().filter(|seat| seat.name != MAIN_CHAT) {
        let profile_entries = profile.models.get(&seat.name);
        let entries = profile_entries.unwrap_or(&seat.models);
        let (role, fixed) = match entries.first().map(|entry| entry.trim()) {
            Some(entry) => match entry.strip_prefix('@') {
                Some(row) => (row.to_owned(), None),
                None => (
                    seat.name.clone(),
                    Some(if profile_entries.is_some() {
                        format!("Set by the profile {}.", profile.name)
                    } else {
                        "Set in this job's own file.".to_owned()
                    }),
                ),
            },
            None => (seat.name.clone(), None),
        };
        let fallback: Vec<String> = entries.iter().skip(1).map(|entry| shown(entry)).collect();
        for entry in entries.iter().skip(1) {
            if let Some(spare) = entry.trim().strip_prefix('@') {
                spares.push((spare.to_owned(), title(&seat.name)));
            }
        }
        if let Some(job) = jobs
            .iter_mut()
            .find(|job| job.role == role && job.fixed.is_none() && fixed.is_none())
        {
            // The job named after the row describes it; the rest are listed beside it.
            if seat.name == role {
                job.also.push(std::mem::replace(&mut job.name, title(&seat.name)));
                job.what = sentence(seat);
                (job.thinking, job.thinking_default) = level(&seat.name, Some(seat));
                job.fallback = fallback;
            } else {
                job.also.push(title(&seat.name));
            }
            continue;
        }
        let (model, model_default) = match (&fixed, entries.first()) {
            (Some(_), Some(entry)) => (shown(entry), false),
            _ => row_model(&role),
        };
        let (thinking, thinking_default) = level(&seat.name, Some(seat));
        jobs.push(Job {
            name: title(&seat.name),
            what: sentence(seat),
            role,
            model,
            model_default,
            thinking,
            thinking_default,
            fallback,
            also: Vec::new(),
            spare: false,
            fixed,
        });
    }

    // The main chat names no model in its file, and some rows belong to no seat.
    let chat = seats.iter().find(|seat| seat.name == MAIN_CHAT);
    for role in std::iter::once(MAIN_CHAT).chain(rows.keys().map(String::as_str)) {
        if jobs.iter().any(|job| job.role == role) {
            continue;
        }
        let backs: Vec<&str> = spares
            .iter()
            .filter(|(spare, _)| spare == role)
            .map(|(_, job)| job.as_str())
            .collect();
        // A row left behind by a renamed job is read by nothing.
        if backs.is_empty() && RETIRED_SEATS.contains(&role) {
            continue;
        }
        let what = if !backs.is_empty() {
            format!("The spare for: {}.", backs.join(", "))
        } else {
            known(role).map_or_else(
                || "Frank uses this when a job asks for it by name.".to_owned(),
                |(_, what)| what.to_owned(),
            )
        };
        let (model, model_default) = row_model(role);
        let (thinking, thinking_default) = level(role, chat.filter(|_| role == MAIN_CHAT));
        jobs.push(Job {
            role: role.to_owned(),
            name: title(role),
            what,
            model,
            model_default,
            thinking,
            thinking_default,
            fallback: Vec::new(),
            also: Vec::new(),
            spare: !backs.is_empty(),
            fixed: None,
        });
    }
    jobs.sort_by_key(|job| {
        let place = FIRST.iter().position(|(role, _, _)| *role == job.role);
        (job.spare, place.unwrap_or(FIRST.len()), job.name.clone())
    });
    Ok(jobs)
}

/// Every catalog model and whether he can use it. Runs each credential command once, as the
/// providers tab does, so it blocks.
pub fn models(agent_dir: &Path) -> Result<Vec<Model>> {
    let (loaded, _) = settings(agent_dir)?;
    Ok(providers::rows(agent_dir, &loaded.settings, None)?
        .into_iter()
        .filter(|row| !row.id.is_empty())
        .map(|row| {
            let provider = &row.provider;
            let why = if row.off {
                Some(format!("{provider} is switched off"))
            } else {
                match row.credential {
                    CredentialInfo::Unset => Some(format!("no account for {provider}")),
                    CredentialInfo::Failing { .. } => {
                        Some(format!("the key for {provider} could not be read"))
                    }
                    _ => None,
                }
            };
            Model {
                id: format!("{provider}/{}", row.id),
                why,
            }
        })
        .collect())
}

/// The jobs he meets most, in the order the page lists them, in plain words.
const FIRST: &[(&str, &str, &str)] = &[
    (MAIN_CHAT, "Main chat", "Talks with you."),
    ("lead", "Lead", "Hands out work and joins it together."),
    ("planner", "Planner", "Turns what you ask for into steps."),
    ("frank", "Unit lead", "Takes one piece of work from start to finish."),
    ("feature-builder", "Feature builder", "Builds a new feature."),
    ("implementer", "Builder", "Writes the code."),
    ("bug-fixer", "Bug fixer", "Finds out why something broke, and mends it."),
    ("diagnose", "Diagnosis", "Works out what is wrong before anything is changed."),
    ("reviewer", "Reviewer", "Reads a change with fresh eyes."),
    ("verifier", "Checker", "Runs the real thing to see that it works."),
    ("designer", "Designer", "Draws pages and screens."),
    ("researcher", "Researcher", "Looks things up and brings back sources."),
    ("explorer", "Explorer", "Reads files and answers one question."),
    ("advisor", "Advisor", "Gives a second opinion during a chat."),
];

fn known(role: &str) -> Option<(&'static str, &'static str)> {
    FIRST
        .iter()
        .find(|(name, _, _)| *name == role)
        .map(|(_, title, what)| (*title, *what))
}

fn title(role: &str) -> String {
    if let Some((title, _)) = known(role) {
        return title.to_owned();
    }
    let words = role.replace('-', " ");
    let mut chars = words.chars();
    chars
        .next()
        .map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

/// What a job is: the page's own words, else the first sentence of the seat's description.
fn sentence(seat: &Seat) -> String {
    if let Some((_, what)) = known(&seat.name) {
        return what.to_owned();
    }
    let text = seat.description.trim();
    text.split_once(". ")
        .map_or_else(|| text.to_owned(), |(first, _)| format!("{first}."))
}

//! Which profile a resumed session runs under.
//!
//! A session records the profile it ran under (`profile_applied`) and keeps a snapshot of it
//! beside its file, so a profile folder that changed, broke or vanished never strands it. The
//! decision is one pure function, [`decide`], from the recorded profile, the snapshot and what the
//! profile files say now, to one [`Outcome`].
//! Nothing here refuses a start over a profile.

use std::sync::OnceLock;

use anyhow::Result;
use frank_loader::profile::Selected;

use crate::runtime::setup::{Setup, profile_snapshot};
use frank_settings::safe;
use frank_session::session::{ModelSource, ProfileRecord, SessionManager};

static BINARY: OnceLock<&'static str> = OnceLock::new();

/// Names the build this process runs, for the `binary` a session records. The first call wins.
pub fn set_binary(sha: &'static str) {
    let _ = BINARY.set(sha);
}

fn binary() -> &'static str {
    BINARY.get().copied().unwrap_or("unknown")
}

/// What the profile files say now for the profile the session asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum Current {
    /// The profile loaded without a diagnostic.
    Valid(Selected),
    /// The profile is missing or failed to load. Holds the selection the loader fell back to,
    /// which carries the diagnostics.
    Unusable(Selected),
}

impl Current {
    pub fn of(selected: Selected) -> Self {
        if selected.diagnostics.is_empty() {
            Self::Valid(selected)
        } else {
            Self::Unusable(selected)
        }
    }
}

/// What a session does about its profile when it opens.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The session records no profile: a new session, or a file an older build wrote. Run the
    /// current selection and record it. `picked` is a profile the user chose for this run.
    Fresh { selected: Selected, picked: bool },
    /// The profile's content is the recorded content. Continue without a word, unless the user
    /// picked it, which records the pick.
    Same { selected: Selected, picked: bool },
    /// The profile loads and differs from the record. It applies from the next turn; the session
    /// records the change.
    Changed {
        selected: Selected,
        from: ProfileRecord,
        picked: bool,
    },
    /// The recorded profile is missing or fails to load, and its snapshot is here: run from the
    /// snapshot.
    Snapshot { snapshot: Selected, warning: String },
    /// The recorded profile is missing or fails to load and its snapshot is gone too: run on the
    /// loader's fallback selection, `default`.
    Fallback { selected: Selected, warning: String },
}

/// The one rule of resume. `snapshot` is the snapshot of `recorded.fingerprint`, when it is
/// there and intact; it matters only when `current` is unusable.
pub fn decide(
    recorded: Option<&ProfileRecord>,
    snapshot: Option<Selected>,
    current: Current,
    picked: bool,
) -> Outcome {
    let Some(recorded) = recorded else {
        return Outcome::Fresh {
            selected: match current {
                Current::Valid(selected) | Current::Unusable(selected) => selected,
            },
            picked,
        };
    };
    match current {
        Current::Valid(selected) => {
            if selected.fingerprint() == recorded.fingerprint {
                Outcome::Same { selected, picked }
            } else {
                Outcome::Changed {
                    selected,
                    from: recorded.clone(),
                    picked,
                }
            }
        }
        Current::Unusable(fallback) => {
            let why = fallback.diagnostics.join("; ");
            let short = short(&recorded.fingerprint);
            match snapshot {
                Some(snapshot) => Outcome::Snapshot {
                    warning: format!(
                        "warning: profile `{}` cannot load now ({why}); this session runs from its recorded snapshot {short}",
                        recorded.name
                    ),
                    snapshot,
                },
                None => Outcome::Fallback {
                    warning: format!(
                        "warning: profile `{}` cannot load now ({why}) and its snapshot {short} is missing; this session runs on `{}`",
                        recorded.name, fallback.name
                    ),
                    selected: fallback,
                },
            }
        }
    }
}

fn short(fingerprint: &str) -> &str {
    &fingerprint[..fingerprint.len().min(12)]
}

/// Picks the profile `setup` builds under for the session just opened, before anything is built
/// from it. A session that records a profile resumes under that profile unless the run pinned
/// another. The snapshot pins into the setup when the recorded profile cannot load.
pub fn resolve(setup: &mut Setup, session: &SessionManager, picked: bool) -> Result<Outcome> {
    let recorded = session.profile_record()?;
    // A recorded profile that the setup already selects (the project's or the default's) is not pinned,
    // unless the session recorded it as chosen: a pin would make it a chat choice and hide the project's
    // own `modelRoles` rows.
    if let (Some(recorded), None) = (&recorded, &setup.profile_override)
        && (recorded.chosen || recorded.name != setup.selected_profile().name)
    {
        setup.override_profile(Some(recorded.name.clone()))?;
    }
    let current = Current::of(setup.selected_profile());
    let snapshot = match (&current, &recorded, session.snapshot_dir()) {
        (Current::Unusable(_), Some(recorded), Some(dir)) => {
            profile_snapshot::read(dir, &recorded.fingerprint)
        }
        _ => None,
    };
    let outcome = decide(recorded.as_ref(), snapshot, current, picked);
    if let Outcome::Snapshot { snapshot, .. } = &outcome {
        setup.pinned = Some(snapshot.clone());
        setup.layer()?;
    }
    Ok(outcome)
}

/// Writes what `outcome` owes the session file and returns the lines the user sees. A session in
/// memory has no file to write.
pub fn record(session: &mut SessionManager, outcome: &Outcome) -> Result<Vec<String>> {
    match outcome {
        Outcome::Fresh { selected, picked } => {
            apply(session, selected, *picked)?;
            Ok(Vec::new())
        }
        Outcome::Same { selected, picked } => {
            let fingerprint = snapshot_of(session, selected)?;
            if *picked {
                record_applied(session, selected, fingerprint, true)?;
            }
            Ok(Vec::new())
        }
        Outcome::Changed {
            selected,
            from,
            picked,
        } => {
            let new = apply_record(session, selected, *picked || from.chosen)?;
            session.append_profile_changed(from, &new)?;
            session.append_profile_applied(&new)?;
            Ok(vec![format!(
                "profile `{}` changed since this session last ran ({} to {}); it applies from the next turn",
                new.name,
                short(&from.fingerprint),
                short(&new.fingerprint)
            )])
        }
        Outcome::Snapshot { warning, .. } | Outcome::Fallback { warning, .. } => {
            Ok(vec![warning.clone()])
        }
    }
}

/// Records that the session now runs under `selected`, once: a profile already recorded as the
/// latest, with the same pick, is not appended again. `picked` marks a profile the user chose.
pub fn apply(session: &mut SessionManager, selected: &Selected, picked: bool) -> Result<()> {
    let fingerprint = snapshot_of(session, selected)?;
    record_applied(session, selected, fingerprint, picked)
}

/// [`apply`] once the snapshot of `selected` is written and its fingerprint known. A session that
/// already recorded the profile as chosen keeps it chosen.
fn record_applied(
    session: &mut SessionManager,
    selected: &Selected,
    fingerprint: String,
    picked: bool,
) -> Result<()> {
    let held = session.profile_record()?;
    let record = ProfileRecord {
        name: selected.name.clone(),
        fingerprint,
        binary: binary().to_owned(),
        chosen: picked || held.as_ref().is_some_and(|held| held.chosen),
    };
    if held.as_ref().is_some_and(|held| {
        held.name == record.name && held.fingerprint == record.fingerprint && held.chosen == record.chosen
    }) {
        return Ok(());
    }
    // A change of pick alone is not a change of profile: no `profile_changed` row for it.
    if let Some(from) = held
        .as_ref()
        .filter(|held| held.name != record.name || held.fingerprint != record.fingerprint)
    {
        session.append_profile_changed(from, &record)?;
    }
    session.append_profile_applied(&record)?;
    Ok(())
}

fn apply_record(session: &mut SessionManager, selected: &Selected, chosen: bool) -> Result<ProfileRecord> {
    Ok(ProfileRecord {
        name: selected.name.clone(),
        fingerprint: snapshot_of(session, selected)?,
        binary: binary().to_owned(),
        chosen,
    })
}

/// Writes the snapshot of `selected` beside the session file and returns its fingerprint.
fn snapshot_of(session: &SessionManager, selected: &Selected) -> Result<String> {
    match session.snapshot_dir() {
        Some(dir) => profile_snapshot::write(dir, selected),
        None => Ok(selected.fingerprint()),
    }
}

/// Writes what a session owes when the profile it records is the one already loaded: a new session
/// records it, and a session that holds it refreshes its snapshot. The same lines a full resume
/// writes, without the load that reads the profile files.
#[inline(never)]
pub async fn record_kept(
    setup: &Setup,
    session: &mut SessionManager,
    picked: bool,
) -> Result<Vec<String>> {
    let selected = setup.selected_profile();
    // The snapshot is durable before the record is appended.
    let fingerprint = match session.snapshot_dir() {
        Some(dir) => {
            let dir = dir.to_path_buf();
            profile_snapshot::write_off_thread(&dir, &selected).await?
        }
        None => selected.fingerprint(),
    };
    if session.profile_record()?.is_none() {
        record_applied(session, &selected, fingerprint, picked)?;
    }
    Ok(Vec::new())
}

/// Resolves and records the profile of the session just opened. Kept out of the caller's frame:
/// the daemon builds a chat on a thread whose stack has little margin.
#[inline(never)]
pub fn settle(setup: &mut Setup, session: &mut SessionManager, picked: bool) -> Result<Vec<String>> {
    let outcome = resolve(setup, session, picked)?;
    record(session, &outcome)
}

/// Whether a run records and resumes profiles at all: not on the safe floor.
pub fn applies() -> bool {
    !safe::active()
}

/// The candidates for the model a session opens on, each a `provider/id` selector (a launch is
/// whatever `--model` named).
#[derive(Debug, Default, Clone, Copy)]
pub struct ModelCandidates<'a> {
    pub launch: Option<&'a str>,
    pub user: Option<&'a str>,
    pub profile: Option<&'a str>,
    pub restored: Option<&'a str>,
    /// The role's own `modelRoles` row, the default the picker's save-as-default wrote. It ranks
    /// below `restored`, so a resumed session still opens on the model it recorded.
    pub role_default: Option<&'a str>,
}

/// The model a session opens on and why. One rule for open, resume, daemon attach and `/profile`:
/// `--model` on this launch, then the model the user picked in the session since its profile last
/// took effect, then the profile's `root` row, then the model the session file held, then the
/// role's `modelRoles` row.
pub fn choose_model(candidates: ModelCandidates<'_>) -> Option<(ModelSource, &str)> {
    [
        (ModelSource::Launch, candidates.launch),
        (ModelSource::User, candidates.user),
        (ModelSource::Profile, candidates.profile),
        (ModelSource::Restored, candidates.restored),
        (ModelSource::Restored, candidates.role_default),
    ]
    .into_iter()
    .find_map(|(source, selector)| selector.map(|selector| (source, selector)))
}

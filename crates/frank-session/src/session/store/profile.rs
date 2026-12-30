//! The session's record of its profile: `profile_applied` when a profile starts or changes, and
//! `profile_changed` when a resume finds the profile's content differs. Both are kept as unknown
//! entries, so an older binary reads the file and carries them along.

use super::*;
use crate::session::entries::ProfileRecord;

const APPLIED: &str = "profile_applied";
const CHANGED: &str = "profile_changed";

impl SessionManager {
    /// The profile the latest `profile_applied` entry on the current branch names, or `None` for a
    /// session no profile-aware build has written to.
    pub fn profile_record(&self) -> Result<Option<ProfileRecord>> {
        Ok(self
            .entries_of_kinds(true, |kind| matches!(kind, Kind::Unknown))?
            .into_iter()
            .rev()
            .find_map(|entry| {
                let SessionEntry::Unknown(entry) = &*entry else {
                    return None;
                };
                (entry.kind == APPLIED)
                    .then(|| {
                        serde_json::from_value(Value::Object(
                            entry.rest.clone().into_iter().collect(),
                        ))
                        .ok()
                    })
                    .flatten()
            }))
    }

    /// The model the user picked in this session since the profile last took effect: the latest
    /// `model_change` marked `User` that no `profile_applied` entry, and no model the profile or a
    /// launch set, follows. `None` when the profile or a launch has spoken since the user last did.
    pub fn user_model_pick(&self) -> Result<Option<SessionModel>> {
        for entry in self
            .entries_of_kinds(true, |kind| {
                matches!(kind, Kind::Unknown | Kind::ModelChange)
            })?
            .iter()
            .rev()
        {
            match &**entry {
                SessionEntry::ModelChange(change) => match change.source {
                    ModelSource::User => {
                        return Ok(Some(SessionModel {
                            provider: change.provider.clone(),
                            model_id: change.model_id.clone(),
                        }));
                    }
                    ModelSource::Profile | ModelSource::Launch => return Ok(None),
                    ModelSource::Restored | ModelSource::Promotion => {}
                },
                SessionEntry::Unknown(entry) if entry.kind == APPLIED => return Ok(None),
                _ => {}
            }
        }
        Ok(None)
    }

    /// The directory beside the session file where profile snapshots live, or `None` for a
    /// session kept in memory.
    pub fn snapshot_dir(&self) -> Option<&Path> {
        self.file.as_deref().and_then(Path::parent)
    }

    /// Appends the profile the session now runs under.
    pub fn append_profile_applied(&mut self, record: &ProfileRecord) -> Result<String> {
        self.append_record(APPLIED, profile_fields(record))
    }

    /// Appends that a resume found the profile's content changed from `old` to `new`.
    pub fn append_profile_changed(
        &mut self,
        old: &ProfileRecord,
        new: &ProfileRecord,
    ) -> Result<String> {
        self.append_record(
            CHANGED,
            HashMap::from([
                ("old".to_owned(), Value::Object(profile_fields_map(old))),
                ("new".to_owned(), Value::Object(profile_fields_map(new))),
            ]),
        )
    }

    pub(super) fn append_record(
        &mut self,
        kind: &str,
        rest: HashMap<String, Value>,
    ) -> Result<String> {
        let entry = SessionEntry::Unknown(super::super::entries::UnknownEntry {
            kind: kind.to_owned(),
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            rest,
        });
        self.push(entry)
    }
}

fn profile_fields_map(record: &ProfileRecord) -> serde_json::Map<String, Value> {
    match serde_json::to_value(record) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    }
}

fn profile_fields(record: &ProfileRecord) -> HashMap<String, Value> {
    profile_fields_map(record).into_iter().collect()
}

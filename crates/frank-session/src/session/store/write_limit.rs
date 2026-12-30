//! The session's record of its `/freeze` write limit: `custom` entries of type `write_limit`, each
//! holding `{"dir": <string or null>}`. The newest in the whole file is in force, not the newest on
//! the branch, so neither a tree move nor a rewind lifts the limit. A fork or clone builds a new
//! file, so each carries the newest record over, a lifted limit included.

use super::*;

/// The `customType` of a write-limit entry.
pub const WRITE_LIMIT: &str = "write_limit";

#[derive(serde::Deserialize)]
struct Recorded {
    dir: Option<String>,
}

impl SessionManager {
    /// The directory the newest `write_limit` entry records, or `None` when that entry lifts the
    /// limit or the file holds none. An entry that does not parse is an error, not a lifted limit.
    pub fn write_limit(&self) -> Result<Option<String>> {
        Ok(self.write_limit_record()?.flatten())
    }

    /// The newest `write_limit` record: `None` when the file holds none, `Some(None)` when it
    /// lifts the limit.
    pub(super) fn write_limit_record(&self) -> Result<Option<Option<String>>> {
        for entry in self
            .entries_of_kinds(false, |kind| kind == Kind::Unknown)?
            .iter()
            .rev()
        {
            let SessionEntry::Unknown(entry) = &**entry else {
                continue;
            };
            if entry.kind == "custom"
                && entry.rest.get("customType").and_then(Value::as_str) == Some(WRITE_LIMIT)
            {
                let content = entry
                    .rest
                    .get("content")
                    .and_then(Value::as_str)
                    .context("a write_limit entry has no content")?;
                return Ok(Some(serde_json::from_str::<Recorded>(content)?.dir));
            }
        }
        Ok(None)
    }

    /// Records `source`, the record of the file this session was rewritten or branched from,
    /// unless this session's newest record already says the same.
    pub(super) fn carry_write_limit(&mut self, source: Option<Option<String>>) -> Result<()> {
        let Some(dir) = source else {
            return Ok(());
        };
        if self.write_limit_record()?.as_ref() != Some(&dir) {
            self.append_custom(WRITE_LIMIT, &serde_json::json!({ "dir": dir }).to_string())?;
        }
        Ok(())
    }
}

//! The playbook-to-role table. `lanes.playbookRoles` names a TOML file that maps each playbook stem
//! to the seat a pool unit runs as, so a unit's brief decides its seat by the playbook it names:
//!
//! ```toml
//! [playbook.bug-fix]
//! role = "bug-fixer"
//! shape = "unit"
//! loop = false
//! ```
//!
//! `shape` is `Frank unit` (one goal and one file set) or `lead` (two or more independent sub-units, a loop
//! with a measured target, or a program of units). A brief states the shape it asks for on a
//! `shape:` line; no such line asks for nothing.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Context;
use serde::Deserialize;
use serde::de::IntoDeserializer;

use crate::brief::playbook_stem;

/// The shape a playbook's table entry gives, or a brief asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Shape {
    Unit,
    Lead,
}

/// One playbook's entry in the table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaybookRole {
    pub role: String,
    pub shape: Shape,
    #[serde(rename = "loop", default)]
    pub r#loop: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    #[serde(default)]
    playbook: BTreeMap<String, PlaybookRole>,
    /// The role a playbook with no row runs as. `[defaults] role = "Frank unit"`.
    #[serde(default)]
    defaults: Option<Defaults>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Defaults {
    role: String,
}

fn read_table(table: &Path) -> anyhow::Result<Table> {
    let text =
        std::fs::read_to_string(table).with_context(|| format!("reading {}", table.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing {}", table.display()))
}

/// The entry for `playbook` in the table at `table`, matched on its name without `.md`. `None` when
/// the table holds no entry for it; a table that cannot be read or parsed is an error.
pub fn role_for(table: &Path, playbook: &str) -> anyhow::Result<Option<PlaybookRole>> {
    Ok(read_table(table)?.playbook.get(playbook_stem(playbook)).cloned())
}

/// The role a playbook with no entry runs as: the table's `[defaults] role`, or `None` when the
/// table names none.
pub fn default_role(table: &Path) -> anyhow::Result<Option<String>> {
    Ok(read_table(table)?.defaults.map(|defaults| defaults.role))
}

/// The shape a brief asks for on its `shape:` line, or `None` when it has no such line or names
/// neither shape.
pub fn requested_shape(brief: &str) -> Option<Shape> {
    brief.lines().find_map(|line| {
        let value = line.trim().strip_prefix("shape:")?.trim().to_ascii_lowercase();
        let shape: Result<Shape, serde::de::value::Error> = Shape::deserialize(value.into_deserializer());
        shape.ok()
    })
}

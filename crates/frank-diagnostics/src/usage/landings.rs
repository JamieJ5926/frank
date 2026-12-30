//! `frank usage --landings --group-by`: the landing record `gate.landingsFile` names, counted by
//! hour and by kind. A pure function of the file: the caller resolves its path.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::bail;
use chrono::NaiveDateTime;

use crate::table::{Align, Table};

const TIME_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";
/// `YYYY-MM-DDTHH`: the time's first 13 characters.
const HOUR_LEN: usize = 13;

/// One key the landing rows group by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Hour,
    Kind,
}

impl Group {
    fn name(self) -> &'static str {
        match self {
            Group::Hour => "hour",
            Group::Kind => "kind",
        }
    }
}

/// The comma-separated `--group-by` value, in the order named, each key once.
pub fn parse_groups(text: &str) -> anyhow::Result<Vec<Group>> {
    let mut groups = Vec::new();
    for token in text.split(',') {
        let group = match token {
            "hour" => Group::Hour,
            "kind" => Group::Kind,
            other => bail!("unrecognised --group-by {other} for --landings"),
        };
        if !groups.contains(&group) {
            groups.push(group);
        }
    }
    Ok(groups)
}

/// The counts of the landing rows in `file`, one row per distinct key, sorted ascending. A row
/// with fewer than four tab-separated fields, or a time that does not parse, is skipped.
pub fn grouped_text<T: Table>(file: &Path, groups: &[Group], json: bool) -> String {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return format!("No landings: {} does not exist yet.\n", file.display());
        }
        Err(error) => return format!("cannot read {}: {error}\n", file.display()),
    };
    let mut counts: BTreeMap<Vec<String>, u64> = BTreeMap::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 4 || NaiveDateTime::parse_from_str(fields[0], TIME_FORMAT).is_err() {
            continue;
        }
        let hour = &fields[0][..HOUR_LEN];
        let kind = fields
            .get(4)
            .filter(|kind| !kind.is_empty())
            .copied()
            .unwrap_or("-");
        let key = groups
            .iter()
            .map(|group| match group {
                Group::Hour => hour.to_owned(),
                Group::Kind => kind.to_owned(),
            })
            .collect();
        *counts.entry(key).or_default() += 1;
    }
    if json {
        return json_text(groups, &counts);
    }
    let mut rows: Vec<Vec<String>> = vec![
        groups
            .iter()
            .map(|group| group.name().to_owned())
            .chain(["count".to_owned()])
            .collect(),
    ];
    for (key, count) in &counts {
        rows.push(key.iter().cloned().chain([count.to_string()]).collect());
    }
    let mut aligns = vec![Align::Left; groups.len()];
    aligns.push(Align::Right);
    let mut text = String::new();
    for line in T::lines(&rows, &aligns) {
        text.push_str(&line);
        text.push('\n');
    }
    text
}

/// A JSON array with one object per row, keyed by the selected groups and `count`.
fn json_text(groups: &[Group], counts: &BTreeMap<Vec<String>, u64>) -> String {
    let rows: Vec<serde_json::Value> = counts
        .iter()
        .map(|(key, count)| {
            let mut row: serde_json::Map<String, serde_json::Value> = groups
                .iter()
                .zip(key)
                .map(|(group, value)| (group.name().to_owned(), serde_json::json!(value)))
                .collect();
            row.insert("count".to_owned(), serde_json::json!(count));
            serde_json::Value::Object(row)
        })
        .collect();
    format!("{}\n", serde_json::Value::Array(rows))
}

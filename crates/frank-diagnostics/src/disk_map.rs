//! The disk-map rows of `frank doctor`: where the disk goes and what cleans each place, from
//! `<agent>/data/disk-map.tsv`, which `tools/lane-reclaim.py` writes on each `--delete` pass. Doctor
//! only reads that one file, so the rows cost no walk and print before the slow checks. No row fails.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;

use chrono::{DateTime, FixedOffset, NaiveDate};
use frank_runtime::runtime::setup::Setup;

use crate::doctor::Check;

const NAME: &str = "disk map";
/// The first line of the map, as the writer writes it.
const HEADER: &str = "date\tmeasured_at\tplace\tpath\tbytes\towner\tclass\tchange\tcleaned_by";
/// The place name of a volume's free space: one row per volume, its `path` the volume's top folder.
const FREE: &str = "free";
const BYTES_PER_GB: f64 = 1_073_741_824.0;

/// One line of the map.
struct Row<'a> {
    measured_at: DateTime<FixedOffset>,
    place: &'a str,
    path: &'a str,
    /// `None` where the writer could not measure the place on its last attempt (an empty cell).
    bytes: Option<u64>,
    owner: &'a str,
    class: &'a str,
    /// The change against the place's previous day, `None` where the writer wrote `n/a`.
    change: Option<i64>,
    cleaned_by: &'a str,
}

/// The `disk map` rows: one per place, one per volume's free space, or one row that names why the
/// map cannot be read. Doctor reads the file; it never measures a place.
pub(crate) fn rows(setup: &Setup) -> Vec<Check> {
    let map = setup.agent_dir.join("data").join("disk-map.tsv");
    let bytes = match fs::read(&map) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return vec![Check::pass(NAME, "no map yet")];
        }
        Err(error) => {
            return vec![Check::pass(NAME, format!("{} unreadable: {error}", map.display()))];
        }
    };
    let parsed = std::str::from_utf8(&bytes)
        .map_err(|error| error.to_string())
        .and_then(newest_rows);
    match parsed {
        Ok(list) if list.is_empty() => {
            vec![Check::pass(NAME, format!("{} has no rows yet", map.display()))]
        }
        Ok(list) => list.iter().map(row_check).collect(),
        Err(error) => vec![Check::pass(NAME, format!("{} malformed: {error}", map.display()))],
    }
}

/// The newest row of each place, and of each volume's free space, in print order: places by name,
/// then the free rows by volume. The writer measures one place per pass, so a place's newest row can be from an earlier day than
/// another's.
/// Rows are compared by their `measured_at` instant, as the writer compares them.
fn newest_rows(text: &str) -> Result<Vec<Row<'_>>, String> {
    let mut lines = text.lines();
    match lines.next() {
        Some(HEADER) => {}
        Some(header) => return Err(format!("the header is `{header}`")),
        None => return Err("the file is empty".to_owned()),
    }
    let mut newest: BTreeMap<(bool, &str), Row<'_>> = BTreeMap::new();
    for (index, line) in lines.enumerate() {
        let number = index + 2;
        let cells: Vec<&str> = line.split('\t').collect();
        let [date, measured_at, place, path, bytes, owner, class, change, cleaned_by] = cells[..] else {
            return Err(format!("line {number} has {} fields, not 9", cells.len()));
        };
        NaiveDate::parse_from_str(date, "%Y-%m-%d")
            .map_err(|error| format!("line {number} date `{date}`: {error}"))?;
        let row = Row {
            measured_at: DateTime::parse_from_rfc3339(measured_at)
                .map_err(|error| format!("line {number} measured_at `{measured_at}`: {error}"))?,
            place,
            path,
            bytes: match bytes {
                "" => None,
                cell => Some(
                    cell.parse::<u64>()
                        .map_err(|error| format!("line {number} bytes `{bytes}`: {error}"))?,
                ),
            },
            owner,
            class,
            change: match change {
                "n/a" => None,
                cell => Some(
                    cell.parse::<i64>()
                        .map_err(|error| format!("line {number} change `{cell}`: {error}"))?,
                ),
            },
            cleaned_by,
        };
        let key = if place == FREE { (true, path) } else { (false, place) };
        let newer = newest
            .get(&key)
            .is_none_or(|old| row.measured_at >= old.measured_at);
        if newer {
            newest.insert(key, row);
        }
    }
    Ok(newest.into_values().collect())
}

/// The printed row of one map line: a place with its size and what writes and cleans it, or a
/// volume's free space.
fn row_check(row: &Row<'_>) -> Check {
    let Some(bytes) = row.bytes else {
        return Check::pass(
            row.place.to_owned(),
            format!("not measured on its last attempt, owner {}, cleaned_by {}", row.owner, row.cleaned_by),
        );
    };
    let gb = bytes as f64 / BYTES_PER_GB;
    if row.place == FREE {
        return Check::pass(FREE, format!("free on {} {gb:.1} GB", row.path));
    }
    let change = match row.change {
        Some(bytes) => format!("{:+.1} GB", bytes as f64 / BYTES_PER_GB),
        None => "n/a".to_owned(),
    };
    Check::pass(
        row.place.to_owned(),
        format!(
            "{gb:.1} GB, owner {}, class {}, change {change}, cleaned_by {}",
            row.owner, row.class, row.cleaned_by
        ),
    )
}

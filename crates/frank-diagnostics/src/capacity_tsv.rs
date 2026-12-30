//! One pass over `capacity.tsv` for the doctor's rss and cpu rows.

use chrono::{DateTime, NaiveDateTime, NaiveTime, Timelike};

/// The sort key of a row's timestamp: twice its whole epoch seconds, plus one for a leap second (`:60`).
/// The key orders as the `NaiveDateTime` it came from: a `:60` row sits after its `:59` and before the
/// next minute's `:00`, as in the base parse.
fn key_of(ts: NaiveDateTime) -> i64 {
    // chrono stores a leap second as `:59` with nanos >= 1e9, and `timestamp()` already gives `:59`.
    let leap = ts.nanosecond() >= 1_000_000_000;
    ts.and_utc().timestamp() * 2 + i64::from(leap)
}

/// Calls `visit` once per row of `tsv` whose first field parses as a timestamp at or after `since`, in
/// file order with duplicates kept. Each call gets that row's key (see `key_of`) and the figure of each
/// of `columns`, `None` where the header lacks the column or the cell is missing or does not parse. A
/// row whose first field does not parse, or is before `since`, is skipped whole.
pub(crate) fn for_each_row(
    tsv: &str,
    columns: &[&str],
    since: NaiveDateTime,
    mut visit: impl FnMut(i64, &[Option<f64>]),
) {
    let mut lines = tsv.lines();
    let Some(header) = lines.next() else {
        return;
    };
    let indexes: Vec<Option<usize>> = columns
        .iter()
        .map(|column| header.split('\t').position(|name| name == *column))
        .collect();
    let mut figures: Vec<Option<f64>> = vec![None; columns.len()];
    for line in lines {
        let Some(ts) = line
            .split('\t')
            .next()
            .and_then(|cell| NaiveDateTime::parse_from_str(cell, "%Y-%m-%dT%H:%M:%S").ok())
        else {
            continue;
        };
        if ts < since {
            continue;
        }
        for (figure, index) in figures.iter_mut().zip(&indexes) {
            *figure = index
                .and_then(|index| line.split('\t').nth(index))
                .and_then(|cell| cell.trim().parse::<f64>().ok());
        }
        visit(key_of(ts), &figures[..]);
    }
}

/// The `column` figures of the rows stamped at or after `since`, with their local timestamps.
/// A row short of the column, or whose cell does not parse, is skipped. A header without the column
/// returns at once, without reading the rows.
pub(crate) fn rss_samples(
    tsv: &str,
    column: &str,
    since: NaiveDateTime,
) -> Vec<(NaiveDateTime, f64)> {
    let mut lines = tsv.lines();
    let Some(index) = lines
        .next()
        .and_then(|header| header.split('\t').position(|name| name == column))
    else {
        return Vec::new();
    };
    lines
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            let ts = NaiveDateTime::parse_from_str(fields.first()?, "%Y-%m-%dT%H:%M:%S").ok()?;
            let mib = fields.get(index)?.trim().parse().ok()?;
            (ts >= since).then_some((ts, mib))
        })
        .collect()
}

/// The timestamp a `for_each_row` key stands for; the inverse of `key_of`. `None` only for seconds
/// outside chrono's range, which no parsed `%Y-%m-%dT%H:%M:%S` stamp can give.
pub(crate) fn stamp_at(key: i64) -> Option<NaiveDateTime> {
    let leap = key.rem_euclid(2) == 1;
    let at = DateTime::from_timestamp(key.div_euclid(2), 0)?.naive_utc();
    if !leap {
        return Some(at);
    }
    let time = NaiveTime::from_hms_nano_opt(at.hour(), at.minute(), at.second(), 1_000_000_000)?;
    Some(at.date().and_time(time))
}

//! The local time a blocked finish-plan row's blocker names.
//!
//! Source: none (new code)

use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use regex::Regex;

/// The instant a blocker's time names, local time, or `None` when it names no time.
///
/// A clock time with no date is today's, so the caller compares it with the clock: a time still
/// ahead rests the row and one that has come frees it. A day and month picks the nearer of this
/// year and the next, so the deadline does not roll forward once it has passed.
pub fn rest_until_ms(blocker: &str, now_ms: i64) -> Option<i64> {
    let lower = blocker.to_lowercase();
    let now = Local.timestamp_millis_opt(now_ms).earliest()?;
    let time = find_clock(&lower);
    if let Some((year, month, day)) = find_iso_date(&lower) {
        let date = NaiveDate::from_ymd_opt(year, month, day)?;
        return local_ms(date, time.unwrap_or(NaiveTime::MIN));
    }
    if let Some((day, month)) = find_day_month(&lower) {
        let time = time.unwrap_or(NaiveTime::MIN);
        let in_year = |year: i32| {
            NaiveDate::from_ymd_opt(year, month, day).and_then(|date| local_ms(date, time))
        };
        // A date such as 29 Feb exists in one of two consecutive years, not both.
        return match (in_year(now.year()), in_year(now.year() + 1)) {
            (Some(this), Some(next)) => {
                Some(if (this - now_ms).abs() <= (next - now_ms).abs() { this } else { next })
            }
            (this, next) => this.or(next),
        };
    }
    local_ms(now.date_naive(), time?)
}

fn local_ms(date: NaiveDate, time: NaiveTime) -> Option<i64> {
    let at = NaiveDateTime::new(date, time);
    // A wall time inside a daylight-saving gap has no instant of its own; the first instant
    // after the gap stands for it, so a real date never loses its candidate over the clock shift.
    for hours in 0..3 {
        let dt = at + chrono::Duration::hours(hours);
        if let Some(local) = Local.from_local_datetime(&dt).earliest() {
            return Some(local.timestamp_millis());
        }
    }
    None
}

/// A clock time: `HH:MM` with an optional `am`/`pm`, or `N am|pm`.
fn find_clock(lower: &str) -> Option<NaiveTime> {
    static HM: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    static AMPM: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    if let Some(caps) = HM
        .get_or_init(|| {
            Regex::new(r"\b(\d{1,2}):(\d{2})(?:\s*(am|pm))?\b").expect("clock pattern")
        })
        .captures(lower)
    {
        let hour: u32 = caps.get(1)?.as_str().parse().ok()?;
        let minute: u32 = caps.get(2)?.as_str().parse().ok()?;
        let hour = hour_of_day(hour, caps.get(3).map(|m| m.as_str()))?;
        return NaiveTime::from_hms_opt(hour, minute, 0);
    }
    let caps = AMPM
        .get_or_init(|| Regex::new(r"\b(\d{1,2})\s*(am|pm)\b").expect("clock suffix pattern"))
        .captures(lower)?;
    let hour: u32 = caps.get(1)?.as_str().parse().ok()?;
    NaiveTime::from_hms_opt(hour_of_day(hour, Some(caps.get(2)?.as_str()))?, 0, 0)
}

/// A 12-hour reading with `am`/`pm` becomes a 24-hour one; without a suffix the hour stands as
/// written.
fn hour_of_day(hour: u32, suffix: Option<&str>) -> Option<u32> {
    let Some(suffix) = suffix else { return (hour < 24).then_some(hour) };
    let pm = suffix == "pm";
    let hour = match (hour, pm) {
        (12, false) => 0,
        (12, true) => 12,
        (h, true) if h < 12 => h + 12,
        (h, false) if h < 12 => h,
        _ => return None,
    };
    Some(hour)
}

/// `YYYY-MM-DD`.
fn find_iso_date(lower: &str) -> Option<(i32, u32, u32)> {
    static ISO: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let caps = ISO
        .get_or_init(|| Regex::new(r"\b(\d{4})-(\d{2})-(\d{2})\b").expect("iso date pattern"))
        .captures(lower)?;
    Some((
        caps.get(1)?.as_str().parse().ok()?,
        caps.get(2)?.as_str().parse().ok()?,
        caps.get(3)?.as_str().parse().ok()?,
    ))
}

/// `<day> <month>`: "1 January", "1st January", "2 Jan". Only a month word counts, so
/// "2 decisions" names no month.
fn find_day_month(lower: &str) -> Option<(u32, u32)> {
    static DM: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let caps = DM
        .get_or_init(|| {
            Regex::new(
                r"\b(\d{1,2})(?:st|nd|rd|th)?\s+(january|february|march|april|may|june|july|august|september|october|november|december|jan|feb|mar|apr|jun|jul|aug|sept|sep|oct|nov|dec)\b",
            )
            .expect("day month pattern")
        })
        .captures(lower)?;
    let day: u32 = caps.get(1)?.as_str().parse().ok()?;
    let month = match &caps.get(2)?.as_str()[..3] {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        _ => 12,
    };
    Some((day, month))
}

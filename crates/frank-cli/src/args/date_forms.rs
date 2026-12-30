use frank_diagnostics::usage::TimeBound;

/// The `YYYY-MM-DD` calendar date `text` names, or `None` when it names none.
pub(super) fn parse_date(text: &str) -> Option<TimeBound> {
    let parts: Vec<&str> = text.split('-').collect();
    let [year, month, day] = parts.as_slice() else {
        return None;
    };
    let digits =
        |part: &str, width: usize| part.len() == width && part.bytes().all(|b| b.is_ascii_digit());
    if !(digits(year, 4) && digits(month, 2) && digits(day, 2)) {
        return None;
    }
    let year: u32 = year.parse().expect("four ASCII digits parse as u32");
    let month: u32 = month.parse().expect("two ASCII digits parse as u32");
    let day: u32 = day.parse().expect("two ASCII digits parse as u32");
    if !((1..=12).contains(&month) && (1..=days_in_month(year, month)).contains(&day)) {
        return None;
    }
    Some(TimeBound::Date {
        year: i32::try_from(year).ok()?,
        month,
        day,
    })
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

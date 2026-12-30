//! How `frank doctor` prints its rows: the text report and the `--json` array. Split out of
//! doctor.rs by the bloat gate; printing only, no check logic lives here.

use crate::doctor::Check;
use crate::silent_faults::SilentFault;

/// Prints one finished group of check rows in the text report, so it streams; `--json` prints nothing
/// until [`print_report`].
pub(crate) fn print_rows<'a>(rows: impl IntoIterator<Item = &'a Check>, json: bool) {
    if json {
        return;
    }
    for check in rows {
        let (name, ok, detail, fix) = check.parts();
        println!("{}", row_line(name, ok, detail));
        if !ok && !fix.is_empty() {
            println!("  fix: {fix}");
        }
    }
}

/// Ends the report. With `json`, prints every check row and silent fault, in doctor's order, as one
/// JSON array. As text, the check rows are already out, so it prints the `silent faults` section.
pub(crate) fn print_report(
    checks: &[Check],
    scratch: &Option<Check>,
    models: &[Check],
    features: &[Check],
    seat_skips: &[Check],
    faults: &[SilentFault],
    json: bool,
) {
    if json {
        let mut items: Vec<(&str, bool, &str, &str)> = Vec::new();
        for check in checks.iter().chain(scratch.iter()).chain(models).chain(features).chain(seat_skips) {
            items.push(check.parts());
        }
        for fault in faults {
            items.push((fault.name, fault.ok, &fault.detail, &fault.fix));
        }
        println!("{}", json_array(&items));
    } else {
        println!("silent faults");
        for fault in faults {
            println!("{}", row_line(fault.name, fault.ok, &fault.detail));
            if !fault.ok {
                println!("  fix: {}", fault.fix);
            }
        }
    }
}

fn verdict(ok: bool) -> &'static str {
    if ok { "ok" } else { "fail" }
}

/// One JSON array of `{name, ok, detail, fix}` objects, the machine-readable doctor report.
fn json_array(items: &[(&str, bool, &str, &str)]) -> String {
    let mut out = String::from("[");
    for (index, (name, ok, detail, fix)) in items.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"name\":{},\"ok\":{},\"detail\":{},\"fix\":{}}}",
            json_string(name),
            ok,
            json_string(detail),
            json_string(fix)
        ));
    }
    out.push(']');
    out
}

/// A JSON string literal: backslash and quote escaped, control characters as \u00XX (\n, \r, \t short).
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// One printed check row: the name in a 12-column field, a space, the verdict in 4, two spaces, then the
/// detail. A name of 12 characters or more runs into the verdict, so names stay shorter than the field.
fn row_line(name: &str, ok: bool, detail: &str) -> String {
    format!("{name:<12} {:<4}  {detail}", verdict(ok))
}

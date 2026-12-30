//! `frank-remind <duration> <text>`: hands the reminder to `frank inbox remind`, which the daemon
//! holds. No sleep, no daemon of its own, no model.
//!
//! The `frank.cli` row `{"frank":{"cli":"remind"}}` runs it with the words after `remind`. Started with
//! no words it serves the extension wire, which every row's executable does when a session opens.

use std::ffi::OsString;
use std::io::Write;
use std::process::{Command, ExitCode};
use std::time::Duration;

use frank_ext::{Extension, Manifest, serve};
use frank_ext_wire as _;
use frank_types as _;
use serde_json as _;
use tokio as _;

struct Remind;

impl Extension for Remind {
    fn manifest(&self) -> Manifest {
        Manifest::new("remind")
    }
}

fn main() -> ExitCode {
    // `args_os`, not `args`: `args` panics on an argument that is not UTF-8.
    let words: Vec<OsString> = std::env::args_os().skip(1).collect();
    // Written to the stream, not `eprintln!`, which panics when a hung-up tty refuses it.
    match words.as_slice() {
        [] => serve(Remind),
        [duration, text] => match (duration.to_str(), text.to_str()) {
            (Some(duration), Some(text)) => match remind(duration, text) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    let _ = writeln!(std::io::stderr(), "frank-remind: {error}");
                    ExitCode::from(1)
                }
            },
            _ => {
                let _ = writeln!(
                    std::io::stderr(),
                    "frank-remind: arguments must be valid UTF-8"
                );
                ExitCode::from(2)
            }
        },
        _ => {
            let _ = writeln!(std::io::stderr(), "usage: frank-remind <duration> <text>");
            ExitCode::from(2)
        }
    }
}

fn remind(duration: &str, text: &str) -> Result<(), String> {
    let span = parse_duration(duration)?;
    if text.trim().is_empty() {
        return Err("reminder text is empty".into());
    }
    let frank = std::env::current_exe()
        .map_err(|error| error.to_string())?
        .parent()
        .ok_or("the frank-remind executable has no directory")?
        .join("frank");
    let secs = span.as_secs().to_string();
    // `--` ends the flags, so a text such as `-h` or `-ns` reaches the verb as the title.
    let status = Command::new(&frank)
        .args(["inbox", "remind", &secs, "--", text])
        .status()
        .map_err(|error| format!("running {}: {error}", frank.display()))?;
    if !status.success() {
        return Err(format!("{} inbox remind failed: {status}", frank.display()));
    }
    // Written to the stream, not `println!`, which panics when the reader has hung up.
    writeln!(std::io::stdout(), "scheduled: {duration} {text}").map_err(|error| error.to_string())
}

/// One or more `<digits><s|m|h>` tokens with no spaces, summed: `90s`, `10m`, `1h`, `1h30m`.
/// Refuses a bare number, an unknown unit, a unit with no digits, zero and overflow.
fn parse_duration(text: &str) -> Result<Duration, String> {
    let fail = || {
        format!(
            "invalid duration `{text}`: expected one or more <digits><s|m|h> with no spaces, such as 90s, 10m, 1h or 1h30m"
        )
    };
    let mut total: u64 = 0;
    let mut digits = String::new();
    for ch in text.chars() {
        let unit: u64 = match ch {
            '0'..='9' => {
                digits.push(ch);
                continue;
            }
            's' => 1,
            'm' => 60,
            'h' => 3600,
            _ => return Err(fail()),
        };
        let amount: u64 = digits.parse().map_err(|_| fail())?;
        digits.clear();
        let seconds = amount.checked_mul(unit).ok_or_else(fail)?;
        total = total.checked_add(seconds).ok_or_else(fail)?;
    }
    if !digits.is_empty() || total == 0 {
        return Err(fail());
    }
    Ok(Duration::from_secs(total))
}

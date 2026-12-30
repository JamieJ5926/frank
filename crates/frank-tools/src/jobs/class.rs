//! What a shell command is, in the word a waiting lane's row shows for it. The list is `tools/job-classes.tsv`, which
//! the retro script reads too.

use std::sync::LazyLock;

use regex::bytes::{Regex, RegexBuilder};

/// The one list of command classes; its header names the columns.
const LIST: &str = include_str!("../../../../tools/job-classes.tsv");

/// The class of a command that runs a landing.
pub const LANDING: &str = "landing";
/// The class of a command that sleeps or polls.
pub const SLEEP: &str = "sleep";

/// One row of the list.
#[derive(Debug)]
pub struct JobClass {
    pub name: &'static str,
    /// What a row shows for it: `test run`.
    pub word: &'static str,
    /// The row classes a background job only, not a foreground call.
    job_only: bool,
}

struct Classes {
    /// Each row with its own compiled pattern; a row whose pattern does not compile is left out.
    rows: Vec<(JobClass, Regex)>,
}

static CLASSES: LazyLock<Classes> = LazyLock::new(|| {
    let mut part = "";
    let mut rows = Vec::new();
    for line in LIST.lines().filter(|line| !line.is_empty() && !line.starts_with('#')) {
        let cols: Vec<&str> = line.split('\t').collect();
        let [name, word, scope, pattern] = cols[..] else {
            continue;
        };
        if scope == "part" {
            part = pattern;
            continue;
        }
        // ASCII classes, as the retro script reads them; a set of Unicode ones is many times larger.
        let Ok(regex) = RegexBuilder::new(&pattern.replace("{cmd}", part))
            .unicode(false)
            .build()
        else {
            continue;
        };
        let class = JobClass {
            name,
            word,
            job_only: scope == "job",
        };
        rows.push((class, regex));
    }
    Classes { rows }
});

/// The class of a foreground bash call, `None` for a command no row names.
pub fn of_call(command: &str) -> Option<&'static JobClass> {
    first(command, false)
}

/// The class of a background job. The list's last row takes every command no other row names.
pub fn of_job(command: &str) -> Option<&'static JobClass> {
    first(command, true)
}

/// The word of the class `name`.
pub fn word_of(name: &str) -> Option<&'static str> {
    CLASSES
        .rows
        .iter()
        .map(|(class, _)| class)
        .find(|class| class.name == name)
        .map(|class| class.word)
}

/// The first row whose pattern is found in `command`; the set yields its matches in row order.
fn first(command: &str, job: bool) -> Option<&'static JobClass> {
    CLASSES
        .rows
        .iter()
        .filter(|(_, regex)| regex.is_match(command.as_bytes()))
        .map(|(class, _)| class)
        .find(|class| job || !class.job_only)
}

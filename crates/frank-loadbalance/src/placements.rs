//! The newest placement of each machine, read from the `wait.log` `tools/build-slot.sh` appends.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::Serialize;

/// The machine name the local machine's balance state is recorded under.
const LOCAL_MACHINE: &str = "local";

/// What a placement did with the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Taken,
    Refused,
    Waiting,
}

/// The newest row that placed work on, or turned it from, one machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Placement {
    /// The row's timestamp as written, the writer's local time.
    pub at: String,
    pub outcome: Outcome,
    pub reason: String,
}

/// The last placement per machine in `log`, keyed `local`, a row name, or the ssh destination,
/// as the row gives it. Rows that are not placements (copy-backs, probes, waits on memory) and
/// unparsable rows are skipped.
pub fn last_placements(log: &Path) -> io::Result<BTreeMap<String, Placement>> {
    let bytes = std::fs::read(log)?;
    let mut last = BTreeMap::new();
    for line in String::from_utf8_lossy(&bytes).lines() {
        read_row(line, &mut last);
    }
    Ok(last)
}

fn read_row(line: &str, last: &mut BTreeMap<String, Placement>) {
    // The command text after ` cmd=` is free and may hold anything.
    let head = line.split_once(" cmd=").map_or(line, |(head, _)| head);
    let mut words = head.split_ascii_whitespace();
    let Some(at) = words.next().filter(|at| !at.contains('=')) else {
        return;
    };
    let [
        mut fallback,
        mut remote,
        mut why,
        mut cause,
        mut from,
        mut to,
        mut cand,
        mut class,
    ] = [None; 8];
    for (key, value) in words.filter_map(|word| word.split_once('=')) {
        let field = match key {
            "fallback" => &mut fallback,
            "remote" => &mut remote,
            "why" => &mut why,
            "cause" => &mut cause,
            "from" => &mut from,
            "to" => &mut to,
            "cand" => &mut cand,
            "class" => &mut class,
            _ => continue,
        };
        *field = Some(value);
    }
    let mut set = |machine: &str, outcome, reason: String| {
        let at = at.to_owned();
        last.insert(
            machine.to_owned(),
            Placement {
                at,
                outcome,
                reason,
            },
        );
    };
    match (fallback, why) {
        (Some("machine"), Some(why)) => {
            if let (Some(from), Some(to)) = (from, to) {
                set(from, Outcome::Refused, why.to_owned());
                set(to, Outcome::Taken, why.to_owned());
            }
        }
        (Some("skip"), Some(why)) => {
            if let Some(cand) = cand {
                let reason =
                    cause.map_or_else(|| why.to_owned(), |cause| format!("{why} ({cause})"));
                set(cand, Outcome::Refused, reason);
            }
        }
        (Some("wait"), Some(why)) => {
            if let Some(remote) = remote {
                set(remote, Outcome::Waiting, why.to_owned());
            }
        }
        // With a host, the row is written before the script picks a local run or a refusal: it
        // says only that the host was refused. A local run then writes its own claim row.
        (Some("local"), Some(why)) => match remote.filter(|&remote| remote != "-") {
            Some(remote) => set(remote, Outcome::Refused, why.to_owned()),
            None => set(LOCAL_MACHINE, Outcome::Taken, why.to_owned()),
        },
        (Some("refused"), Some(why)) => {
            if let Some(remote) = remote.filter(|&remote| remote != "-") {
                set(remote, Outcome::Refused, why.to_owned());
            }
        }
        // A claim row. `route` is the word `frank balance place` prints for the route machine.
        (None, why) if class.is_some() => match remote {
            Some("-") => set(
                LOCAL_MACHINE,
                Outcome::Taken,
                why.unwrap_or(LOCAL_MACHINE).to_owned(),
            ),
            Some(remote) => set(remote, Outcome::Taken, "route".to_owned()),
            None => {}
        },
        _ => {}
    }
}

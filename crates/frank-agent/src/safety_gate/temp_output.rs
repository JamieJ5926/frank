//! The temp-folder exception to the redirect and tee refuse rules. A command whose every write is a literal
//! file under `/tmp` or `/private/tmp`, or `/dev/null`, is let through. The regex cannot say this (it has no
//! lookahead), so the parsed command is read instead.

use super::policy::RefuseKind;
use super::*;

/// The shared temp folders: `/tmp` and `/private/tmp`, its macOS name. The reserved names apply under these.
const TMP: [&str; 2] = ["/tmp", "/private/tmp"];

/// The first name under `/tmp` a write may not take: the daemon's lock and slot files.
const RESERVED: [&str; 3] = [
    "frank-land",
    "frank-build-slots",
    "frank-daemon-machine.guard",
];

/// Whether a matched refuse rule of `kind` lets the call through. Only a redirect or tee rule may, and only
/// when the text the command runs is a shell's literal script file (see [`script_files_only`]), no link
/// maker can send a write elsewhere (see [`links_reach_writes`]), and every write and every `tee` operand is
/// an allowed temp-folder path or `/dev/null`. At least one such write must exist, so a wrapper with no
/// recorded write stays refused.
pub(super) fn allowed(kind: RefuseKind, reading: &Reading, wrappers: &[String]) -> bool {
    if kind == RefuseKind::Other {
        return false;
    }
    let Some(parsed) = reading
        .parsed
        .as_ref()
        .filter(|parsed| script_files_only(parsed, wrappers))
    else {
        return false;
    };
    let simples = parsed.all();
    let mut found = false;
    let mut targets: Vec<String> = Vec::new();
    for simple in &simples {
        for target in &simple.writes {
            // The parser substitutes a variable's value, so a target the command reads from `$OUT` looks allowed.
            // Its text must appear as written in the command, or the target is refused.
            match target {
                Some(path) if allowed_path(path) && reading.raw.contains(path.as_str()) => {
                    found = true;
                    targets.push(path.clone());
                }
                _ => return false,
            }
        }
    }
    // Only a `tee` in command position is read as a tee, see [`tee_at`]. Each of its operands must be an allowed path.
    for simple in &simples {
        let Some(at) = tee_at(simple, wrappers) else {
            continue;
        };
        // A `tee` fed from stdin (`echo f | xargs tee`, `find . -exec tee {} +`) takes its operands from another
        // command, which the gate cannot read. Behind a wrapper it must name an operand of its own.
        let fed = simple.words[..at]
            .iter()
            .chain(&simple.words[at + 1..])
            .any(|word| matches!(basename(word), "xargs" | "find") || word == "{}");
        if fed
            || (at > 0
                && simple.words[at + 1..]
                    .iter()
                    .all(|word| word.starts_with('-')))
        {
            return false;
        }
        found = true;
        for (word, expansion) in simple.words[at + 1..]
            .iter()
            .zip(&simple.expansions[at + 1..])
        {
            if word.starts_with('-') {
                continue;
            }
            if *expansion != Expansion::Literal
                || !allowed_path(word)
                || !reading.raw.contains(word.as_str())
            {
                return false;
            }
            targets.push(word.clone());
        }
    }
    found && !links_reach_writes(&simples, wrappers, &targets, &reading.raw)
}

/// Whether the text the command runs is only shell scripts run as literal files: every simple that runs text
/// is one (see [`script_file`]), and none of them is a stored value. `runs_text` is set only by such text, so
/// with it clear nothing is checked.
fn script_files_only(parsed: &Parsed, wrappers: &[String]) -> bool {
    if !parsed.runs_text {
        return true;
    }
    let simples = parsed.all();
    // A `cd` or `pushd` moves the place a relative script word names, so it is judged where the shell runs it.
    let moves = simples.iter().any(|simple| {
        matches!(
            simple.words.first().map(|word| basename(word)),
            Some("cd" | "pushd")
        )
    });
    simples.into_iter().all(|simple| {
        !runs_text(simple, wrappers) || (!simple.stored && script_file(simple, moves))
    })
}

/// Whether a simple runs a POSIX-style shell on a literal script file, `bash tests/x.sh`, or `bash -n` on one (it
/// parses the script and runs nothing). Its text is not read, as it is not read when it runs with no redirect. See
/// [`script_place`] for what makes it one. A script under the temp folder is one too: no more unknown than a script
/// run with no redirect. Whether this command writes or links to it is checked where its writes are (see
/// [`links_reach_writes`]).
pub(super) fn script_file(simple: &Simple, moves: bool) -> bool {
    script_place(simple, moves).is_some()
}

/// The physical place of the script a simple runs with a shell, when that is a script file (see [`script_file`]).
/// The program is a shell, reached directly or behind `env`, `command` or `builtin`, and every name set before it
/// (`NAME=value`, moved to `sets` by the parser, or one after `env`) is one the shell does not read at startup (see
/// [`safe_name`]). A shell with no script (it reads stdin), `-c`, `-s` or another option before the script (other
/// than `-n`), an expanded program or script, is not one. A script word with a variable, quote, glob or other shell character, or a `/dev/` or `/proc/` path, is not
/// one either: its text is not known. The script's physical place decides it, so `//dev/stdin` or `/tmp//x.sh`
/// cannot pass by spelling. A relative script is not known when `moves` (the command runs `cd` or `pushd`).
fn script_place(simple: &Simple, moves: bool) -> Option<PathBuf> {
    let words = simple.words.as_slice();
    let program = program_index(words)?;
    // `env NAME=value sh` sets those names for the shell, as a prefix assignment does.
    let at = if basename(&words[program]) == "env" {
        program + 1 + words[program + 1..]
            .iter()
            .take_while(|word| is_assignment(word))
            .count()
    } else {
        program
    };
    if !matches!(
        basename(words.get(at)?),
        "ash" | "bash" | "dash" | "ksh" | "sh" | "zsh"
    ) {
        return None;
    }
    // The parser moves a leading `NAME=value` out of the words into `sets` (`BASH_ENV=/x bash`), so the names are
    // checked there, as the words are.
    if !simple.sets.iter().all(|name| safe_name(name)) {
        return None;
    }
    let literal = |index: usize| simple.expansions.get(index) == Some(&Expansion::Literal);
    // `program_index` skips `command` and `builtin` (and the `--` or `-p` after them) to find the program.
    if !words[..at].iter().enumerate().all(|(index, word)| {
        (index == program && basename(word) == "env")
            || (is_assignment(word) && safe_name(assigned_name(word)) && literal(index))
            || matches!(word.as_str(), "command" | "builtin" | "--" | "-p")
    }) {
        return None;
    }
    // `bash -n` only parses the script.
    let script_at = if words.get(at + 1).is_some_and(|word| word == "-n") {
        at + 2
    } else {
        at + 1
    };
    if !literal(at) || !literal(script_at) {
        return None;
    }
    let script = words.get(script_at)?;
    if script == "-" || script.starts_with('-') || !literal_word(script) {
        return None;
    }
    if !script.starts_with('/') && moves {
        return None;
    }
    let place = physical(Path::new(script))?;
    let text = place.to_string_lossy();
    let safe = !(text == "/dev"
        || text.starts_with("/dev/")
        || text == "/proc"
        || text.starts_with("/proc/"));
    safe.then_some(place)
}

/// Names a shell reads at startup or for its options, or that change how a program is found or run. A `NAME=value`
/// with one of these before a shell is refused, and so is any name under `BASH_`, `LD_` or `DYLD_`, which load or
/// change code a program runs (`BASH_ENV` runs a file before the script).
const STARTUP_NAMES: [&str; 9] = [
    "ENV",
    "SHELLOPTS",
    "BASHOPTS",
    "PATH",
    "IFS",
    "CDPATH",
    "GLOBIGNORE",
    "PROMPT_COMMAND",
    "PS4",
];

/// Whether a name set before a shell (`NAME=value`) is one the shell may be given: none of [`STARTUP_NAMES`] nor
/// under the prefixes they share.
fn safe_name(name: &str) -> bool {
    !STARTUP_NAMES.contains(&name)
        && !["BASH_", "LD_", "DYLD_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// Whether `word` is a plain token: non-empty, with none of the characters a shell expands, quotes, escapes or
/// groups, and no whitespace or control character.
fn literal_word(word: &str) -> bool {
    !word.is_empty()
        && !word.contains([
            '$', '`', '*', '?', '[', ']', '{', '}', '~', '\'', '"', '\\', '(', ')',
        ])
        && !word.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The index of the `tee` a simple runs: its first word, or the first word named `tee` behind a wrapper (`sudo
/// tee`, `timeout 5 tee`), the same search [`makes`] makes for a link maker. `None` when it runs no `tee`.
fn tee_at(simple: &Simple, wrappers: &[String]) -> Option<usize> {
    let words = simple.words.as_slice();
    let first = words.first()?;
    if basename(first) == "tee" {
        Some(0)
    } else if wrappers.iter().any(|wrapper| wrapper == basename(first)) {
        words[1..]
            .iter()
            .position(|word| basename(word) == "tee")
            .map(|at| at + 1)
    } else {
        None
    }
}

/// The link maker a simple runs, named as [`makes`] finds it: its first word when that is a maker, else the
/// first maker word behind a wrapper (`env ln`, `sudo cp`). `None` when it runs none, and for `mkdir`, which
/// makes no link.
fn link_maker<'a>(simple: &'a Simple, wrappers: &[String]) -> Option<&'a str> {
    let words = simple.words.as_slice();
    let first = words.first()?;
    let maker = if LINK_MAKERS.contains(&basename(first)) {
        basename(first)
    } else if wrappers.iter().any(|wrapper| wrapper == basename(first)) {
        let word = words[1..]
            .iter()
            .find(|word| LINK_MAKERS.contains(&basename(word)))?;
        basename(word.as_str())
    } else {
        return None;
    };
    (maker != "mkdir").then_some(maker)
}

/// Whether a link maker in `simples` can put a write somewhere other than where its text says. A link the
/// command makes is not on disk when its targets are read, so a write at or under it would be read as the
/// place it names now (`ln -s /etc /tmp/e && echo x > /tmp/e/hosts`). The exception stays safe when every
/// maker is `cp`, `ditto`, `install` or `ln`, every destination is a plain allowed temp path written as
/// itself in `raw`, and no write target or other destination is at or under a destination. Any other maker
/// (`mv` removes its source, `tar`, `unzip` and `rsync` write where an archive or flags say), an unknown or
/// relative destination, or an overlap refuses. Places are compared by their physical path, so `/tmp` and
/// `/private/tmp` spellings of one place still overlap. `writes` are the command's allowed write targets.
pub(super) fn links_reach_writes(
    simples: &[&Simple],
    wrappers: &[String],
    writes: &[String],
    raw: &str,
) -> bool {
    let mut dests = Vec::new();
    for simple in simples {
        let Some(maker) = link_maker(simple, wrappers) else {
            continue;
        };
        if !matches!(maker, "cp" | "ditto" | "install" | "ln") {
            return true;
        }
        let Some(made) = makes(simple, wrappers) else {
            return true;
        };
        for dest in made {
            let Some(dest) = dest else {
                return true;
            };
            if !allowed_path(&dest) || !raw.contains(dest.as_str()) {
                return true;
            }
            let Some(place) = physical(Path::new(&dest)) else {
                return true;
            };
            dests.push(place);
        }
    }
    let mut places = Vec::new();
    for write in writes {
        let Some(place) = physical(Path::new(write)) else {
            return true;
        };
        places.push(place);
    }
    // A script a command runs is read when it runs, so a write or link to it changes what runs. Its place is
    // checked against the writes only: two runs of one script are not a write to it. The script's place then joins
    // the places the links are checked against. A shell whose script has no place here (a relative one after a
    // `cd`) is not checked here: `script_files_only` judges its text when the text is run, as before.
    let moves = simples.iter().any(|simple| {
        matches!(
            simple.words.first().map(|word| basename(word)),
            Some("cd" | "pushd")
        )
    });
    let written = places.len();
    for simple in simples {
        if !runs_text(simple, wrappers) {
            continue;
        }
        let Some(script) = script_place(simple, moves) else {
            continue;
        };
        if places[..written]
            .iter()
            .any(|write| write.starts_with(&script) || script.starts_with(write))
        {
            return true;
        }
        places.push(script);
    }
    dests.iter().enumerate().any(|(at, dest)| {
        places
            .iter()
            .any(|write| write.starts_with(dest) || dest.starts_with(write))
            || dests[at + 1..]
                .iter()
                .any(|other| other.starts_with(dest) || dest.starts_with(other))
    })
}

/// Whether `target` is `/dev/null`, or a plain path under a temp root whose physical place is too. The
/// physical check stops a link inside the temp folder from leading out of it.
pub(super) fn allowed_path(target: &str) -> bool {
    if target == "/dev/null" {
        return true;
    }
    plain(target)
        && in_temp(target)
        && physical(Path::new(target)).is_some_and(|place| in_temp(&place.to_string_lossy()))
}

/// Whether `path` lies under a temp root (`TMP`), and is not one of the reserved names directly under it.
fn in_temp(path: &str) -> bool {
    TMP.iter().any(|base| {
        let Some(rest) = path
            .strip_prefix(*base)
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return false;
        };
        let first = rest.split('/').next().unwrap_or(rest);
        !rest.is_empty() && !RESERVED.contains(&first)
    })
}

/// Whether `path` is absolute, names no `.` or `..` and no empty name, and holds none of the characters a
/// shell expands, quotes or escapes, nor whitespace or a control character.
fn plain(path: &str) -> bool {
    path.starts_with('/')
        && !path.contains(['$', '`', '*', '?', '[', ']', '{', '}', '~', '\'', '"', '\\'])
        && !path.chars().any(|c| c.is_whitespace() || c.is_control())
        && path
            .split('/')
            .skip(1)
            .all(|name| !name.is_empty() && name != "." && name != "..")
}

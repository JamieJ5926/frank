use super::shell_scan::command_segments;

/// The one build-slot form a read-only seat may run, as `(seat, holder prefix, subcommands)`: a segment
/// `tools/build-slot.sh <holder> cargo <subcommand>` passes when the holder starts with the seat's prefix
/// and the subcommand is one the table allows. The slot decides whether to start a build; this decides
/// only whether the lane shell lets the command past, so a seat keeps its one named form and no more.
const SEAT_BUILD_FORMS: [(&str, &str, &[&str]); 2] = [
    (REVIEW_SEAT, "review-", &["test"]),
    ("verifier", "verify-", &["test", "check", "build"]),
];

/// Programs that search, print or trim text and never run their arguments or input, each with the
/// option prefixes that would make it run a program, write a file or, for `printf -v`, assign a
/// variable instead of printing. An argument naming `cargo` is data to these.
const DATA_PROGRAMS: [(&str, &[&str]); 17] = [
    ("cat", &[]), ("cd", &[]), ("cut", &[]), ("echo", &[]), ("egrep", &[]), ("fgrep", &[]),
    ("grep", &[]), ("head", &[]), ("ls", &[]), ("printf", &["-v"]), ("pwd", &[]),
    ("rg", &["--pre", "--hostname-bin", "--search-zip"]), ("sort", &["--co", "--o"]), ("tail", &[]), ("tr", &[]),
    ("uniq", &[]), ("wc", &[]),
];

/// The git ops that only search or print.
const GIT_DATA_OPS: [&str; 6] = ["blame", "diff", "grep", "log", "ls-files", "show"];

/// The refusal a read-only seat's shell answers for a `cargo` command, or `None`. A read-only seat
/// takes no build slot, so `cargo` runs only in the plain forms [`is_allowed_cargo_form`] names:
/// no quotes, backslashes, substitutions, redirects, comments or wrappers, where a misread is impossible.
/// A command may also name `cargo` in the arguments of a search or print program
/// ([`cargo_is_only_data`]), which never runs them. Any other mention (a wrapper's payload, a quoted
/// script, a substitution body the scanner split out) is refused, because the shell forms that hide a
/// build from a parser are endless and a false refusal costs less than a slipped build. The other
/// exception is the one build-slot form each seat in [`SEAT_BUILD_FORMS`] may run.
pub fn cargo_refusal(command: &str, seat: &str) -> Option<String> {
    let may_use_build_slot = !command.contains(['<', '>', '|']);
    let refused = command_segments(command).iter().any(|segment| {
        mentions_cargo(segment)
            && !(may_use_build_slot && is_seat_build_form(segment, seat))
            && !is_allowed_cargo_form(segment)
    });
    (refused && !cargo_is_only_data(command))
        .then(|| {
            let form = match SEAT_BUILD_FORMS.iter().find(|(name, _, _)| *name == seat) {
                Some((_, prefix, subcommands)) => format!(
                    ", or one `build-slot.sh {prefix}<name> cargo {}` form,",
                    subcommands.join("|")
                ),
                None => ",".to_string(),
            };
            format!(
                "cargo is not run from a read-only seat ({seat}): lanes.readOnlySeats names it; a read-only seat may run only plain `cargo --version`, `cargo -V`, `cargo --help`, `cargo -h`, `cargo help ...`, `cargo metadata ...`, `cargo tree ...`, `cargo <subcommand> --help`, `cargo <subcommand> -h` or `cargo install --list` (no quotes, backslashes, substitutions, redirects, comments or wrappers){form} or run the build from a write lane. A search or print command (`git grep`, `rg`, `echo`, ...) may name cargo in its arguments"
            )
        })
}

/// Whether every command in the call is a search or print program or a plain `cargo` form, so each
/// mention of `cargo` is text to a program that never runs it. A `#`
/// comment holding an apostrophe, or `$'..'`, would put the scanner's quote state out of step with
/// the shell's, so any such character outside quotes keeps the refusal.
fn cargo_is_only_data(command: &str) -> bool {
    let command = without_harmless_redirects(command);
    let unquoted = unquoted_text(&command);
    if unquoted.contains(['$', '`', '<', '>', '#', '{']) {
        return false;
    }
    // Any other command in the call can change what a listed program runs (`hash -p`, `export`) or
    // run what it wrote.
    command_segments(&command)
        .iter()
        .all(|segment| is_data_command(segment) || is_allowed_cargo_form(segment))
}

/// The command without its `2>&1` and `2>/dev/null` words, which write no file. Only a whole word
/// is dropped: `2>&1x` and `2>/dev/nullx` write a file, so their `>` stays to be refused.
fn without_harmless_redirects(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut rest = command;
    while let Some(next) = rest.chars().next() {
        let after = ["2>&1", "2>/dev/null"]
            .iter()
            .find_map(|redirect| rest.strip_prefix(redirect))
            .filter(|_| out.is_empty() || out.ends_with(char::is_whitespace))
            .filter(|after| {
                after.is_empty()
                    || after.starts_with(|c: char| c.is_whitespace() || "|;&)".contains(c))
            });
        rest = after.unwrap_or_else(|| {
            out.push(next);
            &rest[next.len_utf8()..]
        });
    }
    out
}

/// The characters of a command the shell reads as syntax: quoted and backslashed text is dropped,
/// except `$` and backticks inside double quotes, which the shell still expands there.
fn unquoted_text(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut chars = command.chars();
    let mut in_double = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '"' => in_double = !in_double,
            '$' | '`' => out.push(c),
            _ if in_double => {}
            '\'' => {
                chars.by_ref().find(|c| *c == '\'');
            }
            _ => out.push(c),
        }
    }
    out
}

/// Whether a segment runs a [`DATA_PROGRAMS`] program without an option or operand that runs
/// another or writes a file, or a git op from [`GIT_DATA_OPS`] without an option that runs a program
/// or writes a file. Quotes and backslashes are removed before the split, so quoted text splits into
/// several words, which can only refuse more.
fn is_data_command(segment: &str) -> bool {
    let text = segment.replace("\\\n", "").replace(['\'', '"', '\\'], "");
    let mut words = text.split_whitespace();
    let Some(program) = words.next() else {
        return false;
    };
    let program = program
        .strip_prefix("/usr/bin/")
        .or_else(|| program.strip_prefix("/bin/"))
        .unwrap_or(program);
    if program == "frank" {
        // `frank kb map <words>` reads only the research map. Each word must be plain: an option or a
        // glob that expands to one would be read as an option, so either keeps the refusal.
        let rest: Vec<&str> = words.collect();
        return matches!(rest.as_slice(), ["kb", "map", ..])
            && rest[2..]
                .iter()
                .all(|word| !word.starts_with('-') && !word.contains(['*', '?', '[']));
    }
    let has_short_flag =
        |word: &str, flag: char| word.starts_with('-') && !word.starts_with("--") && word.contains(flag);
    if program == "git" {
        loop {
            match words.next() {
                Some("-C") => {
                    words.next();
                }
                Some("--no-pager") => {}
                Some(op) if GIT_DATA_OPS.contains(&op) => break,
                _ => return false,
            }
        }
        // `--open-files-in-pager`, `--ext-diff` and `--textconv`, abbreviated or not, `-O<pager>`,
        // and `--show-signature` or a `%G` format (gpg) run a program; `--output`, abbreviated or
        // not, writes a file.
        return !words.any(|word| {
            ["--op", "--ou", "--ext", "--textc", "--show-si"]
                .iter()
                .any(|prefix| word.starts_with(prefix))
                || word.contains("%G")
                || has_short_flag(word, 'O')
        });
    }
    DATA_PROGRAMS
        .iter()
        .find(|(name, _)| *name == program)
        .is_some_and(|(_, runs)| {
            !words.any(|word| {
                runs.iter().any(|prefix| word.starts_with(prefix))
                    || match program {
                        // `-z` runs a decompression program.
                        "rg" => has_short_flag(word, 'z'),
                        // `-o`, alone, bundled or with its file attached, writes that file.
                        "sort" => has_short_flag(word, 'o'),
                        // The second operand is an output file; piped input needs no operand. `-`
                        // is an operand, and after `--` every word is one.
                        "uniq" => !word.starts_with('-') || word == "-" || word == "--",
                        _ => false,
                    }
            })
        })
}

/// The seats whose child lanes go through `auto_place` when their parent is known: the reviewer
/// and verifier.
pub(crate) const AUTO_PLACED_SEATS: [&str; 2] = ["reviewer", "verifier"];

/// The seat that reviews a head. It may run the head's test once through a build slot.
const REVIEW_SEAT: &str = AUTO_PLACED_SEATS[0];

/// Whether a segment names `cargo` anywhere in its text. This is detection only, never allowance:
/// quotes and backslashes are removed first, so `c'argo'` and `carg\o` still read as cargo, and the
/// text is split on every character that cannot be part of a path or a word, so `(cargo`, `$(cargo`
/// and `/usr/bin/cargo` read as cargo too. `Cargo.toml` and `cargo.rs` are one piece each, and
/// neither is cargo. A short option's attached value (`-Ocargo`, `-nOcargo`) is cargo too, since
/// the shell passes it as the option's value; a long option (`--no-cargo`) and a hyphenated name
/// (`-pfrank-cargo`) are not.
fn mentions_cargo(segment: &str) -> bool {
    let text: String = segment
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
        .collect();
    text.split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '/' | '.' | '-')))
        .any(|piece| {
            let name = piece.rsplit('/').next().unwrap_or_default();
            name.strip_suffix("cargo").is_some_and(|before| {
                before.is_empty()
                    || before.strip_prefix('-').is_some_and(|flags| {
                        !flags.is_empty() && flags.chars().all(char::is_alphanumeric)
                    })
            })
        })
}

/// Whether a segment is free of every character the shell reads as more than a plain word: quotes,
/// backslashes, substitutions, redirections, and a `#` at a word's start, which begins a comment the
/// shell discards (so `cargo build # --help` runs a build while reading as help). A plain segment's
/// words are exactly the words the shell passes on, so a parser can judge it.
fn is_plain(segment: &str) -> bool {
    !segment.contains(['\'', '"', '\\', '$', '`', '<', '>', '#'])
}

/// Whether a segment is one of the plain read-only `cargo` forms a read-only seat may run: the
/// command word is `cargo` (or a path ending in it), an optional `+toolchain` word is skipped, and
/// the subcommand is `--version`, `-V`, `--help`, `-h`, `help`, `metadata` or `tree`, or any
/// subcommand whose help is asked for before a `--`, or `install --list`. Anything else, including
/// a build subcommand, is not allowed.
fn is_allowed_cargo_form(segment: &str) -> bool {
    if !is_plain(segment) {
        return false;
    }
    let words: Vec<&str> = segment.split_whitespace().collect();
    let Some((command, args)) = words.split_first() else {
        return false;
    };
    if command.rsplit('/').next() != Some("cargo") {
        return false;
    }
    let args = match args.first() {
        Some(word) if word.starts_with('+') && word.len() > 1 => &args[1..],
        _ => args,
    };
    let Some((subcommand, tail)) = args.split_first() else {
        return false;
    };
    if matches!(
        *subcommand,
        "--version" | "-V" | "--help" | "-h" | "help" | "metadata" | "tree"
    ) {
        return true;
    }
    // Words after a `--` go to the program, so they name nothing cargo does.
    let before_separator = tail.split(|word| *word == "--").next().unwrap_or_default();
    let asks_help = before_separator.iter().any(|word| matches!(*word, "--help" | "-h"));
    let lists_installs = *subcommand == "install" && before_separator.contains(&"--list");
    asks_help || lists_installs
}

/// Whether a segment is this seat's one build-slot form from [`SEAT_BUILD_FORMS`]: the slot's holder
/// starts with the seat's prefix and the subcommand is one the seat may run. A seat with no row has
/// no such form.
fn is_seat_build_form(segment: &str, seat: &str) -> bool {
    let Some((_, prefix, subcommands)) = SEAT_BUILD_FORMS.iter().find(|(name, _, _)| *name == seat) else {
        return false;
    };
    if !is_plain(segment) {
        return false;
    }
    let words: Vec<&str> = segment.split_whitespace().collect();
    match words.as_slice() {
        [slot, holder, cargo, subcommand, ..] => {
            slot.rsplit('/').next() == Some("build-slot.sh")
                && holder.starts_with(prefix)
                && *cargo == "cargo"
                && subcommands.contains(subcommand)
        }
        _ => false,
    }
}

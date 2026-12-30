//! Whether the shipped redirect rule is answered by the redirects the parser read, rather than by raw text.
//!
//! A `>` in quotes, a comparison or a here-document body is data, not a write. When the command's quoted text
//! cannot be run as code and no stored value can carry a redirect into a program, the rule's match is decided by
//! the parsed target list (through [`super::temp_output::allowed`]). Otherwise the raw text keeps its old answer.

use super::*;

/// Programs that start a shell or a process of their own, so their words are code.
const TEXT_PROGRAMS: [&str; 2] = ["ssh", "frank"];

/// Interpreters that read an argument as code, and so may write a file from it. A `python` name is any
/// `python`-prefixed program (`python3`, `python3.12`).
const INTERPRETERS: [&str; 11] = [
    "awk", "gawk", "mawk", "nawk", "perl", "ruby", "node", "lua", "php", "tclsh", "sqlite3",
];

/// The words in an interpreter's program that start a program or open a file.
const SPAWNS: [&str; 21] = [
    "system",
    "subprocess",
    "popen",
    "child_process",
    "exec",
    "spawn",
    "qx",
    "`",
    "open",
    "write",
    "getline",
    ".system",
    ".shell",
    ".output",
    ".once",
    "| \"",
    "|\"",
    "| '",
    "|'",
    "File.",
    "IO.",
];

/// The variables the shell reads itself: `PATH` finds the programs, and bash evaluates a value assigned to one
/// of the others as arithmetic, which runs a substitution in it.
const SHELL_READS: [&str; 8] = [
    "EPOCHSECONDS",
    "HISTCMD",
    "LINENO",
    "OPTIND",
    "PATH",
    "RANDOM",
    "SECONDS",
    "SRANDOM",
];

/// Whether the shipped redirect rule is answered by the parsed redirects: the command parses, no stored value
/// the parser missed can reach a program, and no text the parser cannot read runs (see [`runs_hidden_text`]).
pub(super) fn parsed_decides(text: &str, reading: &Reading, wrappers: &[String]) -> bool {
    reading.parsed.as_ref().is_some_and(|parsed| {
        values_stay_data(text, parsed)
            && runs_only_scripts(parsed, wrappers)
            && !runs_hidden_text(text, parsed, wrappers)
    })
}

/// Whether a command [`parsed_decides`] answers is refused: a parsed redirect whose target is not an allowed
/// temp path, or a link maker that can send a write elsewhere (see [`super::temp_output::links_reach_writes`]).
/// A command with no parsed redirect is allowed, whatever quoted `>` the pattern matched. A `cd` in the command
/// moves where a relative script word resolves, not whether a shell runs text from this command's words, so the
/// script check here ignores `moves`.
pub(super) fn parsed_refuses(reading: &Reading, wrappers: &[String]) -> bool {
    reading.parsed.as_ref().is_some_and(|parsed| {
        let simples = parsed.all();
        let mut found = false;
        let mut targets: Vec<String> = Vec::new();
        for simple in &simples {
            for target in &simple.writes {
                let allowed = target.as_deref().is_some_and(|path| {
                    super::temp_output::allowed_path(path) && reading.raw.contains(path)
                });
                if !allowed {
                    return true;
                }
                found = true;
                if let Some(path) = target {
                    targets.push(path.clone());
                }
            }
        }
        found && super::temp_output::links_reach_writes(&simples, wrappers, &targets, &reading.raw)
    })
}

/// Whether every simple that runs text is a shell reading a literal script file with plain arguments: its own
/// bytes are unread here, but they are not the quoted words of this command. A stored value is data, not a
/// command this text runs (see [`runs_hidden_text`] for the shell values it may hold); a shell with `-c`,
/// stdin, an expanded script or a quoted argument keeps the raw-text answer.
fn runs_only_scripts(parsed: &Parsed, wrappers: &[String]) -> bool {
    if !parsed.runs_text {
        return true;
    }
    // A `cd` in the command changes where a relative script word resolves, but not whether the shell runs
    // text from this command's words, so the script word is judged with `moves = false`.
    parsed.all().into_iter().all(|simple| {
        if simple.stored {
            return !runs_shell(&simple.words, wrappers);
        }
        !runs_text(simple, wrappers)
            || (super::temp_output::script_file(simple, false)
                && simple.words.iter().all(|word| plain_script_word(word)))
    })
}

/// Whether `word` is a plain literal argument of a shell running a script file: no quote, expansion,
/// glob or escape that could hand text to the script.
fn plain_script_word(word: &str) -> bool {
    !word.contains([
        '$', '`', '*', '?', '[', ']', '{', '}', '~', '\'', '"', '\\', '(', ')',
    ])
}

/// Whether a simple runs text the parser cannot read: a stored shell value, a shell or `eval` with anything
/// other than a literal script file, a program that runs a remote or local shell, or an interpreter whose own
/// words start a program, open a file or read a value the command did not set.
fn runs_hidden_text(text: &str, parsed: &Parsed, wrappers: &[String]) -> bool {
    parsed.all().into_iter().any(|simple| {
        if simple.stored {
            return runs_shell(&simple.words, wrappers);
        }
        if runs_text(simple, wrappers) {
            return !simple.words.iter().all(|word| plain_script_word(word));
        }
        let Some(name) = program_word(&simple.words).map(basename) else {
            return false;
        };
        if TEXT_PROGRAMS.contains(&name) {
            return true;
        }
        (name.starts_with("python") || INTERPRETERS.contains(&name))
            && (simple.words.get(1).is_some_and(|word| word == "-")
                || simple.words.iter().enumerate().any(|(at, word)| {
                    (unknown(word) && !sqlite_database(&simple.words, at))
                        || SPAWNS.iter().any(|spawn| word.contains(spawn))
                        || print_redirect(word)
                        || (reads_unquoted_variable(text, word)
                            && !sqlite_database(&simple.words, at))
                }))
    })
}

/// Whether an interpreter's `print` statement redirects to a file: `awk` writes from `print "x" > "f"`,
/// which the shell never sees. A comparison `>=` is not a redirect.
fn print_redirect(word: &str) -> bool {
    word.match_indices("print").any(|(at, _)| {
        word[at..]
            .split([';', '{', '}', '\n'])
            .next()
            .is_some_and(|statement| {
                statement
                    .match_indices('>')
                    .any(|(arrow, _)| !statement[arrow + 1..].starts_with('='))
            })
    })
}

/// Whether the word at `at` is the database file of an `sqlite3` that also takes its SQL from its arguments.
/// `sqlite3` opens that file and never runs its text as code, so an unknown value there is data. A dash word
/// (an option such as `-cmd`) or a `.read` anywhere else could hand the database's position to code, so it keeps
/// the word refused; a command with no SQL argument may read its SQL from stdin, so it keeps it too.
fn sqlite_database(words: &[String], at: usize) -> bool {
    words.first().is_some_and(|program| basename(program) == "sqlite3")
        && sqlite_database_index(words) == Some(at)
        && !words[at].starts_with('-')
        && words
            .iter()
            .skip(at + 1)
            .all(|word| !word.starts_with('-') && !word.contains(".read"))
}

/// The options that change only how `sqlite3` prints or separates output: a flag, or one that takes the value
/// after it. Neither runs code, so the database word follows them. `-cmd`, `-init` and the rest keep the word refused.
const SQLITE_FLAGS: [&str; 12] = [
    "-header", "-noheader", "-csv", "-json", "-list", "-line", "-column", "-html", "-bail", "-batch", "-readonly",
    "-echo",
];
const SQLITE_VALUE_FLAGS: [&str; 3] = ["-separator", "-nullvalue", "-newline"];

/// The index of the database word: the first word after the program that is not one of those options.
fn sqlite_database_index(words: &[String]) -> Option<usize> {
    let mut at = 1;
    while let Some(word) = words.get(at) {
        if SQLITE_FLAGS.contains(&word.as_str()) {
            at += 1;
        } else if SQLITE_VALUE_FLAGS.contains(&word.as_str()) {
            at += 2;
        } else {
            break;
        }
    }
    (at + 1 < words.len()).then_some(at)
}

/// Whether `word` reads a `$` variable that is not visibly single-quoted in `text`: an interpreter may run
/// the value as code, so a redirect inside it would not be in the command text.
fn reads_unquoted_variable(text: &str, word: &str) -> bool {
    word.contains('$') && !text.contains(&format!("'{word}'"))
}

/// Whether the shell reads `text` as the parser did and evaluates no stored value, so the parsed writes are
/// all the writes there are. A form that may do either keeps the refusal, as it may hold a `>` that writes.
fn values_stay_data(text: &str, parsed: &Parsed) -> bool {
    // `${x@P}` runs the substitutions in the value of `x`. At a carriage return or a continued line the parser
    // can miss a word, or a `$(` in quotes, that the shell reads.
    if text.contains("@P") || text.contains('\r') || text.contains("\\\n") {
        return false;
    }
    // A value a program receives through its environment (`GIT_EDITOR`), or one the shell reads itself.
    if !parsed.run_values.is_empty()
        || SHELL_READS
            .iter()
            .any(|name| parsed.touched.contains(*name))
    {
        return false;
    }
    // Outside quotes, arithmetic and a subscript evaluate a value, and the parser reads a quote or an escape
    // after a backtick or a `$` in ways the shell may not.
    let seen = mask(text, &parsed.data);
    if ["((", "[", "`", "$'", "$\""]
        .iter()
        .any(|form| seen.contains(form))
    {
        return false;
    }
    // `${x}` alone: `${s:x}` evaluates `x`, and `"${x:-'$(...)'}"` runs what the parser reads as quoted.
    let plain_braces = seen.split("${").skip(1).all(|rest| {
        rest.split_once('}')
            .is_some_and(|(name, _)| is_plain_name(name))
    });
    // The parser starts a comment at the `#` of `$x#` when `x` is empty, and the shell does not.
    let chars: Vec<char> = text.chars().collect();
    plain_braces
        && !parsed.data.iter().any(|span| {
            chars.get(span.start) == Some(&'#')
                && span
                    .start
                    .checked_sub(1)
                    .is_some_and(|at| chars[at].is_alphanumeric() || matches!(chars[at], '_' | '}'))
        })
}

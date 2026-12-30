//! When the command's quoted text may be run, so it is matched as written.

use super::*;

/// Whether a simple hands text to something that runs it (`runs_shell`).
pub(in super::super) fn runs_text(simple: &Simple, wrappers: &[String]) -> bool {
    let words = simple.words.as_slice();
    words.first().is_some_and(|program| unknown(program))
        || simple.expansions[0] != Expansion::Literal
        || runs_shell(words, wrappers)
}

impl Parsed {
    /// Every simple, substitutions included.
    pub(in super::super) fn all(&self) -> Vec<&Simple> {
        fn collect<'a>(simples: &'a [Simple], out: &mut Vec<&'a Simple>) {
            for simple in simples {
                out.push(simple);
                for sub in &simple.subs {
                    collect(sub, out);
                }
            }
        }
        let mut out = Vec::new();
        collect(&self.simples, &mut out);
        out
    }
}

/// Whether the raw command holds nothing that can turn quoted text into code where this scanner does
/// not see it: a backtick, backslash, brace, `#`, `[`, `((`, `$'`, `$"`, process substitution or heredoc.
fn plain(text: &str) -> bool {
    !text.contains("((") && no_code_forms(text)
}

/// [`plain`] without the `((` test.
pub(super) fn no_code_forms(text: &str) -> bool {
    !text.contains(['`', '\\', '{', '}', '#', '['])
        && !["$'", "$\"", "<(", ">("]
            .iter()
            .any(|form| text.contains(form))
        && !text.replace("<<<", "").contains("<<")
}

/// Whether `text` names `sqlite` and has a dot command token, which sqlite3 runs and can write a file from.
pub(super) fn sqlite_dot_command(text: &str) -> bool {
    text.contains("sqlite")
        && text.match_indices('.').any(|(at, _)| {
            let token_start = at == 0
                || text[..at]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '='));
            token_start && !matches!(text[at + 1..].chars().next(), Some('/' | '.'))
        })
}

/// Whether `subs` is one bare `date +%X..` whose formats print only digits, on BSD and GNU.
pub(super) fn date_number(subs: &[Vec<Simple>]) -> bool {
    let [sub] = subs else { return false };
    let [date] = sub.as_slice() else { return false };
    let [program, format] = date.words.as_slice() else {
        return false;
    };
    program == "date"
        && !date.assigned
        && date.writes.is_empty()
        && date.subs.is_empty()
        && !date.stdout_off
        && date.expansions.iter().all(|e| *e == Expansion::Literal)
        && format.strip_prefix('+').is_some_and(|fields| {
            !fields.is_empty()
                && fields
                    .as_bytes()
                    .chunks(2)
                    .all(|field| matches!(field, [b'%', c] if b"sYmdHMSj".contains(c)))
        })
}

/// Whether `date` is the real program: the command sets no `PATH`, defines no function, and every
/// program it runs is one that cannot redefine a name.
pub(super) fn real_date(parsed: &Parsed, text: &str) -> bool {
    !parsed.touched.contains("PATH")
        && !parsed.touched.contains(EVERY_NAME)
        && !text.contains("function")
        && !text
            .match_indices('(')
            .any(|(at, _)| text[at + 1..].trim_start().starts_with(')'))
        && parsed
            .all()
            .into_iter()
            .filter(|simple| !simple.stored)
            .all(|simple| {
                program_word(&simple.words)
                    .is_some_and(|p| p == "sqlite3" || DATA_PROGRAMS.contains(&p))
            })
}

/// Whether the command may run its quoted text, so none of it stays masked.
pub(super) fn unmasks(parsed: &Parsed, text: &str, wrappers: &[String]) -> bool {
    // An assignment runs nothing, so an unknown stored value alone must not unmask the command's
    // quotes. Once a stored value is unknown, they stay masked only when the text is plain, no
    // all-capitals name is set and every program that runs, substitutions included, is a data program:
    // anything else reads the text as written, as listing what runs a value misses some.
    let (stored, run): (Vec<&Simple>, Vec<&Simple>) =
        parsed.all().into_iter().partition(|simple| simple.stored);
    if run.iter().any(|simple| runs_text(simple, wrappers))
        || stored
            .iter()
            .any(|simple| runs_shell(&simple.words, wrappers))
    {
        return true;
    }
    if !stored.iter().any(|simple| runs_text(simple, wrappers)) {
        return false;
    }
    // The shell reads variables such as PATH, IFS or PS4 itself, so setting one can run a value.
    let shell_name = |name: &String| {
        name == EVERY_NAME || (name.len() >= 2 && !name.contains(|c: char| c.is_ascii_lowercase()))
    };
    !plain(text)
        || parsed.touched.iter().any(shell_name)
        // An unknown before a `(` may be the `$` of a substitution, run wherever bash evaluates the value.
        || stored
            .iter()
            .any(|simple| !simple.subs.is_empty() || simple.end == End::Paren)
        || !run.iter().all(|simple| data_program(simple))
}

/// A `NAME=value` word that leads a command or is an argument that declares a variable.
pub(super) struct Value {
    pub(super) span: Range<usize>,
    pub(super) name: String,
    /// It is in the environment of a program outside [`DATA_PROGRAMS`] that it prefixes, or that `env`
    /// runs with it.
    pub(super) prefixes: bool,
    /// The value of an argument, see [`Parsed::handed`]; `None` for a leading word.
    pub(super) argument: Option<String>,
}

/// The positions in `words`, what follows the leading assignments of a simple, of the `NAME=value`
/// arguments of `export`, `declare`, `typeset`, `local`, `readonly` or `env` (also behind a wrapper),
/// and whether `env` runs a program that receives them.
pub(super) fn argument_values(words: &[String], wrappers: &[String]) -> (Vec<usize>, bool) {
    let Some(at) = program_index(words) else {
        return (Vec::new(), false);
    };
    if matches!(
        words[at].as_str(),
        "export" | "declare" | "typeset" | "local" | "readonly"
    ) {
        let arguments = (at + 1..words.len()).filter(|&i| is_assignment(&words[i]));
        return (arguments.collect(), false);
    }
    let wrapped = wrappers.iter().any(|w| w == basename(&words[at]));
    let first = (at..words.len())
        .find(|&i| (i == at || wrapped) && basename(&words[i]) == "env")
        .and_then(|env| (env + 1..words.len()).find(|&i| is_assignment(&words[i])));
    let Some(first) = first else {
        return (Vec::new(), false);
    };
    // `env`'s own assignments are one run; what follows it is the program and its arguments.
    let end = first
        + words[first..]
            .iter()
            .take_while(|word| is_assignment(word))
            .count();
    ((first..end).collect(), prefixes_program(&words[end..]))
}

/// Whether `words`, what follows the assignments of a simple, is a program that may run its environment.
pub(super) fn prefixes_program(words: &[String]) -> bool {
    !words.is_empty() && !program_word(words).is_some_and(|p| DATA_PROGRAMS.contains(&p))
}

/// A program outside [`DATA_PROGRAMS`] may run a stored value from its environment (git runs
/// `GIT_EDITOR`), so the deny patterns match the quoted text of a value one can receive as written
/// (see [`Parsed::run_values`]): a value prefixing the program or passed by `env`, a name already
/// exported (`lookup` knows it), or any value when the command exports. Any other variable stays in the
/// shell.
pub(super) fn read_values(
    parsed: &mut Parsed,
    values: Vec<Value>,
    lookup: &dyn Fn(&str) -> Option<String>,
) {
    let run: Vec<&Simple> = parsed.all().into_iter().filter(|s| !s.stored).collect();
    if run.iter().all(|simple| data_program(simple)) {
        return;
    }
    let exports = run.iter().any(|simple| exports(simple));
    for value in values {
        if exports || value.prefixes || lookup(&value.name).is_some() {
            parsed.run_values.push(value.span);
            parsed.handed.extend(value.argument);
        }
    }
}

/// Whether `simple` puts shell variables in the environment of programs: `export`, `set -a`,
/// `set -o allexport`, `shopt -so allexport`, or `declare`, `typeset` or `local` with an `x` flag.
fn exports(simple: &Simple) -> bool {
    let Some(program) = program_word(&simple.words) else {
        return false;
    };
    let has = |word: &str| simple.words.iter().any(|w| w == word);
    let flag = |letter: char| {
        simple.words.iter().any(|w| {
            w.strip_prefix('-')
                .is_some_and(|flags| !flags.starts_with('-') && flags.contains(letter))
        })
    };
    match program {
        "export" => true,
        "declare" | "typeset" | "local" => flag('x'),
        "set" => flag('a') || (flag('o') && has("allexport")),
        "shopt" => flag('s') && flag('o') && has("allexport"),
        _ => false,
    }
}

fn data_program(simple: &Simple) -> bool {
    program_word(&simple.words).is_some_and(|program| DATA_PROGRAMS.contains(&program))
}

/// Programs that print, compare, list or make what their words name and run none of them. Every
/// program that runs, substitutions included, must be one of these, named as here and not by a path;
/// an unknown or unlisted one reads the quoted text as written.
const DATA_PROGRAMS: [&str; 23] = [
    ":", "basename", "cat", "cd", "cut", "date", "dirname", "done", "echo", "exit", "fi", "for",
    "grep", "head", "ls", "mkdir", "pwd", "return", "sleep", "tail", "tr", "true", "wc",
];

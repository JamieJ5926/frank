//! The shell guard for a lane's commands: which git it may run, and where.
//!
//! Moved out of `lane_workspace/mod.rs` verbatim, to hold the bloat ratchet. The two public
//! refusals stay reachable as `lane_workspace::shell_refusal` and
//! `lane_workspace::shell_refuses_git_write_in_main_worktree` through re-exports in
//! `lane_workspace::mod.rs`; the command scanner lives in `shell_scan`.

use std::cell::OnceCell;
use std::path::{Path, PathBuf};

use super::shell_scan::{
    BLANKS, DEV_NULL, MAX_WRITTEN, READ_ONLY_OPS, ShellWord, command_segments, discards_output,
    first_operand_at, line_reads_only, plain_words, reads_only, shell_words,
    substituted_command_at, unquoted, writes_or_runs,
};
use super::{GitError, common_git_dir};

/// The refusal a read-only lane's shell answers a command line with, before it runs.
///
/// A lane's own commands run through the chat's bash tool, which cannot ask [`super::LaneWorkspace::git`]
/// about them: it starts a shell, not a git call. This is the same decision made on the command
/// line instead, against the same allowlist, so the two paths cannot disagree about what is
/// mutating. `None` is a command line a read-only lane may run.
///
/// The verdict is read from [`super::shell_scan::command_segments`], the text the shell would run,
/// so prose in a heredoc body cannot refuse a lane while a command substitution still can. The
/// refusal ends with the segment it refused, so the lane can see which line of its command was the
/// problem.
///
/// A redirect that writes a file (`cat > crates/x.rs`, `echo hi >> file`) is not refused here. This
/// gate knows one writer, git: [`super::shell_scan::reads_only`] names the git commands a read-only
/// lane may run, so `git status` is a check on what git would write, not on the filesystem. There
/// is no file-write check on this path, and file writes are the sandbox's rule (`sandbox.mode` in
/// frank-coding) rather than a second copy here: a copy would disagree with the sandbox and would
/// also refuse the
/// report file a read-only lane legitimately writes outside the checkout it is auditing.
///
/// What is judged as git:
/// - The program of a `$` command word is used only in the one certain shape [`certain_program`]
///   names, because the shell sets variables itself, splits words and drops empty ones. Any other
///   `$` word has the words after it judged as git's would be.
/// - A word is git, and its op is read, as bash hands it on: [`unquoted`], so `"gi"t` and `g\it`
///   are git.
/// - Behind `xargs`, git takes arguments from stdin that cannot be read, so it runs only a
///   [`READ_ONLY_OPS`] op, with the arguments on the line judged by [`line_reads_only`]; an option
///   that arrives on stdin is not seen. This applies when git is what `xargs` runs: no word between them names a program. A word names a program unless it starts
///   with `-`, is the value of an [`XARGS_VALUE_OPTIONS`] option, or is one of [`RUNNERS`], which
///   run a later word. In `xargs rg git` the `git` is rg's word, so that line is judged as any
///   other.
/// - A `git init` or `git clone` whose target is `$FRANK_SCRATCH/<name>`, in the lane's scratch
///   folder (`FRANK_SCRATCH`), is allowed when it is the only command of its line: see
///   [`scratch_repo_segment`]. `cwd` is the directory the call starts in, `None` when the call's
///   git could read another repository. Any other git line is judged as below.
/// - A literal `git` word is judged wherever it stands, unless the whole line is [`inert`]: with
///   quoted text and simple expansions [`masked`] as the shell uses them, every character is in
///   the small allowlist [`is_inert_char`] or is an expansion's `$`, and every command is a
///   literal data-only program.
/// - A `sqlite3` line that is only that command, with no pipe, redirect or other separator, has
///   its SQL argument judged as data ([`sqlite_sql_is_data`]).
/// - When a word names one of the [`PROGRAM_TEXT`] programs, whose argument is program text, the
///   segment is also split into program words at every character that is neither [`is_plain`] nor
///   one of `=`, `@` and `:`, so `git@github.com` stays one word, and each `git` among them is
///   judged with the words after it. A data string such as `"git push"` in that text is refused
///   too.
/// - The options before the op are also read as bash hands them on ([`options_refusal`]): `git -c`
///   and `--config-env` are refused unless the name is in [`HARMLESS_CONFIG`], an option word the
///   shell would expand is refused, and the op behind the options must only read.
/// - A variable that says what such a setting says ([`GIT_ENVIRONMENT`]) is refused where the
///   line assigns it ([`sets_git_environment`]) and shows git: when a command [`may_run_git`],
///   only a later one for an `export`.
pub fn shell_refusal(command: &str, cwd: Option<&Path>, scratch: Option<&Path>) -> Option<String> {
    let segments = command_segments(command);
    let scratch_repo = scratch_repo_segment(command, &segments, cwd, scratch);
    // The one test before the forms of `PRINTING_OPS` and of a lookup, which any other line is
    // refused without.
    let plain = plain_command(command);
    // The word without the backslash of a line continuation glued to it: `git\<newline>` is git.
    let word = |token: &str| unquoted(token.strip_suffix('\\').unwrap_or(token));
    let names_git = |token: &&str| {
        last_part(token.trim_matches(['"', '\''])) == "git" || last_part(&word(token)) == "git"
    };
    // What all the git ops of this command may still read and write out.
    let mut left = MAX_WRITTEN;
    // Each looked for once, however many assignments ask.
    let last_git = OnceCell::new();
    let handed_git = OnceCell::new();
    let shows_git = |from: usize| {
        last_git
            .get_or_init(|| segments.iter().rposition(|segment| may_run_git(segment)))
            .is_some_and(|last| last >= from)
            || *handed_git.get_or_init(|| {
                (command.contains("<<") || command.contains('|')) && self::names_git(command)
            })
    };
    for (index, segment) in segments.iter().enumerate() {
        // The `git init` or `git clone` in the lane's scratch folder, as `scratch_repo_segment` reads it.
        if scratch_repo == Some(index) {
            continue;
        }
        let tokens: Vec<&str> = segment.split_whitespace().collect();
        // Such a char is part of a word to bash but a break to `env -S`, so no single reading
        // of the line is certain.
        if segment.contains(|c: char| c.is_whitespace() && !BLANKS.contains(&c))
            && tokens.iter().any(names_git)
        {
            return Some(format!(
                "lane workspace is read-only: a git line holding a blank the shell does not split \
                 on cannot be read, so it is refused: {segment}"
            ));
        }
        // Judged ahead of the token path, so none of its `continue`s can skip it. It needs no
        // git in the line either, as the shell keeps an `export` for the commands after it.
        let program_text = tokens
            .iter()
            .any(|token| PROGRAM_TEXT.contains(&last_part(&word(token))));
        if sets_git_environment(segment, index, program_text, &shows_git) {
            return Some(format!(
                "lane workspace is read-only: {SETTING_REFUSED}: {segment}"
            ));
        }
        // Its `git` words are names to look up, and no program.
        if plain && looks_up(command, &tokens) {
            continue;
        }
        // The SQL argument of `sqlite3` is data only on a line that is just that command: a pipe, a
        // redirect or a substitution would hand its output to something that runs it.
        if plain
            && segments.len() == 1
            && !command.contains(['>', '<'])
            && sqlite_sql_is_data(segment)
        {
            continue;
        }
        if program_text {
            let words: Vec<&str> = segment
                .split(|c: char| !is_plain(c) && !matches!(c, '=' | '@' | ':'))
                .filter(|word| !word.is_empty())
                .collect();
            // Each git among them reads all the words after it, joined and then split again.
            let mut after_len: usize = words.iter().map(|word| word.len() + 1).sum();
            for (at, word) in words.iter().enumerate() {
                after_len -= word.len() + 1;
                if last_part(word) != "git" {
                    continue;
                }
                let Some(rest) = left.checked_sub(2 * after_len) else {
                    if inert(command) {
                        break;
                    }
                    return Some(format!(
                        "lane workspace is read-only: the git words in this program text are too \
                         many to judge, so it is refused; run each git command on its own: {segment}"
                    ));
                };
                left = rest;
                let args = &words[at + 1..];
                if let Some(refusal) = first_operand_at(args)
                    .and_then(|end| {
                        let after = &args[end + 1..];
                        write_refusal(args[end], &after.join(" "), segment, &mut left, plain)
                    })
                    .or_else(|| options_refusal(&args.join(" "), segment, true, plain))
                    && !inert(command)
                {
                    return Some(refusal);
                }
            }
        }
        let mut git_at = tokens.iter().position(names_git);
        let mut unreadable = None;
        // A `$` command word is judged before any literal `git` behind it, so a trailing `git`
        // argument does not divert the judgement to that word as if it were the command.
        if let Some(cmd) =
            substituted_command_at(&tokens).filter(|cmd| git_at.is_none_or(|at| *cmd <= at))
        {
            match certain_program(command, &segments, index, cmd) {
                Some(_) => {
                    git_at = tokens[cmd + 1..]
                        .iter()
                        .position(names_git)
                        .map(|at| cmd + 1 + at);
                }
                None => {
                    git_at = Some(cmd);
                    unreadable = Some(tokens[cmd]);
                }
            }
        }
        let Some(at) = git_at else {
            continue;
        };
        let args = &tokens[at + 1..];
        let operand = first_operand_at(args).map(|end| (end, unquoted(args[end])));
        // A `$` program with no operand runs no git op, so its expanded flags are its own.
        if (unreadable.is_none() || operand.is_some())
            && let Some(refusal) = options_refusal(
                text_after(segment, tokens[at]),
                segment,
                program_text,
                plain,
            )
            && !inert(command)
        {
            // Git's own wording would name a git op nobody typed, unless the program is a `git`.
            return Some(match unreadable.filter(|program| !names_git(program)) {
                Some(program) => unreadable_refusal(program, segment),
                None => refusal,
            });
        }
        // A program between `xargs` and `git` takes that `git` as its own word.
        if command_word_at(&tokens).is_some_and(|cmd| {
            cmd < at
                && last_part(&word(tokens[cmd])) == "xargs"
                && !(cmd + 1..at).any(|i| {
                    let name = word(tokens[i]);
                    // A lone continuation backslash is no word at all.
                    !name.is_empty()
                        && !name.starts_with('-')
                        && !XARGS_VALUE_OPTIONS.contains(&word(tokens[i - 1]).as_str())
                        && !RUNNERS.contains(&last_part(&name))
                })
        }) {
            if let Some((end, op)) = operand
                && READ_ONLY_OPS.contains(&op.as_str())
            {
                let text = text_after(segment, args[end]);
                match line_reads_only(&op, text, &mut left) {
                    Some(true) => continue,
                    Some(false) => {}
                    None => return Some(unjudged(segment)),
                }
            }
            return Some(format!(
                "lane workspace is read-only: git behind xargs takes arguments from stdin that \
                 cannot be read, so it is refused: {segment}"
            ));
        }
        let Some((end, op)) = operand else {
            continue;
        };
        let text = text_after(segment, args[end]);
        let Some(refusal) = write_refusal(&op, text, segment, &mut left, plain) else {
            continue;
        };
        // Every command of an inert line is a literal data-only program, so its `git` is data.
        if inert(command) {
            continue;
        }
        return Some(match unreadable {
            Some(program) => unreadable_refusal(program, segment),
            None => refusal,
        });
    }
    None
}

/// The options a `git init` may take in a read-only lane's scratch folder. Any other option is
/// refused, so none that names a path, a config value or a program is reachable here.
const INIT_OPTIONS: &[&str] = &["-q", "--quiet", "--bare"];

/// The options a `git clone` may take in a read-only lane's scratch folder. `--upload-pack`, `-c`,
/// `--template` and `--separate-git-dir` name a program, a config value or another path, so they are
/// refused.
const CLONE_OPTIONS: &[&str] = &[
    "-q",
    "--quiet",
    "-n",
    "--no-checkout",
    "--bare",
    "--single-branch",
    "--no-single-branch",
];

/// Whether `command` is one `git init` or one `git clone` whose target is a folder in `scratch`, the
/// lane's scratch folder (`FRANK_SCRATCH`), so a read-only lane may run it. Returns the index of that
/// segment in `segments`, which is then the line's only one.
///
/// The line must be that git command alone: one segment, so no `cd`, no other command and no chaining;
/// no `;`, `|`, `&`, `(`, `)`, backtick, `<`, `>`, newline or carriage return; and no blank or control
/// character other than space and tab. `cwd` is the directory the call starts in. It is `None` when the
/// call's git could read another repository (a remote call, or a `GIT_*` variable in its environment),
/// and then nothing is allowed. The target is absolute, so the directory itself does not change where
/// the repository lands. The scratch folder and the lane folder it sits in (its parent) must each be a
/// real folder, not a symlink. Anything not certain is `None`, so its git op is refused as before.
fn scratch_repo_segment(
    command: &str,
    segments: &[String],
    cwd: Option<&Path>,
    scratch: Option<&Path>,
) -> Option<usize> {
    let scratch = scratch?;
    // Without a directory the call's git may read another repository, so nothing is allowed.
    if cwd.is_none()
        || !plain_command(command)
        || command.contains([';', '|', '&', '(', ')', '`', '<', '>', '\n', '\r'])
        || command
            .contains(|c: char| (c.is_whitespace() || c.is_control()) && !matches!(c, ' ' | '\t'))
    {
        return None;
    }
    // A symlink's own metadata is not a directory's. The lane folder is checked too: a link that
    // replaces it would lead the scratch folder outside the lane, and the scratch folder's own
    // metadata does not show that.
    let real_dir = |path: &Path| path.symlink_metadata().is_ok_and(|meta| meta.is_dir());
    if !real_dir(scratch) || !scratch.parent().is_some_and(real_dir) {
        return None;
    }
    let [segment] = segments else {
        return None;
    };
    creates_in_scratch(segment, scratch).then_some(0)
}

/// Whether `segment` is a `git init` or a `git clone` whose words are certain and whose target is free
/// in `scratch`. `init` takes only [`INIT_OPTIONS`] and one target, which must be absent or an empty
/// folder ([`is_free_for_init`]). `clone` takes only [`CLONE_OPTIONS`], then one source and the target,
/// which must be absent ([`is_absent`]). The source is one plain word. A `clone` with one operand is refused, as git would name its
/// directory itself. The op is the word right after `git`, so `git -C <dir>` and any other option
/// before it are refused.
fn creates_in_scratch(segment: &str, scratch: &Path) -> bool {
    let words: Vec<&str> = segment.split_whitespace().collect();
    let (op, options) = match words.as_slice() {
        ["git", "init", ..] => ("init", INIT_OPTIONS),
        ["git", "clone", ..] => ("clone", CLONE_OPTIONS),
        _ => return false,
    };
    let mut positional = Vec::new();
    for word in &words[2..] {
        if !word.starts_with('-') {
            positional.push(*word);
        } else if !options.contains(word) {
            return false;
        }
    }
    match (op, positional.as_slice()) {
        ("init", [dir]) => {
            scratch_target(dir, scratch).is_some_and(|target| is_free_for_init(&target))
        }
        ("clone", [source, dir]) => {
            plain_word(source).is_some()
                && scratch_target(dir, scratch).is_some_and(|target| is_absent(&target))
        }
        _ => false,
    }
}

/// The path `word` names when it is `$FRANK_SCRATCH/<name>`, bare or quoted as a whole: a folder
/// directly in `scratch`. `<name>` is one [`plain_word`] with no `/` and not `.` or `..`, so
/// `$FRANK_SCRATCH//x` (an absolute path to `Path::join`), a trailing slash, a second part and `..`
/// are all `None`. Any other word is `None` too.
fn scratch_target(word: &str, scratch: &Path) -> Option<PathBuf> {
    let text = word
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(word);
    let name = plain_word(text.strip_prefix("$FRANK_SCRATCH/")?)?;
    (!name.contains('/') && !matches!(name, "." | "..")).then(|| scratch.join(name))
}

/// `text` when the shell takes it as written: not empty, not an option, and with no quote, blank,
/// glob, brace, `~` or `$` in it. Anything else is not certain.
fn plain_word(text: &str) -> Option<&str> {
    let plain = !text.is_empty()
        && !text.starts_with('-')
        && !text.contains(|c: char| c.is_whitespace() || "$`*?[]{}~\\\"'".contains(c));
    plain.then_some(text)
}

/// Whether nothing at all is at `path`, not even a link to nothing.
fn is_absent(path: &Path) -> bool {
    matches!(
        path.symlink_metadata(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

/// Whether `git init` may take `path`: nothing is at it, or it is a folder with no entries. A link is
/// never a folder here, even one to an empty folder, and a dangling link is present. Any entry at all,
/// a `.git` of any kind included, refuses it, so an init never reinitializes a repository or lands
/// among files.
fn is_free_for_init(path: &Path) -> bool {
    is_absent(path)
        || (path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
            && path
                .read_dir()
                .is_ok_and(|mut entries| entries.next().is_none()))
}

/// The refusal for `program`, a `$` command word of `segment` that [`certain_program`] cannot name.
fn unreadable_refusal(program: &str, segment: &str) -> String {
    format!(
        "lane workspace is read-only: the program `{program}` cannot be read, because its name \
         comes from a variable, so it is refused; write its full path and it can be judged: \
         {segment}"
    )
}

/// What `segment` says after `token`, one of its own words. The words alone do not tell an escaped
/// blank from a continued line.
fn text_after<'a>(segment: &'a str, token: &str) -> &'a str {
    &segment[token.as_ptr() as usize + token.len() - segment.as_ptr() as usize..]
}

/// The `-c` and `--config-env` names a reading git may carry. Any other can name a program that
/// git runs (`core.fsmonitor`, `core.pager`, `core.hooksPath`, `diff.external`, `alias.*`).
const HARMLESS_CONFIG: &[&str] = &[
    "color.ui",
    "core.abbrev",
    "core.autocrlf",
    "core.deltabasecachelimit",
    "core.quotepath",
    "diff.mnemonicprefix",
    "diff.noprefix",
    "diff.relative",
    "grep.linenumber",
    "http.lowspeedlimit",
    "http.lowspeedtime",
    "http.version",
];

/// The git options that take the next word as their value, besides `-c` and `--config-env`.
const GIT_VALUE_OPTIONS: &[&str] = &[
    "-C",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--super-prefix",
    "--attr-source",
    "--shallow-file",
];

const SETTING_REFUSED: &str = "a git setting that can run a program is refused";

/// Whether the `name=value` of a `-c` or `--config-env` names a [`HARMLESS_CONFIG`] entry,
/// whatever its case, or is `core.pager` with `cat` or nothing. `value_read` says that the value
/// on the line is certainly the one git gets: `--config-env` names a variable there instead, and
/// program text loses its quoting.
fn harmless_setting(setting: &str, value_read: bool) -> bool {
    let (name, value) = match setting.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (setting, None),
    };
    HARMLESS_CONFIG
        .iter()
        .any(|harmless| name.eq_ignore_ascii_case(harmless))
        || value_read
            && name.eq_ignore_ascii_case("core.pager")
            && matches!(value, Some("" | "cat"))
}

/// The environment variables that hand git a program to run, or settings that can name one, each
/// with the values that do neither. `GIT_CONFIG_KEY_<n>` is judged by the name it holds, so
/// `GIT_CONFIG_COUNT` and `GIT_CONFIG_VALUE_<n>` alone set nothing.
const GIT_ENVIRONMENT: &[(&str, &[&str])] = &[
    ("GIT_ASKPASS", &["", "true", "echo"]),
    ("GIT_CONFIG_GLOBAL", &["", DEV_NULL]),
    ("GIT_CONFIG_PARAMETERS", &[""]),
    ("GIT_CONFIG_SYSTEM", &["", DEV_NULL]),
    ("GIT_EXEC_PATH", &[""]),
    ("GIT_EXTERNAL_DIFF", &[""]),
    ("GIT_PAGER", &["", "cat"]),
    ("GIT_PROXY_COMMAND", &[""]),
    ("GIT_SSH", &[""]),
    ("GIT_SSH_COMMAND", &[""]),
];

/// Whether assigning `value` to `name`, a variable of [`GIT_ENVIRONMENT`] or a
/// `GIT_CONFIG_KEY_<n>`, can make git run a program. `name` ends in the `+` of a `NAME+=value`.
/// `value_read` is as in [`harmless_setting`].
fn harmful_assignment(name: &str, value: &str, value_read: bool) -> bool {
    // `NAME+=value` adds to what the variable already holds, so only adding nothing is harmless.
    let appended = name.ends_with('+');
    let name = name.strip_suffix('+').unwrap_or(name);
    let harmless = value_read && (!appended || value.is_empty());
    if name.starts_with("GIT_CONFIG_KEY_") {
        return !(harmless
            && HARMLESS_CONFIG
                .iter()
                .any(|setting| value.eq_ignore_ascii_case(setting)));
    }
    GIT_ENVIRONMENT
        .iter()
        .any(|(variable, values)| name == *variable && !(harmless && values.contains(&value)))
}

/// Whether a piece of program text is such an assignment. `text` starts at its name. The value is
/// read as one word, plain or in one pair of quotes, and a blank, an operator or the end of the
/// text must follow it; a value written any other way is not certain.
fn harmful_in_text(text: &str, expands: bool) -> bool {
    let Some((name, rest)) = text.split_once('=') else {
        return false;
    };
    let quote = rest.chars().next().filter(|c| matches!(c, '\'' | '"'));
    let body = &rest[usize::from(quote.is_some())..];
    let (value, tail) = body.split_at(body.find(|c| !is_plain(c)).unwrap_or(body.len()));
    let tail = match quote {
        Some(quote) => tail.strip_prefix(quote),
        None => Some(tail),
    };
    let ends = tail.is_some_and(|tail| {
        tail.chars()
            .next()
            .is_none_or(|c| " \t\n;&|()<>".contains(c))
    });
    harmful_assignment(name, value, ends && !expands)
}

/// The words that stand before a command word without being it.
const KEYWORDS: &[&str] = &[
    "!", "{", "if", "then", "else", "elif", "do", "while", "until",
];

/// The programs that run the command written after them in the same words.
const WRAPPERS: &[&str] = &["env", "time", "nohup", "command"];

/// The index of the command word among `words`, past assignments, [`KEYWORDS`], [`WRAPPERS`] and
/// the wrappers' own options. The `-S` of `env` holds the command in its text, so it stays.
fn command_index(words: &[ShellWord]) -> Option<usize> {
    let (mut at, mut wrapped) = (0, false);
    while let Some(word) = words.get(at) {
        let text = word.text.as_str();
        let assigns = text
            .split_once('=')
            .is_some_and(|(name, _)| is_name(name.strip_suffix('+').unwrap_or(name)));
        if WRAPPERS.contains(&last_part(text)) {
            wrapped = true;
        } else if wrapped && matches!(text, "-u" | "--unset" | "-C" | "--chdir") {
            at += 1;
        } else if !(assigns
            || KEYWORDS.contains(&text)
            || wrapped
                && text.starts_with('-')
                && !text.starts_with("-S")
                && !text.starts_with("--split-string"))
        {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// Whether the command whose words start with its program only reads and prints them. `rg` is as
/// `grep`, unless a word can hand it a program to run.
fn only_prints(words: &[ShellWord]) -> bool {
    let Some(program) = words.first() else {
        return false;
    };
    DATA_ONLY.contains(&program.text.as_str())
        || program.text == "rg"
            && !words.iter().any(|word| {
                word.expands
                    || word.text.starts_with("--pre")
                    || word.text.starts_with("--hostname-bin")
            })
}

/// Whether a word of `text`, or a word of program text in it, names git.
fn names_git(text: &str) -> bool {
    text.split(|c: char| !is_plain(c))
        .map(last_part)
        .any(|name| name == "git" || name.starts_with("git-"))
}

/// Whether `segment` is a `sqlite3` command whose arguments are SQL the shell passes as written,
/// so the words in them are data, not git: `sqlite3 ':memory:' "select 'read-only git' when_y"`.
/// Such an argument runs nothing unless [`sql_runs_shell`] says it can. An option (`-cmd` and
/// `-init` name a command or a file), a word the shell builds (an expansion) or a glob makes the
/// line judged as before.
fn sqlite_sql_is_data(segment: &str) -> bool {
    let words = shell_words(segment);
    let Some(at) = command_index(&words) else {
        return false;
    };
    last_part(&words[at].text) == "sqlite3"
        && words[at + 1..].iter().all(|word| {
            !word.expands && !word.text.starts_with('-') && !sql_runs_shell(&word.text)
        })
}

/// Whether the SQL argument `text` can run a shell command, or write a file a later command could
/// run: a line that starts with `.` is a dot-command (`.system`, `.shell`, `.once "|cmd"`,
/// `.import "|cmd"`, `.read`), `edit`, in any case, names the CLI's `edit(VALUE, EDITOR)`
/// function, which runs EDITOR, and `writefile` writes a text file.
fn sql_runs_shell(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    text.split('\n').any(|line| line.trim_start().starts_with('.'))
        || lower.contains("edit")
        || lower.contains("writefile")
}

/// Whether `segment` shows git: it names git, or its program cannot be read. A script file is not
/// read, so what it runs is not seen.
fn may_run_git(segment: &str) -> bool {
    let words = shell_words(segment);
    let command = command_index(&words);
    if command.is_some_and(|at| only_prints(&words[at..])) {
        return false;
    }
    // A glob, a brace or `[` also expands, but its text is still there to read.
    command.is_some_and(|at| words[at].expands && !words[at].text.contains(['*', '?', '[', '{']))
        || names_git(segment)
        || words.iter().any(|word| names_git(&word.text))
}

/// Whether `segment`, the command at `index` of its line, sets such a variable for git: as a prefix, through `env`,
/// `export` or `declare`, or inside a word that is itself program text. The words are the ones bash hands on,
/// those after a `git` command word are git's own, and a program that [`only_prints`] runs none.
///
/// It counts only when the line shows git. An `export` lasts for the commands after it, so one of
/// those has to; a prefix can be read by a function, so any command may. A heredoc or a pipe can
/// hand a program its text, so git named anywhere on such a line counts. The shell ends with the
/// call. `shows_git` says whether the line shows git from the command at its argument on.
fn sets_git_environment(
    segment: &str,
    index: usize,
    program_text: bool,
    shows_git: &dyn Fn(usize) -> bool,
) -> bool {
    let words = shell_words(segment);
    let command = command_index(&words);
    let program = command.map_or("", |at| words[at].text.as_str());
    if command.is_some_and(|at| only_prints(&words[at..])) {
        return false;
    }
    let end = command
        .filter(|_| last_part(program) == "git")
        .unwrap_or(words.len());
    let splits = program_text || words.iter().any(|word| last_part(&word.text) == "env");
    let breaks = |c: char| !is_plain(c) && !matches!(c, '=' | '@' | ':' | '+');
    words[..end].iter().enumerate().any(|(at, word)| {
        // `bash -c` and `env -S` read further words out of one.
        if splits
            && word.text.contains(breaks)
            && word.text.split(breaks).any(|piece| {
                let piece_at = piece.strip_prefix("-S").unwrap_or(piece);
                let start = piece_at.as_ptr() as usize - word.text.as_ptr() as usize;
                piece_at.contains('=') && harmful_in_text(&word.text[start..], word.expands)
            })
        {
            return shows_git(0);
        }
        // Such text is a command line, read above, and no assignment of its own.
        if (program_text || program.starts_with("-S"))
            && command.is_some_and(|command| at >= command)
            && word.text.contains(BLANKS)
        {
            return false;
        }
        if !word
            .text
            .split_once('=')
            .is_some_and(|(name, value)| harmful_assignment(name, value, !word.expands))
        {
            return false;
        }
        let from = match command {
            Some(command) if at >= command && program == "export" => index + 1,
            _ => 0,
        };
        shows_git(from)
    })
}

/// The refusal for what `text`, the line after a `git`, holds up to its op, read as the words bash
/// makes of it. [`first_operand_at`] splits on blanks, so a quoted value or an option that takes
/// the next word can show it a false op; this only adds refusals to what that reading gives.
/// git takes `-c` only as a word of its own.
fn options_refusal(text: &str, segment: &str, program_text: bool, plain: bool) -> Option<String> {
    let refused = |why: &str| Some(format!("lane workspace is read-only: {why}: {segment}"));
    let setting_refused = || refused(SETTING_REFUSED);
    let mut words = shell_words(text).into_iter();
    let mut options = false;
    while let Some(word) = words.next() {
        let option = word.text.starts_with('-');
        // A quoted `--name=value` stays one word of that name, whatever it expands to.
        if word.expands
            && (option || options)
            && (word.loose || !(word.text.starts_with("--") && word.text.contains('=')))
        {
            return refused("a git option the shell would expand cannot be read, so it is refused");
        }
        if !option {
            // With no option before it, this is the op [`first_operand_at`] read.
            if !options {
                return None;
            }
            let op = word.text.as_str();
            let reads = if !plain && PRINTING_OPS.contains(&op) {
                false
            } else if READ_ONLY_OPS.contains(&op) {
                !writes_or_runs(op, words)
            } else {
                let rest: Vec<String> = words.map(|word| word.text).collect();
                reads_only(op, &rest.iter().map(String::as_str).collect::<Vec<_>>())
            };
            return if reads {
                None
            } else {
                Some(format!(
                    "{}: {segment}",
                    GitError::MutatingRefused(op.to_owned())
                ))
            };
        }
        options = true;
        match word.text.as_str() {
            "-c" | "--config-env" => {
                // A loose value can become further options.
                let literal = word.text == "-c" && !program_text;
                if !words.next().is_some_and(|value| {
                    !value.loose && harmless_setting(&value.text, literal && !value.expands)
                }) {
                    return setting_refused();
                }
            }
            flag if GIT_VALUE_OPTIONS.contains(&flag) => {
                words.next();
            }
            flag => {
                if flag
                    .strip_prefix("--config-env=")
                    .is_some_and(|setting| !harmless_setting(setting, false))
                {
                    return setting_refused();
                }
            }
        }
    }
    None
}

/// The refusal for the git `op` of `segment`, with `text` written after it there, `None` when it
/// only reads. `plain` is [`plain_command`]'s answer for the whole line.
fn write_refusal(
    op: &str,
    text: &str,
    segment: &str,
    left: &mut usize,
    plain: bool,
) -> Option<String> {
    if op == "stash" {
        return Some(format!("{}: {segment}", GitError::StashRefused));
    }
    let reads = if !plain && PRINTING_OPS.contains(&op) {
        Some(false)
    } else {
        line_reads_only(op, text, left)
    };
    match reads {
        Some(true) => None,
        Some(false) => Some(format!(
            "{}: {segment}",
            GitError::MutatingRefused(op.to_owned())
        )),
        None => Some(unjudged(segment)),
    }
}

/// The refusal for a reading git op whose defaults and brace lists are too much to write out.
fn unjudged(segment: &str) -> String {
    format!(
        "lane workspace is read-only: the defaults and brace lists of this git line have too many \
         readings to judge, so it is refused; write their words out: {segment}"
    )
}

/// Programs that run another program named in their words.
const RUNNERS: &[&str] = &[
    "env", "sh", "bash", "zsh", "dash", "ksh", "fish", "xargs", "sudo", "doas", "nohup", "time",
    "command", "builtin", "coproc", "nice", "timeout", "setsid", "exec", "eval", "source", "find",
    "ssh", "awk", "python", "python3", "perl", "ruby", "node",
];

/// Programs whose argument is program text, which can start git from inside one quoted shell word.
/// Narrower than [`RUNNERS`]: the others there run a program named by a word of their own.
const PROGRAM_TEXT: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ksh", "fish", "eval", "ssh", "awk", "python", "python3", "perl",
    "ruby", "node",
];

/// The `xargs` options that take their value as the next word.
const XARGS_VALUE_OPTIONS: &[&str] = &[
    "-I", "-J", "-L", "-n", "-P", "-E", "-s", "-d", "-a", "-R", "-S",
];

/// Programs whose words are only ever data to them; [`only_prints`] adds `rg`.
const DATA_ONLY: &[&str] = &[
    "echo", "printf", "grep", "egrep", "fgrep", "head", "tail", "wc", "cat", "ls", "cd", "pwd",
    "true", "false", "cut", "tr", "uniq", "sleep", ":",
];

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_name(word: &str) -> bool {
    word.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && word.chars().all(is_name_char)
}

/// A character a [`masked`] line may hold in an [`inert`] line, besides the `$` that stands for an
/// expansion. None of them starts an expansion or a substitution.
fn is_inert_char(c: char) -> bool {
    is_name_char(c) || " \t_./-=:,@%+~'\";&|>".contains(c)
}

/// A character of a value or path segment the shell takes as written.
fn is_plain(c: char) -> bool {
    is_name_char(c) || matches!(c, '.' | '/' | '~' | '-')
}

/// The part of `word` after its last `/`: the name of the program a path runs.
fn last_part(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or_default()
}

fn assignment(token: &str) -> Option<(&str, &str)> {
    token.split_once('=').filter(|(name, _)| is_name(name))
}

/// The index of the command word: the first token that is neither an assignment nor a wrapper.
fn command_word_at(tokens: &[&str]) -> Option<usize> {
    tokens.iter().position(|token| {
        assignment(token).is_none() && !matches!(*token, "env" | "time" | "nohup" | "command")
    })
}

/// The ops that run only on a [`plain_command`], in the flags [`reads_only`] names.
const PRINTING_OPS: &[&str] = &["hash-object", "archive"];

/// What no [`plain_command`] holds. Behind each, bash can read a line otherwise than
/// [`command_segments`] and [`shell_words`] do, or give a lookup's name another meaning:
/// comments, `$'...'`, escapes, braces, `>|`, process substitutions, backticks and `$[...]` move
/// where a command or a word ends; so do a heredoc and a `case` pattern inside a `$(...)`, and a
/// word glued behind one (`$(x)-w` is read as the parameter `$-`); the rest define functions and
/// aliases, turn such syntax on or move a name (`hash -p`).
const NOT_PLAIN: &[&str] = &[
    "#", "$'", "$\"", "\\", "{", "}", ">|", "<(", ">(", "`", "$[", "<<", ")-", "esac", "alias",
    "shopt", "extglob", "function", "hash -",
];

/// Whether every word of each command on the line is where the text shows it, so that the forms of
/// [`PRINTING_OPS`] and of a lookup can be judged from it. This is a test of the text alone, not a
/// further reading of bash: a line that fails it is refused those forms, whatever it means.
fn plain_command(command: &str) -> bool {
    let bare: String = command.chars().filter(|c| !BLANKS.contains(c)).collect();
    // A `$(...)` inside the quotes of another one ends the outer one early, so several must each
    // be without quotes and parentheses.
    let flat = || {
        command.split("$(").skip(1).all(|body| {
            body.split_once(')')
                .is_some_and(|(body, _)| !body.contains(['(', '"', '\'']))
        })
    };
    !NOT_PLAIN.iter().any(|mark| command.contains(mark))
        && !bare.contains("()")
        && (command.matches("$(").count() < 2 || flat())
}

/// Whether the command of `tokens` only says where a program is: `which`, `type` or `command -v`.
/// Not when `command`, the whole line, runs the lookup inside a substitution, whose output can be
/// run. It counts only on a [`plain_command`].
fn looks_up(command: &str, tokens: &[&str]) -> bool {
    let at = tokens
        .iter()
        .position(|token| assignment(token).is_none() && !KEYWORDS.contains(token));
    let name = match at.map(|at| &tokens[at..]) {
        Some([name @ ("which" | "type"), ..]) => *name,
        Some([name @ "command", "-v", ..]) => *name,
        _ => return false,
    };
    !command
        .match_indices(name)
        .any(|(at, _)| command[..at].trim_end().ends_with("$("))
}

/// The program the `$` command word at `segments[index]`, word `cmd`, runs. It is used only in
/// this one certain shape, because the shell sets variables itself, splits words and drops empty
/// ones: the line is only one plain assignment to `NAME`, then `;`, `&&` or a newline, then that
/// one command: `$NAME/path` or `${NAME}/path` as the first word, with plain arguments that name
/// no runner and no disguised git. Nothing may be piped from it or follow it, because
/// `$B/echo push | xargs git` runs what the command prints. Everything else is `None` and is
/// judged as git.
fn certain_program(command: &str, segments: &[String], index: usize, cmd: usize) -> Option<String> {
    if segments.len() != 2 || index != 1 || cmd != 0 {
        return None;
    }
    // A value holding a space is not plain, so this is a single assignment and nothing else.
    let (name, value) = assignment(&segments[0])?;
    let value = ['"', '\'']
        .iter()
        .find_map(|&quote| value.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(value);
    if !value.chars().all(is_plain) {
        return None;
    }
    let tokens: Vec<&str> = segments[1].split_whitespace().collect();
    let first = *tokens.first()?;
    let rest = command
        .trim_start()
        .strip_prefix(segments[0].as_str())?
        .trim_start_matches([' ', '\t']);
    let rest = [";", "&&", "\n"]
        .iter()
        .find_map(|separator| rest.strip_prefix(separator))?;
    if !rest.trim_start().starts_with(first) {
        return None;
    }
    let word = first.replace('"', "");
    let reference = word.strip_prefix('$')?;
    let (used, path) = match reference.strip_prefix('{') {
        Some(braced) => braced.split_once('}')?,
        None => reference.split_at(reference.find(|c| !is_name_char(c))?),
    };
    let path = path.strip_prefix('/')?;
    if used != name
        || !path
            .split('/')
            .all(|part| !part.is_empty() && part.chars().all(is_plain))
    {
        return None;
    }
    let is_git = |name: &str| name == "git" || name.starts_with("git-");
    let program = last_part(path);
    let lower = program.to_ascii_lowercase();
    if is_git(&lower) || RUNNERS.contains(&lower.as_str()) {
        return None;
    }
    let plain_argument = |word: &&str| {
        let last = last_part(word);
        let lower = last.to_ascii_lowercase();
        !word.contains(['"', '\'', '*', '?', '[', '<', '>'])
            && !RUNNERS.contains(&lower.as_str())
            // A literal `git` is left to the judgement of literal git words.
            && (!is_git(&lower) || last == "git")
    };
    plain_words(&tokens[1..])?
        .iter()
        .all(plain_argument)
        .then(|| program.to_owned())
}

/// The command as the shell uses it, for [`inert`] to judge. Inside quotes, every character that
/// is not a name character or `-` becomes `_`, so quoted text stays one word of data. A simple
/// expansion (`$name`, `${name}`, `$?` and the like) becomes one `$`. `None` when the line cannot
/// be read this way: a command substitution or a backtick in double quotes, arithmetic, any other
/// `$` form, or a quote left open. Outside quotes everything else is copied as written.
fn masked(command: &str) -> Option<String> {
    let mut line = String::with_capacity(command.len());
    let mut chars = command.chars().peekable();
    let mut quote = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, '\'' | '"') => {
                quote = Some(c);
                line.push(c);
            }
            (Some(open), _) if open == c => {
                quote = None;
                line.push(c);
            }
            // Copied out first: a match on the peeked place would keep `chars` borrowed.
            (None | Some('"'), '$') => match { *chars.peek()? } {
                '{' => {
                    chars.next();
                    let (mut length, mut digits) = (0, 0);
                    let first = *chars.peek()?;
                    while let Some(next) = chars.next_if(|&next| is_name_char(next)) {
                        length += 1;
                        digits += usize::from(next.is_ascii_digit());
                    }
                    let named = length > 0 && (!first.is_ascii_digit() || digits == length);
                    if !named || chars.next() != Some('}') {
                        return None;
                    }
                    line.push('$');
                }
                next if next.is_ascii_alphabetic() || next == '_' => {
                    while chars.next_if(|&next| is_name_char(next)).is_some() {}
                    line.push('$');
                }
                next if next.is_ascii_digit() || "?#$!@*-".contains(next) => {
                    chars.next();
                    line.push('$');
                }
                '(' | '[' => return None,
                // bash joins a continued line first, so `$\<newline>(` is a substitution.
                '\\' if chars.clone().nth(1) == Some('\n') => return None,
                // In double quotes a `$` that starts no expansion is text.
                _ if quote.is_some() => line.push('_'),
                _ => return None,
            },
            (Some('"'), '`') => return None,
            // bash removes a continued line, so `"-\<newline>v"` is `-v`.
            (Some('"'), '\\') => {
                if chars.next()? != '\n' {
                    line.push_str("__");
                }
            }
            (Some(_), _) => line.push(if is_name_char(c) || c == '-' { c } else { '_' }),
            (None, _) => line.push(c),
        }
    }
    quote.is_none().then_some(line)
}

/// Whether the line is data only, so a `git` among its words is not run: in the [`masked`] line
/// every character is `$` or in the small allowlist [`is_inert_char`], and every command is a
/// literal data-only program. Anything else is judged as git. It is judged over the whole line,
/// because `echo git push | sh` runs what one segment only prints.
fn inert(command: &str) -> bool {
    let Some(line) = masked(command) else {
        return false;
    };
    line.chars().all(|c| c == '$' || is_inert_char(c))
        && command_segments(&line).iter().all(|segment| {
            let tokens: Vec<&str> = segment.split_whitespace().collect();
            let at = command_word_at(&tokens);
            let plain_assignments = tokens[..at.unwrap_or(tokens.len())]
                .iter()
                .filter_map(|token| assignment(token))
                .all(|(name, value)| {
                    !matches!(name, "PATH" | "IFS" | "BASH_ENV" | "ENV")
                        && value.chars().all(|c| is_plain(c) || c == ':')
                });
            let discards_only = tokens.iter().enumerate().all(|(i, token)| {
                !token.contains('>')
                    || discards_output(token)
                    || matches!(*token, "2>" | ">") && tokens.get(i + 1) == Some(&DEV_NULL)
            });
            if !plain_assignments || !discards_only {
                return false;
            }
            let Some(at) = at else {
                return tokens.iter().all(|token| assignment(token).is_some());
            };
            let name = tokens[at];
            // `-v` makes `printf` write a variable, so its words are not only data to it, and an
            // expansion can be `-v`.
            (DATA_ONLY.contains(&name)
                || name == "rg"
                    && !tokens.iter().any(|token| {
                        let word = token.replace(['"', '\''], "");
                        token.contains('$')
                            || word.starts_with("--pre")
                            || word.starts_with("--hostname-bin")
                    }))
                && (name != "printf"
                    || !tokens.iter().any(|token| {
                        token.contains('$') || token.replace(['"', '\''], "").starts_with("-v")
                    }))
        })
}

/// The git verbs that mutate the checkout a lane must never touch when they target the main
/// worktree: switching branch, merging, committing or resetting there takes the root chat's
/// checkout and branch with it. Reads (`git -C <main> status`) and the same verbs in the lane's
/// own worktree stay allowed; only the resolved target decides.
const MAIN_WORKTREE_VERBS: &[&str] = &["switch", "checkout", "merge", "commit", "reset"];

/// The main worktree root for a lane worktree: the parent of the repository's common git dir
/// when that dir is a `.git` directory (the layout of a main checkout). `None` when that
/// resolution fails or the common dir is not named `.git`, so the caller fails open.
fn main_worktree_root(own: &Path) -> Option<PathBuf> {
    let common = normalized(&common_git_dir(own)?);
    if common.file_name() != Some(std::ffi::OsStr::new(".git")) {
        return None;
    }
    common.parent().map(Path::to_path_buf)
}

/// `path` canonicalised when it exists, itself otherwise, so a target that exists compares by
/// where it is and one that does not still compares lexically.
fn normalized(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// True when `target` is `root` or inside it, on normalised paths, and is not inside `own`: a
/// lane worktree nested under a checkout it spawned from still counts as the lane's own.
fn inside_main_not_own(target: &Path, main: &Path, own: &Path) -> bool {
    let (target, main, own) = (normalized(target), normalized(main), normalized(own));
    target.starts_with(&main) && !target.starts_with(&own)
}

/// Resolve a `cd` operand against the directory the command runs in, handling `~`, `$HOME` and
/// `.`/`..` lexically (canonicalisation of the result is [`normalized`]'s job).
fn resolve_cd(current: &Path, operand: &str) -> PathBuf {
    let operand = operand.trim_matches(['"', '\'']);
    // `~`/`$HOME` resolve against the daemon's home directory; a missing `HOME` leaves the
    // operand as written, which then fails to match any roots below and so fails open.
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~"));
    let tilde_slash = format!("{}/", "~");
    let (base, rest) = match operand
        .strip_prefix(&tilde_slash)
        .or_else(|| operand.strip_prefix("$HOME/"))
    {
        Some(rest) => (home, rest),
        None if operand == "~" || operand == "$HOME" => (home, ""),
        None => (current.to_path_buf(), operand),
    };
    let joined = if rest.is_empty() {
        base
    } else if Path::new(rest).is_absolute() {
        PathBuf::from(rest)
    } else {
        base.join(rest)
    };
    // Fold `.`/`..` lexically so a target written `main/sub/..` compares as `main`.
    let mut cleaned = PathBuf::new();
    for part in joined.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !cleaned.pop() {
                    cleaned.push("..");
                }
            }
            other => cleaned.push(other.as_os_str()),
        }
    }
    cleaned
}

/// The refusal a write lane's shell answers a git command that would mutate the main worktree.
///
/// The lane's default directory is its own worktree, so a bare `git merge` there is fine; what is
/// refused is a segment whose verb is in [`MAIN_WORKTREE_VERBS`] and whose target resolves inside
/// the main worktree: the preceding `cd <path>` segments of the same command move the starting
/// directory, and `git -C`, `--git-dir` and `--work-tree` name the repository directly (their
/// values resolve against that starting directory). A read verb, and a mutating verb in the lane's
/// own worktree, pass. When the main worktree cannot be resolved from `own` nothing is refused,
/// matching the fail-open behaviour before this guard.
pub fn shell_refuses_git_write_in_main_worktree(
    command: &str,
    own_worktree: &Path,
) -> Option<String> {
    let main = main_worktree_root(own_worktree)?;
    let mut current = normalized(own_worktree);
    for segment in command_segments(command) {
        let tokens: Vec<&str> = segment.split_whitespace().collect();
        fn clean(token: &str) -> &str {
            token.trim_matches(['"', '\''])
        }
        if tokens.first().is_some_and(|token| clean(token) == "cd")
            && let Some(operand) = tokens.get(1)
        {
            current = resolve_cd(&current, operand);
            continue;
        }
        let Some(at) = tokens
            .iter()
            .position(|token| clean(token).rsplit('/').next() == Some("git"))
        else {
            continue;
        };
        let args = &tokens[at + 1..];
        // A verb with no operand still mutates (`git switch` returns to the previous branch), so
        // an operand-less segment whose first word is a guarded verb is checked at the position
        // where the operand would sit; `first_operand_at` alone would skip it.
        let end = match first_operand_at(args) {
            Some(end) => end,
            None => match args.first().map(|word| clean(word)) {
                Some(op) if MAIN_WORKTREE_VERBS.contains(&op) => 0,
                _ => continue,
            },
        };
        let op = clean(args[end]);
        if !MAIN_WORKTREE_VERBS.contains(&op) {
            continue;
        }
        // The segment's target directory: a `-C`/`--git-dir`/`--work-tree` value when one is
        // given (a `--git-dir=<dir>` names its directory in the same word), else the directory
        // the preceding `cd`s left the shell in.
        let mut target = current.clone();
        let mut i = 0;
        while i < end {
            let word = clean(args[i]);
            if word == "-C" || word == "--git-dir" || word == "--work-tree" {
                if let Some(path) = args.get(i + 1).map(|value| clean(value)) {
                    target = if Path::new(path).is_absolute() {
                        PathBuf::from(path)
                    } else {
                        current.join(path)
                    };
                }
                i += 2;
            } else if let Some(path) = word
                .strip_prefix("--git-dir=")
                .or_else(|| word.strip_prefix("--work-tree="))
            {
                target = if Path::new(path).is_absolute() {
                    PathBuf::from(path)
                } else {
                    current.join(path)
                };
                i += 1;
            } else if let Some(path) = word.strip_prefix("-C") {
                // `-C<path>` glued to the flag; a bare `-C` was handled above.
                if !path.is_empty() && !word.starts_with("--") {
                    target = if Path::new(path).is_absolute() {
                        PathBuf::from(path)
                    } else {
                        current.join(path)
                    };
                }
                i += 1;
            } else {
                i += 1;
            }
        }
        if inside_main_not_own(&target, &main, own_worktree) {
            return Some(format!(
                "refused: git {op} in the main worktree ({}) would mutate the root checkout; \
                 run it in your lane worktree {}: {segment}",
                normalized(&main).display(),
                normalized(own_worktree).display(),
            ));
        }
    }
    None
}

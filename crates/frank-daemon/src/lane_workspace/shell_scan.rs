//! The shell command scanner behind the lane shell guard (`shell_guard`).
//!
//! Moved out of `shell_guard.rs` verbatim: one pass over the command text, commands yielded
//! per top-level segment, quoted and heredoc bodies treated as data.

use std::iter::Peekable;
use std::str::Chars;

/// The text a shell command would run, one entry per top-level command, with everything the shell
/// treats as data left out.
///
/// One pass over the command: `'...'` and `"..."` are data up to their closing quote, a backslash
/// takes the character after it as data, and a heredoc drops every line from the one after the
/// operator's line through the line that holds its delimiter. `$( ... )` and a backtick quoted
/// string hold commands of their own, so they are scanned as one. `;`, `|`, `&`, a newline, `(`,
/// `)` and a top-level backtick end a command. Quotes and separators stay in the segment text, so a
/// refusal can quote back the line it refused.
///
/// A heredoc body is data whatever its delimiter's quoting, the same rule as a quoted string. An
/// unquoted delimiter makes the shell expand a `$( ... )` in the body, so that expansion is not
/// judged here; the alternative, judging a body that expands, refuses the report prose this rule
/// exists for, which is a heredoc that quotes `$(git push)` while explaining the gate. Source:
/// a reference harness's `without_heredoc_bodies` (line 203, its tokenizer) is the heredoc removal, and
/// it reads a body only to reach its delimiter.
///
/// One exception to all the data rules above: a `$( ... )` or backtick substitution written inside
/// an array subscript `name[ ... ]` is run by bash whenever that text is evaluated as arithmetic,
/// however it was quoted (`x='a[$(cmd)]'; echo $((x))`), so its body is also returned, after the
/// other segments. The command text is read as written: a value assembled at run time is not seen.
pub(super) fn command_segments(command: &str) -> Vec<String> {
    command_segments_scoped(command).text
}

/// The command segments of one line in the order the shell starts them, each with the id of the
/// shell scope it runs in. Scope 0 is the line's own shell; a subshell `( )`, a command
/// substitution or backtick, and each component of a pipeline get a fresh scope whose parent in
/// `parents` is the scope it starts in, so a `cd` inside one cannot move a later sibling's
/// directory.
pub(super) struct ScopedSegments {
    pub(super) text: Vec<String>,
    pub(super) scope: Vec<usize>,
    pub(super) parents: Vec<usize>,
}

impl ScopedSegments {
    fn new() -> ScopedSegments {
        ScopedSegments {
            text: Vec::new(),
            scope: Vec::new(),
            parents: vec![0],
        }
    }

    fn new_scope(&mut self, parent: usize) -> usize {
        let id = self.parents.len();
        self.parents.push(parent);
        id
    }

    fn push(&mut self, text: String, scope: usize) {
        self.text.push(text);
        self.scope.push(scope);
    }
}

/// [`command_segments`] with the shell scope of each segment.
pub(super) fn command_segments_scoped(command: &str) -> ScopedSegments {
    let src: Vec<char> = command.chars().collect();
    let mut out = ScopedSegments::new();
    scan(&src, &mut out, 0);
    scan_subscripts(&src, &mut out);
    out
}

/// Pushes the commands held by each substitution inside a `name[ ... ]` of `src` into `out`,
/// whatever quoting surrounds it. A `[` with no matching `]` is not a subscript.
fn scan_subscripts(src: &[char], out: &mut ScopedSegments) {
    // The `[`s a failed scan left open, which no later scan can close either.
    let mut unmatched = vec![false; src.len()];
    let mut i = 1;
    while i < src.len() {
        if src[i] == '['
            && !unmatched[i]
            && src[..i]
                .iter()
                .rev()
                .find(|c| !matches!(c, '\'' | '"' | '\\'))
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
            && let Some((bodies, end)) = subscript_substitutions(src, i, &mut unmatched)
        {
            for body in bodies {
                // Subscript scans run after the whole line is read, so they must not inherit a
                // directory the line reached later: their parent is the line's starting state.
                let scope = out.new_scope(usize::MAX);
                scan(body, out, scope);
                scan_subscripts(body, out);
            }
            i = end;
        } else {
            i += 1;
        }
    }
}

/// The bodies of the substitutions between the `[` at `open` and its matching `]`, and the index
/// just past that `]`. `None` when no `]` matches, with each `[` still open then marked in
/// `unmatched`. A backslash hides nothing here: `\$(` in double quotes reaches the value as `$(`.
fn subscript_substitutions<'a>(
    src: &'a [char],
    open: usize,
    unmatched: &mut [bool],
) -> Option<(Vec<&'a [char]>, usize)> {
    let mut bodies = Vec::new();
    let mut opened = Vec::new();
    let mut i = open;
    while i < src.len() {
        match src[i] {
            '[' => opened.push(i),
            ']' => {
                opened.pop();
                if opened.is_empty() {
                    return Some((bodies, i + 1));
                }
            }
            '$' if src.get(i + 1) == Some(&'(') => {
                let (body, end) = substitution_body(src, i);
                bodies.push(body);
                i = end;
                continue;
            }
            // A `` \` `` pair from double quotes: the closing one is escaped like the opening one.
            '`' if src[i - 1] == '\\' => {
                let Some(length) = src[i + 1..].iter().position(|c| *c == '`') else {
                    break;
                };
                let close = i + 1 + length;
                let body = &src[i + 1..close];
                bodies.push(body.strip_suffix(&['\\']).unwrap_or(body));
                i = close;
            }
            '`' => {
                let (body, end) = backtick_body(src, i);
                bodies.push(body);
                i = end;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    for at in opened {
        unmatched[at] = true;
    }
    None
}

/// What the shell treats as blank. Rust's `char::is_whitespace` also takes CR, VT, FF and U+00A0,
/// which bash keeps inside a word, so a segment is not trimmed of them: `shell_guard` must see them.
pub(super) const BLANKS: [char; 3] = [' ', '\t', '\n'];

/// The redirect target that discards output, when it is a word of its own.
pub(super) const DEV_NULL: &str = "/dev/null";

/// A heredoc operator whose body follows: `<<TAG`, or `<<-TAG` whose body's lines may drop their
/// leading tabs before the delimiter is compared.
struct Heredoc {
    tag: String,
    strip_tabs: bool,
    /// Any of the delimiter was quoted, so bash takes the body's lines as written.
    quoted: bool,
}

/// Walks one command text and pushes the commands it holds into `out`. `scope` is the scope the
/// text starts in; the scope stack and any pipeline follow the parens and pipes of this text.
fn scan(src: &[char], out: &mut ScopedSegments, scope: usize) {
    let mut cur = String::new();
    // Offsets in `cur` just past the `&` of each `&>`.
    let mut splits: Vec<usize> = Vec::new();
    let mut heredocs: Vec<Heredoc> = Vec::new();
    let mut stack: Vec<usize> = vec![scope];
    // Whether the command being built is a component of a pipeline, so it runs in a subshell of
    // the scope on top of `stack`.
    let mut in_pipe = false;
    let mut i = 0;
    while i < src.len() {
        let c = src[i];
        match c {
            '\\' => {
                cur.push(c);
                if let Some(next) = src.get(i + 1) {
                    cur.push(*next);
                    i += 1;
                }
                i += 1;
            }
            '$' if src.get(i + 1) == Some(&'\'') => {
                let end = ansi_quoted_end(src, i + 1);
                cur.extend(src[i..end].iter());
                i = end;
            }
            '\'' => {
                let end = single_quoted_end(src, i);
                cur.extend(src[i..end].iter());
                i = end;
            }
            '"' => i = scan_double_quoted(src, i, &mut cur, out, *stack.last().unwrap_or(&scope)),
            '$' if src.get(i + 1) == Some(&'(') => {
                let (body, end) = substitution_body(src, i);
                let child = out.new_scope(*stack.last().unwrap_or(&scope));
                scan(body, out, child);
                // Keep the substitution visible in this segment: the body is judged as its own
                // segments above, but the outer words see its output spliced in, so a segment
                // that lost the `$(...)` would read as plain words it is not.
                cur.push('$');
                i = end;
            }
            '`' => {
                let (body, end) = backtick_body(src, i);
                let child = out.new_scope(*stack.last().unwrap_or(&scope));
                scan(body, out, child);
                // As `$(...)` above: the outer words see the substitution's output spliced in.
                cur.push('$');
                i = end;
            }
            '\n' if !heredocs.is_empty() => {
                close_clause(&mut cur, &mut splits, out, &stack, &mut in_pipe);
                i += 1;
                for heredoc in std::mem::take(&mut heredocs) {
                    i = heredoc_body_end(src, i, &heredoc);
                    if src.get(i) == Some(&'\n') {
                        i += 1;
                    }
                }
            }
            // All three `<` of a herestring, so that its last two are not read as a heredoc.
            '<' if let Some(end) = herestring_end(src, i) => {
                cur.extend(src[i..end].iter());
                i = end;
            }
            '<' => {
                if let Some(heredoc) = heredoc_at(src, i) {
                    cur.extend(src[i..heredoc.starts_at].iter());
                    heredocs.push(heredoc.operator);
                    i = heredoc.starts_at;
                } else {
                    cur.push(c);
                    i += 1;
                }
            }
            // The `&` of `2>&1`, `<&` or `&>` belongs to a redirect: the words after it are
            // still this command's (`git symbolic-ref HEAD 2>&1 refs/heads/x` writes).
            '&' if src.get(i + 1) == Some(&'>')
                || (cur.ends_with(['>', '<']) && !cur[..cur.len() - 1].ends_with('\\')) =>
            {
                cur.push(c);
                // bash reads `&>` as a redirect, a POSIX sh as `&` then `>`: judge both.
                if src.get(i + 1) == Some(&'>') {
                    splits.push(cur.len());
                }
                i += 1;
            }
            '|' => {
                if src.get(i + 1) == Some(&'|') {
                    close_clause(&mut cur, &mut splits, out, &stack, &mut in_pipe);
                    i += 2;
                } else {
                    // Each pipeline component is a subshell of the scope on top of the stack.
                    // `|&` is a pipe too, so its `&` is not a background operator.
                    let parent = *stack.last().unwrap_or(&scope);
                    let seg = out.new_scope(parent);
                    flush(&mut cur, &mut splits, out, seg);
                    in_pipe = true;
                    i += if src.get(i + 1) == Some(&'&') { 2 } else { 1 };
                }
            }
            '&' => {
                if src.get(i + 1) == Some(&'&') {
                    close_clause(&mut cur, &mut splits, out, &stack, &mut in_pipe);
                    i += 2;
                } else {
                    // A background command runs in a subshell of the scope on top of the stack,
                    // so a `cd` inside it cannot move a later command.
                    let parent = *stack.last().unwrap_or(&scope);
                    let seg = out.new_scope(parent);
                    in_pipe = false;
                    flush(&mut cur, &mut splits, out, seg);
                    i += 1;
                }
            }
            '(' => {
                close_clause(&mut cur, &mut splits, out, &stack, &mut in_pipe);
                let child = out.new_scope(*stack.last().unwrap_or(&scope));
                stack.push(child);
                i += 1;
            }
            ')' => {
                close_clause(&mut cur, &mut splits, out, &stack, &mut in_pipe);
                if stack.len() > 1 {
                    stack.pop();
                }
                i += 1;
            }
            ';' => {
                close_clause(&mut cur, &mut splits, out, &stack, &mut in_pipe);
                i += 1;
            }
            '\n' => {
                // A newline right after `|` continues the pipeline: the next command is still a
                // component of it.
                if in_pipe && cur.trim().is_empty() && splits.is_empty() {
                    cur.clear();
                } else {
                    close_clause(&mut cur, &mut splits, out, &stack, &mut in_pipe);
                }
                i += 1;
            }
            _ => {
                cur.push(c);
                i += 1;
            }
        }
    }
    close_clause(&mut cur, &mut splits, out, &stack, &mut in_pipe);
}

/// Ends the clause being built: a pipeline component gets a fresh subshell scope of the scope on
/// top of `stack`; any other command runs in that scope itself.
fn close_clause(
    cur: &mut String,
    splits: &mut Vec<usize>,
    out: &mut ScopedSegments,
    stack: &[usize],
    in_pipe: &mut bool,
) {
    let parent = stack.last().copied().unwrap_or(0);
    let seg = if std::mem::take(in_pipe) {
        out.new_scope(parent)
    } else {
        parent
    };
    flush(cur, splits, out, seg);
}

/// Appends the command `cur` holds to `out`, then each command that starts at one of `splits`,
/// and empties both.
fn flush(cur: &mut String, splits: &mut Vec<usize>, out: &mut ScopedSegments, scope: usize) {
    let suffixes = splits.drain(..).map(|at| &cur[at..]);
    for text in std::iter::once(cur.as_str()).chain(suffixes) {
        let text = text.trim_matches(BLANKS);
        if !text.is_empty() {
            out.push(text.to_owned(), scope);
        }
    }
    cur.clear();
}

/// Copies the `"`-quoted text starting at `open` into `cur`, scanning any command substitution in
/// it, and returns the index just past its closing quote.
fn scan_double_quoted(
    src: &[char],
    open: usize,
    cur: &mut String,
    out: &mut ScopedSegments,
    scope: usize,
) -> usize {
    cur.push('"');
    let mut i = open + 1;
    while i < src.len() {
        match src[i] {
            '"' => {
                cur.push('"');
                return i + 1;
            }
            '\\' => {
                cur.push('\\');
                if let Some(next) = src.get(i + 1) {
                    cur.push(*next);
                    i += 1;
                }
                i += 1;
            }
            '$' if src.get(i + 1) == Some(&'(') => {
                let (body, end) = substitution_body(src, i);
                let child = out.new_scope(scope);
                scan(body, out, child);
                // As `$(...)` above: the outer words see the substitution's output spliced in.
                cur.push('$');
                i = end;
            }
            '`' => {
                let (body, end) = backtick_body(src, i);
                let child = out.new_scope(scope);
                scan(body, out, child);
                // As `$(...)` above: the outer words see the substitution's output spliced in.
                cur.push('$');
                i = end;
            }
            c => {
                cur.push(c);
                i += 1;
            }
        }
    }
    src.len()
}

/// Index just past the `'` closing the quoted text at `open`.
fn single_quoted_end(src: &[char], open: usize) -> usize {
    let mut i = open + 1;
    while i < src.len() {
        if src[i] == '\'' {
            return i + 1;
        }
        i += 1;
    }
    src.len()
}

/// Index just past the `'` closing the `$'...'` text whose opening `'` is at `open`: bash takes a
/// backslash's next character as data, so `\'` does not close it.
fn ansi_quoted_end(src: &[char], open: usize) -> usize {
    let mut i = open + 1;
    while i < src.len() {
        match src[i] {
            '\\' => i += 2,
            '\'' => return i + 1,
            _ => i += 1,
        }
    }
    src.len()
}

/// Index just past the `"` closing the quoted text at `open`.
fn double_quoted_end(src: &[char], open: usize) -> usize {
    let mut i = open + 1;
    while i < src.len() {
        match src[i] {
            '\\' => i += 2,
            '"' => return i + 1,
            _ => i += 1,
        }
    }
    src.len()
}

/// The command text inside the `$(` at `at`, and the index just past its `)`.
fn substitution_body(src: &[char], at: usize) -> (&[char], usize) {
    let end = substitution_end(src, at + 1);
    let close = if end > at + 2 && src[end - 1] == ')' {
        end - 1
    } else {
        end
    };
    (&src[at + 2..close], end)
}

/// Index just past the `)` matching the `(` at `open`.
fn substitution_end(src: &[char], open: usize) -> usize {
    let mut depth = 0usize;
    let mut i = open;
    while i < src.len() {
        match src[i] {
            '\\' => i += 2,
            '\'' => i = single_quoted_end(src, i),
            '"' => i = double_quoted_end(src, i),
            '(' => {
                depth += 1;
                i += 1;
            }
            ')' => {
                depth = depth.saturating_sub(1);
                i += 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    src.len()
}

/// The command text inside the backtick at `at`, and the index just past its closing backtick.
fn backtick_body(src: &[char], at: usize) -> (&[char], usize) {
    let mut i = at + 1;
    while i < src.len() {
        match src[i] {
            '\\' => i += 2,
            '`' => return (&src[at + 1..i], i + 1),
            _ => i += 1,
        }
    }
    (&src[at + 1..], src.len())
}

/// A heredoc operator read from a command line, and the index just past its text.
struct HeredocAt {
    operator: Heredoc,
    starts_at: usize,
}

/// The index of the first character at or after `at` that bash reads: outside single quotes it
/// drops each backslash-newline before it reads a token.
fn continued(src: &[char], mut at: usize) -> usize {
    while src.get(at) == Some(&'\\') && src.get(at + 1) == Some(&'\n') {
        at += 2;
    }
    at
}

/// The index just past the `<<<` that starts at `at`, `None` when none does.
fn herestring_end(src: &[char], at: usize) -> Option<usize> {
    let second = continued(src, at + 1);
    let third = continued(src, second + 1);
    (src.get(second) == Some(&'<') && src.get(third) == Some(&'<')).then(|| third + 1)
}

/// Reads the heredoc operator whose `<<` is at `at`. `None` for a redirect such as `<<` with no
/// delimiter, and for a single `<`. A herestring is [`herestring_end`]'s, judged first. The
/// delimiter is one word, read with quote removal: `x`, `'x'`, `E'O'F` and `\x`.
fn heredoc_at(src: &[char], at: usize) -> Option<HeredocAt> {
    let second = continued(src, at + 1);
    if src.get(second) != Some(&'<') {
        return None;
    }
    let mut i = continued(src, second + 1);
    let strip_tabs = src.get(i) == Some(&'-');
    if strip_tabs {
        i = continued(src, i + 1);
    }
    while matches!(src.get(i).copied(), Some(' ' | '\t')) {
        i = continued(src, i + 1);
    }
    let mut tag = String::new();
    let mut quote = None;
    let mut quoted = false;
    while let Some(&c) = src.get(i) {
        if quote != Some('\'') && continued(src, i) != i {
            i = continued(src, i);
            continue;
        }
        match (quote, c) {
            (None, '\'' | '"') => {
                quote = Some(c);
                quoted = true;
            }
            (Some(open), _) if open == c => quote = None,
            // A backslash that ends the text has no next character.
            (None, '\\') => {
                quoted = true;
                if let Some(&next) = src.get(i + 1) {
                    tag.push(next);
                    i += 1;
                }
            }
            (Some('"'), '\\') if matches!(src.get(i + 1), Some('$' | '`' | '"' | '\\')) => {
                tag.push(src[i + 1]);
                i += 1;
            }
            (None, _)
                if c.is_whitespace()
                    || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>' | '`') =>
            {
                break;
            }
            _ => tag.push(c),
        }
        i += 1;
    }
    if tag.is_empty() {
        return None;
    }
    Some(HeredocAt {
        operator: Heredoc {
            tag,
            strip_tabs,
            quoted,
        },
        starts_at: i,
    })
}

/// Index of the newline ending the line that holds `heredoc`'s delimiter, or the end of `src` when
/// the body runs that far. `from` is the index just past the newline that ends the operator's line.
fn heredoc_body_end(src: &[char], from: usize, heredoc: &Heredoc) -> usize {
    let mut start = from;
    let mut joined = String::new();
    while start < src.len() {
        let end = src[start..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(src.len(), |at| start + at);
        // Under an unquoted delimiter bash joins a continued line to the next one before it
        // compares: an odd count of backslashes ends it, as an even one is escaped backslashes.
        let backslashes = src[start..end]
            .iter()
            .rev()
            .take_while(|c| **c == '\\')
            .count();
        if !heredoc.quoted && backslashes % 2 == 1 && end < src.len() {
            joined.extend(&src[start..end - 1]);
            start = end + 1;
            continue;
        }
        joined.extend(&src[start..end]);
        let line = joined.trim_end_matches('\r');
        let line = if heredoc.strip_tabs {
            line.trim_start_matches('\t')
        } else {
            line
        };
        if line == heredoc.tag.trim_end_matches('\r') {
            return end;
        }
        if end == src.len() {
            return end;
        }
        joined.clear();
        start = end + 1;
    }
    src.len()
}

/// `token` with bash's quote removal applied: the quote characters go, a backslash outside quotes
/// goes and the next character stays (one with no next character stays itself), inside double quotes it goes only before `$`, a backtick,
/// `"` or `\`, and inside single quotes everything stays. Tokens are split on whitespace, so a
/// quote left open runs to the end of the token.
pub(super) fn unquoted(token: &str) -> String {
    let mut word = String::with_capacity(token.len());
    let mut quote = None;
    let mut chars = token.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(open), _) if open == c => quote = None,
            (None, '\\') => word.push(chars.next().unwrap_or(c)),
            (Some('"'), '\\') => word.push(
                chars
                    .next_if(|next| matches!(next, '$' | '`' | '"' | '\\'))
                    .unwrap_or(c),
            ),
            _ => word.push(c),
        }
    }
    word
}

/// First non-option operand, skipping the value of `-C`, `-c`, `--git-dir`, `--work-tree`.
/// Shared by the read-only allowlist and the stash refusal.
pub(super) fn first_operand<'a>(args: &[&'a str]) -> Option<&'a str> {
    first_operand_at(args).map(|at| args[at].trim_matches(['"', '\'']))
}

/// The index of a substituted command name: the first token carrying a `$` marker whose
/// position is the command word, skipping leading assignment prefixes (`X=1`, whose value may
/// itself be a substitution) and the wrappers `env`, `time`, `nohup` and `command`, whose next
/// word is the command. Any later `$` token is an argument, not a command name, so only the
/// earliest command-position candidate counts. `None` when no token in command position is
/// substituted. Redirect prefixes and the wrappers' own options make the position ambiguous;
/// the earliest candidate is refused on its next word, which is the safe direction.
pub(super) fn substituted_command_at(tokens: &[&str]) -> Option<usize> {
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i].trim_matches(['"', '\'']);
        if token.contains('=') && !token.starts_with('-') {
            i += 1;
        } else if matches!(token, "env" | "time" | "nohup" | "command") {
            i += 1;
        } else if token.contains('$') || token.contains('`') {
            return Some(i);
        } else {
            return None;
        }
    }
    None
}

/// The index in `args` of the first non-option operand, skipping the value of `-C`, `-c`,
/// `--git-dir`, `--work-tree`. [`super::shell_guard::shell_refusal`] reads the words after it,
/// because a git op takes its mode there: `git remote get-url` reads and `git remote add` writes. A
/// glued `-C<path>` or a `--git-dir=<path>` carries its value in the same word, so it advances by
/// one like any option.
pub(super) fn first_operand_at(args: &[&str]) -> Option<usize> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if matches!(a, "-C" | "-c" | "--git-dir" | "--work-tree") {
            i += 2;
        } else if a.starts_with('-') {
            i += 1;
        } else {
            return Some(i);
        }
    }
    None
}

pub(super) const READ_ONLY_OPS: &[&str] = &[
    "status",
    "log",
    "show",
    "diff",
    "rev-parse",
    "ls-files",
    "ls-tree",
    "cat-file",
    "grep",
    "describe",
    "for-each-ref",
    "rev-list",
    "check-ignore",
    "merge-base",
    "cherry",
    "show-ref",
    "name-rev",
    "blame",
    "shortlog",
    "patch-id",
    "diff-tree",
    "count-objects",
];

/// Ops whose word after them names the mode, and which read only in these modes: `git remote get-url
/// origin` reads while `git remote add` writes, and `git worktree list` reads while `git worktree
/// remove` writes. A bare op, or one given only flags (`git remote -v`), lists.
const VERBED_READ_OPS: &[(&str, &[&str])] =
    &[("remote", &["get-url", "show"]), ("worktree", &["list"])];

/// The flags `git branch` reads with. A bare `git branch`, or one carrying these, lists; any other
/// word creates, copies, renames or deletes a branch, which is not a read.
const BRANCH_READ_FLAGS: &[&str] = &[
    "-a",
    "-r",
    "-v",
    "-vv",
    "--all",
    "--remotes",
    "--verbose",
    "--list",
    "--show-current",
    "--no-color",
];

/// The flags `git ls-remote` reads with, in full. `--upload-pack` (alias `--exec`) runs a
/// command, and git abbreviates long options (`--u`, `--exec=...`), so a denylist misses
/// spellings; only these exact flags, a `--sort` key, and non-flag words read.
const LS_REMOTE_READ_FLAGS: &[&str] = &[
    "--branches",
    "--no-branches",
    "-b",
    "--tags",
    "--no-tags",
    "-t",
    "--refs",
    "--no-refs",
    "--quiet",
    "--no-quiet",
    "-q",
    "--exit-code",
    "--no-exit-code",
    "--get-url",
    "--no-get-url",
    "--symref",
    "--no-symref",
    "--no-sort",
];

/// The flags `git hash-object` reads with, besides `-t<type>`. `-w` writes the object, and `--path`
/// picks the filter program the repository's config runs over the input.
const HASH_OBJECT_READ_FLAGS: &[&str] = &[
    "--",
    "-t",
    "--stdin",
    "--stdin-paths",
    "--no-filters",
    "--literally",
];

/// The flags `git archive` reads with, those that end in `=` with any value: the archive goes to
/// stdout. `-o` and `--output` write a file, and `--remote` with `--exec` runs a program.
const ARCHIVE_READ_FLAGS: &[&str] = &[
    "--",
    "-l",
    "--list",
    "-v",
    "--verbose",
    "--worktree-attributes",
    "--format",
    "--format=",
    "--prefix",
    "--prefix=",
    "--mtime",
    "--mtime=",
    "--add-file=",
    "--add-virtual-file=",
    "-0",
    "-1",
    "-2",
    "-3",
    "-4",
    "-5",
    "-6",
    "-7",
    "-8",
    "-9",
];

/// Whether every option among `args` is in `flags`.
fn only_flags(args: &[&str], flags: &[&str]) -> bool {
    args.iter()
        .map(|arg| arg.trim_matches(['"', '\'']))
        .filter(|word| word.starts_with('-'))
        .all(|word| {
            flags
                .iter()
                .any(|flag| word == *flag || flag.ends_with('=') && word.starts_with(flag))
        })
}

/// Whether a git `op` given these words after it only reads. The lists are positive: an op in
/// neither table is refused, so a git command added later is refused until it is named here.
/// The words here are the ones git gets; [`line_reads_only`] judges words written on a shell line.
pub(super) fn reads_only(op: &str, args: &[&str]) -> bool {
    if op == "ls-remote" {
        return ls_remote_reads(args);
    }
    if READ_ONLY_OPS.contains(&op) {
        let words = args.iter().map(|arg| ShellWord {
            text: (*arg).to_owned(),
            ..ShellWord::default()
        });
        return !writes_or_runs(op, words);
    }
    if let Some((_, modes)) = VERBED_READ_OPS.iter().find(|(name, _)| *name == op) {
        return match args
            .iter()
            .filter(|word| !discards_output(*word))
            .map(|word| word.trim_matches(['"', '\'']))
            .find(|word| !word.starts_with('-'))
        {
            Some(mode) => modes.contains(&mode),
            None => true,
        };
    }
    match op {
        "branch" => branch_reads(args),
        "reflog" => plain_words(args).is_some_and(|words| reflog_reads(&words)),
        "symbolic-ref" => plain_words(args).is_some_and(|words| symbolic_ref_reads(&words)),
        "config" => plain_words(args).is_some_and(|words| config_reads(&words)),
        "tag" => plain_words(args).is_some_and(|words| tag_reads(&words)),
        "hash-object" => {
            let typed = |word: &&str| matches!(*word, "-tblob" | "-ttree" | "-tcommit" | "-ttag");
            let rest: Vec<&str> = args.iter().copied().filter(|word| !typed(word)).collect();
            only_flags(&rest, HASH_OBJECT_READ_FLAGS)
        }
        "merge-tree" => {
            args.iter()
                .any(|arg| arg.trim_matches(['"', '\'']) == "--write-tree")
                && only_flags(args, &["--write-tree"])
        }
        "archive" => only_flags(args, ARCHIVE_READ_FLAGS),
        _ => false,
    }
}

/// [`reads_only`] for a git op on a shell line: `text` is what the line says after the op.
/// `left` is what remains of the command's [`MAX_WRITTEN`]. `None` says that the line as written
/// reads, but holds too much that bash can rewrite to judge.
pub(super) fn line_reads_only(op: &str, text: &str, left: &mut usize) -> Option<bool> {
    if written_reads(op, text) {
        spliced_reads_only(op, text, left)
    } else {
        Some(false)
    }
}

/// [`reads_only`] for `text` as it stands. The ops whose options are judged word by word get the
/// words bash makes of it, the others its words split on blanks.
fn written_reads(op: &str, text: &str) -> bool {
    if READ_ONLY_OPS.contains(&op) {
        !writes_or_runs(op, shell_words(text))
    } else if matches!(op, "hash-object" | "archive") {
        let words: Vec<String> = shell_words(text)
            .into_iter()
            .map(|word| word.text)
            .collect();
        reads_only(op, &words.iter().map(String::as_str).collect::<Vec<_>>())
    } else {
        reads_only(op, &text.split_whitespace().collect::<Vec<_>>())
    }
}

/// The most readings [`spliced_reads_only`] judges: each parameter default doubles them.
const MAX_READINGS: usize = 256;

/// The most bytes [`spliced_reads_only`] reads and writes over one command: each git op reads the
/// rest of its line, and brace lists side by side in a word multiply its length.
pub(super) const MAX_WRITTEN: usize = 1 << 19;

/// Whether `op` still only reads with each parameter default and brace list of `text` written out,
/// which is how bash can put an option together after the line is read: `${e:---output=x}` and
/// `{x,--output=y}`. A default is read both as its word and as nothing. A brace list becomes all
/// its words in one reading, as bash passes them one after another. `None` past [`MAX_READINGS`]
/// or [`MAX_WRITTEN`].
fn spliced_reads_only(op: &str, text: &str, left: &mut usize) -> Option<bool> {
    // Both a default and a brace list need one.
    if !text.contains('{') {
        return Some(true);
    }
    *left = left.checked_sub(text.len())?;
    let (rewrites, defaults) = rewrites(text);
    if rewrites
        .iter()
        .all(|(_, rewrite)| matches!(rewrite, Rewrite::WordEnd))
    {
        // The caller judged the line as written.
        return Some(true);
    }
    if defaults > MAX_READINGS.ilog2() {
        return None;
    }
    for taken in 0..1usize << defaults {
        let line = written_out(text, &rewrites, taken, left)?;
        if !written_reads(op, &line) {
            return Some(false);
        }
    }
    Some(true)
}

/// What bash can do at one byte of a line.
enum Rewrite {
    /// The `$` of a `${name:-word}`: `word` and `after` are where its word starts and where the
    /// text past its `}` does, and `bit` says which default of the line it is.
    Default {
        word: usize,
        after: usize,
        bit: u32,
    },
    /// The `}` of such a default.
    DefaultEnd,
    /// The `{`, a comma and the `}` of a brace list.
    ListStart,
    ListNext,
    ListEnd,
    /// A blank that ends a word.
    WordEnd,
}

/// A `{` or `${` that [`rewrites`] has not seen closed.
enum Open {
    List {
        at: usize,
        commas: Vec<usize>,
        /// A `${...}` in it holds an unquoted blank, and it is then not read as a list.
        blank: bool,
    },
    Param {
        at: usize,
        /// It holds an unquoted blank.
        blank: bool,
        /// Whether the `${` stands in double quotes.
        double: bool,
    },
}

/// Every place where bash can rewrite `text`, by position, and the number of defaults among them:
/// each `${name:-word}` (also `=` and `+`, with or without the colon) outside single quotes, each
/// brace list `{a,b}` outside all quotes, and the blanks between words. One pass matches all the
/// braces. Every position is that of an ASCII character.
fn rewrites(text: &str) -> (Vec<(usize, Rewrite)>, u32) {
    let bytes = text.as_bytes();
    let (mut found, mut defaults) = (Vec::new(), 0);
    // A list never stands directly inside a `${...}`, where a `{` is only a character.
    let mut open: Vec<Open> = Vec::new();
    let (mut at, mut double) = (0, false);
    while at < bytes.len() {
        match (bytes[at], bytes.get(at + 1)) {
            (b'\\', _) | (b'$', Some(b'$')) => at += 1,
            (b'"', _) => double = !double,
            (b'\'', _) if !double => at = quote_end(bytes, at, false),
            (b'$', Some(b'\'')) if !double => at = quote_end(bytes, at + 1, true),
            (b'$', Some(b'{')) => {
                open.push(Open::Param {
                    at,
                    blank: false,
                    double,
                });
                double = false;
                at += 1;
            }
            _ if double => {}
            (b'{', _) if !matches!(open.last(), Some(Open::Param { .. })) => {
                open.push(Open::List {
                    at,
                    commas: Vec::new(),
                    blank: false,
                });
            }
            (b',', _) => {
                if let Some(Open::List { commas, .. }) = open.last_mut() {
                    commas.push(at);
                }
            }
            (b'}', _) => match open.pop() {
                Some(Open::List {
                    at: start,
                    commas,
                    blank: false,
                }) if !commas.is_empty() => {
                    found.push((start, Rewrite::ListStart));
                    found.extend(commas.into_iter().map(|comma| (comma, Rewrite::ListNext)));
                    found.push((at, Rewrite::ListEnd));
                }
                Some(Open::Param {
                    at: start,
                    blank: held,
                    double: outer,
                    ..
                }) => {
                    double = outer;
                    if held
                        && let Some(Open::List { blank, .. } | Open::Param { blank, .. }) =
                            open.last_mut()
                    {
                        *blank = true;
                    }
                    if let Some(word) = default_word(&text[start + 2..at]) {
                        found.push((
                            start,
                            Rewrite::Default {
                                word: at - word.len(),
                                after: at + 1,
                                bit: defaults,
                            },
                        ));
                        found.push((at, Rewrite::DefaultEnd));
                        defaults += 1;
                    }
                }
                _ => {}
            },
            (b' ' | b'\t' | b'\n', _) => {
                if let Some(Open::Param { blank, .. }) = open.last_mut() {
                    *blank = true;
                } else {
                    // A blank ends the word, and so every list open in it.
                    open.clear();
                    found.push((at, Rewrite::WordEnd));
                }
            }
            _ => {}
        }
        at += 1;
    }
    found.sort_unstable_by_key(|(at, _)| *at);
    (found, defaults)
}

/// `text` as bash can rewrite it, with the defaults whose bit is set in `taken` written as their
/// words and the others as nothing, and each word holding brace lists as every word it stands for.
/// `None` once more than `left` bytes would be written.
fn written_out(
    text: &str,
    rewrites: &[(usize, Rewrite)],
    taken: usize,
    left: &mut usize,
) -> Option<String> {
    let mut line = String::new();
    // The words that the current word of `text`, or the alternative of it now read, stands for.
    let mut words = vec![String::new()];
    // For each open list, the words as they stood at its `{`, and those of its alternatives read.
    let mut lists: Vec<(Vec<String>, Vec<String>)> = Vec::new();
    let mut spend = |bytes: usize| -> Option<()> {
        *left = left.checked_sub(bytes)?;
        Some(())
    };
    // A word costs its own allocation besides its bytes, so a line of empty alternatives ends too.
    let cost = |words: &[String]| {
        words
            .iter()
            .map(|word| word.len() + size_of::<String>())
            .sum::<usize>()
    };
    let mut from = 0;
    let end = (text.len(), Rewrite::WordEnd);
    for (at, rewrite) in rewrites.iter().chain([&end]) {
        let at = *at;
        // Inside a default that is read as nothing.
        if at < from {
            continue;
        }
        let literal = &text[from..at];
        if !literal.is_empty() {
            spend(words.len() * literal.len())?;
            for word in &mut words {
                word.push_str(literal);
            }
        }
        from = at + 1;
        match *rewrite {
            Rewrite::Default { word, after, bit } => {
                from = if taken >> bit & 1 == 1 { word } else { after };
            }
            Rewrite::DefaultEnd => {}
            Rewrite::ListStart => {
                spend(size_of::<String>())?;
                lists.push((
                    std::mem::replace(&mut words, vec![String::new()]),
                    Vec::new(),
                ));
            }
            Rewrite::ListNext => {
                if let Some((_, done)) = lists.last_mut() {
                    spend(cost(&words))?;
                    done.append(&mut words);
                    words.push(String::new());
                }
            }
            Rewrite::ListEnd => {
                if let Some((before, mut done)) = lists.pop() {
                    spend(cost(&words))?;
                    done.append(&mut words);
                    // Bash puts each word before the list in front of every alternative in turn:
                    // `{a,b}{c,d}` is `ac ad bc bd`.
                    words = if matches!(&before[..], [only] if only.is_empty()) {
                        done
                    } else {
                        let prefixes: usize = before.iter().map(String::len).sum();
                        spend(before.len() * cost(&done) + done.len() * prefixes)?;
                        before
                            .iter()
                            .flat_map(|head| {
                                done.iter().map(move |tail| [head.as_str(), tail].concat())
                            })
                            .collect()
                    };
                }
            }
            Rewrite::WordEnd => {
                spend(words.iter().map(|word| word.len() + 1).sum())?;
                for word in &words {
                    line.push_str(word);
                    line.push(' ');
                }
                words.truncate(1);
                words[0].clear();
            }
        }
    }
    Some(line)
}

/// The index of the quote closing the one at `open`, or the end of `bytes`. `escapes` is for
/// `$'...'`, where a backslash hides a quote.
fn quote_end(bytes: &[u8], open: usize, escapes: bool) -> usize {
    let quote = bytes[open];
    let mut at = open + 1;
    while at < bytes.len() && bytes[at] != quote {
        at += if escapes && bytes[at] == b'\\' { 2 } else { 1 };
    }
    at.min(bytes.len())
}

/// The word of `inner`, the inside of a `${...}`, when its operator puts that word on the line:
/// `-`, `=` or `+`, with or without a `:`.
fn default_word(inner: &str) -> Option<&str> {
    let named = |c: char| c.is_ascii_alphanumeric() || c == '_';
    // `${!name}` and `${#name}`; alone, `!` and `#` are parameters of their own.
    let name = inner
        .strip_prefix(['!', '#'])
        .filter(|rest| rest.starts_with(named))
        .unwrap_or(inner);
    let mut rest = name.trim_start_matches(named);
    if rest.len() == name.len() {
        rest = name.strip_prefix(|c| "@*#?-$!".contains(c))?;
    }
    if rest.starts_with('[') {
        rest = &rest[rest.find(']')? + 1..];
    }
    rest.strip_prefix(':')
        .unwrap_or(rest)
        .strip_prefix(['-', '=', '+'])
}

/// A redirect word that only discards output or joins two output streams.
pub(super) fn discards_output(word: &str) -> bool {
    matches!(
        word,
        "2>/dev/null" | ">/dev/null" | "1>/dev/null" | "&>/dev/null" | "2>&1" | "1>&2" | ">&2"
    )
}

/// The words git would get from `args`, trimmed of quotes and without the output-discarding
/// redirects. `None` when a word is not what git gets: an expansion (`$`, backtick, brace), a
/// backslash, a comment, a word holding any redirect character that is not an output discard (the
/// shell removes it, so a value flag would swallow a word git never gets), or a quote left open
/// because the quoted text holds whitespace, whose pieces would read as flags of their own.
pub(super) fn plain_words<'a>(args: &[&'a str]) -> Option<Vec<&'a str>> {
    let mut words = Vec::with_capacity(args.len());
    let mut rest = args.iter().copied().peekable();
    while let Some(raw) = rest.next() {
        if discards_output(raw)
            || (matches!(raw, ">" | "1>" | "2>") && rest.next_if_eq(&DEV_NULL).is_some())
        {
            continue;
        }
        let open_quote = raw.chars().fold(None, |open, c| match (open, c) {
            (None, '"' | '\'') => Some(c),
            (Some(quote), _) if quote == c => None,
            _ => open,
        });
        if open_quote.is_some()
            || raw.starts_with('#')
            || raw.contains(['<', '>'])
            || raw.contains(['$', '`', '\\'])
            || (raw.contains('{') && (raw.contains(',') || raw.contains("..")))
        {
            return None;
        }
        words.push(raw.trim_matches(['"', '\'']));
    }
    Some(words)
}

/// Whether `word` is the long option `long` or an abbreviation of it, with or without `=value`.
fn spells(word: &str, long: &str) -> bool {
    let name = word.split_once('=').map_or(word, |(name, _)| name);
    name.len() > 2 && long.starts_with(name)
}

/// Whether a [`READ_ONLY_OPS`] op is given an option that writes a file or runs a program named
/// on the line: `--output`, which `diff`, `log`, `show`, `rev-list`, `blame` and `shortlog` take,
/// and `grep`'s `-O<pager>` and `--open-files-in-pager`. The `-O` of `diff` and `log` names an
/// order file, which is only read.
///
/// `words` are the ones after the op. A word is skipped, or a `--` ends the options,
/// only where git certainly reads it that way: an option can take `--`, or a word that looks like
/// an option, as its value, so `free` says that no earlier option can be waiting for this word.
pub(super) fn writes_or_runs(op: &str, words: impl IntoIterator<Item = ShellWord>) -> bool {
    let grep = op == "grep";
    // `blame` parses its words twice, so no position in them is certain.
    let certain = op != "blame";
    let (mut free, mut value) = (certain, false);
    for word in words {
        if std::mem::take(&mut value) && !word.loose {
            free = true;
            continue;
        }
        let flag = word.text.as_str();
        if free && !word.expands && flag == "--" {
            return false;
        }
        if spells(flag, "--output")
            || grep && (spells(flag, "--open-files-in-pager") || opens_pager(flag))
        {
            return true;
        }
        value = free && !word.expands && takes_next_word(grep, flag);
        free = certain
            && !word.expands
            && (!flag.starts_with('-')
                || flag.starts_with("--") && flag.contains('=')
                || takes_no_value(grep, flag));
    }
    false
}

/// Whether a `git grep` word is a short-flag cluster holding `-O` (`-O<pager>`, `-nO`). The flags
/// `e`, `f`, `m`, `A`, `B` and `C` take the rest of the word as their value.
fn opens_pager(word: &str) -> bool {
    word.strip_prefix('-')
        .filter(|flags| !flags.starts_with('-'))
        .is_some_and(|flags| {
            flags
                .chars()
                .take_while(|c| !"efmABC".contains(*c))
                .any(|c| c == 'O')
        })
}

/// Whether `flag` takes the next word as its value, whatever that word looks like: `grep`'s `-e`
/// and `-f`, alone or last in a cluster, and the `-S`, `-G` and `--grep` of the history ops.
fn takes_next_word(grep: bool, flag: &str) -> bool {
    if !grep {
        return matches!(flag, "-S" | "-G" | "--grep");
    }
    flag.strip_prefix('-')
        .filter(|flags| !flags.starts_with('-'))
        .is_some_and(|flags| {
            flags
                .find(|c| "efmABCO".contains(c))
                .is_some_and(|at| at + 1 == flags.len() && flags.ends_with(['e', 'f']))
        })
}

/// The long flags of `git grep` that take no separate value.
const GREP_FLAGS: &[&str] = &[
    "--all-match",
    "--basic-regexp",
    "--break",
    "--cached",
    "--color",
    "--column",
    "--count",
    "--extended-regexp",
    "--files-with-matches",
    "--files-without-match",
    "--fixed-strings",
    "--full-name",
    "--function-context",
    "--heading",
    "--ignore-case",
    "--invert-match",
    "--line-number",
    "--name-only",
    "--no-color",
    "--no-index",
    "--only-matching",
    "--perl-regexp",
    "--quiet",
    "--recurse-submodules",
    "--show-function",
    "--text",
    "--untracked",
    "--word-regexp",
];

/// The flags of `diff`, `log` and their kin that take no separate value.
const HISTORY_FLAGS: &[&str] = &[
    "-p",
    "-s",
    "-w",
    "--all",
    "--cached",
    "--check",
    "--count",
    "--exit-code",
    "--first-parent",
    "--follow",
    "--full-history",
    "--graph",
    "--left-right",
    "--merges",
    "--name-only",
    "--name-status",
    "--no-color",
    "--no-ext-diff",
    "--no-index",
    "--no-merges",
    "--no-patch",
    "--no-renames",
    "--numstat",
    "--oneline",
    "--patch",
    "--porcelain",
    "--quiet",
    "--raw",
    "--reverse",
    "--shortstat",
    "--staged",
    "--stat",
    "--summary",
    "--topo-order",
];

/// Whether `flag` certainly takes no separate value, so the word after it is read for itself.
fn takes_no_value(grep: bool, flag: &str) -> bool {
    if !grep {
        return HISTORY_FLAGS.contains(&flag);
    }
    GREP_FLAGS.contains(&flag)
        || flag.strip_prefix('-').is_some_and(|flags| {
            let plain = |c: char| c.is_ascii_digit() || "vIiwaEGFPnhHlLzocpWqr".contains(c);
            match flags.find(|c| !plain(c)) {
                None => !flags.is_empty(),
                // A flag that takes a value has it glued here, as in `-A3`.
                Some(at) => {
                    flags[at..].starts_with(|c| "efmABC".contains(c)) && at + 1 < flags.len()
                }
            }
        })
}

/// A word as bash hands it on, as far as the line shows it.
#[derive(Default)]
pub(super) struct ShellWord {
    /// The word after quote removal, with each expansion left out.
    pub(super) text: String,
    /// It holds an expansion, so `text` is not all of it.
    pub(super) expands: bool,
    /// It may become no word or several: an unquoted expansion, glob or brace, or `"$@"`.
    pub(super) loose: bool,
}

/// The words bash makes of `text`, the rest of one command: quotes, backslashes, continued lines
/// and `$'...'` escapes are applied, and redirects and comments are not words.
pub(super) fn shell_words(text: &str) -> Vec<ShellWord> {
    let mut words = Vec::new();
    let mut word = ShellWord::default();
    // Whether a word is being built, and whether it names a redirect target.
    let (mut started, mut target) = (false, false);
    let mut chars = text.chars().peekable();
    loop {
        let next = chars.next();
        let redirect =
            matches!(next, Some('<' | '>')) || next == Some('&') && chars.peek() == Some(&'>');
        if redirect || matches!(next, None | Some(' ' | '\t' | '\n')) {
            // The digits of `2>` name a stream and are no word.
            let stream = redirect && !word.expands && word.text.chars().all(|c| c.is_ascii_digit());
            let done = std::mem::take(&mut word);
            if std::mem::take(&mut started) && !std::mem::take(&mut target) && !stream {
                words.push(done);
            }
        }
        let Some(c) = next else {
            break;
        };
        if redirect {
            while chars
                .next_if(|c| matches!(c, '<' | '>' | '&' | '|'))
                .is_some()
            {}
            target = true;
            continue;
        }
        match c {
            ' ' | '\t' | '\n' => continue,
            '#' if !started => {
                while chars.next_if(|&c| c != '\n').is_some() {}
                continue;
            }
            '\\' => match chars.next() {
                Some('\n') => continue,
                Some(escaped) => word.text.push(escaped),
                None => word.text.push('\\'),
            },
            '\'' => word.text.extend(chars.by_ref().take_while(|&c| c != '\'')),
            '"' => double_quoted_word(&mut chars, &mut word),
            '$' if chars.next_if_eq(&'\'').is_some() => ansi_quoted_word(&mut chars, &mut word),
            '$' if chars.next_if_eq(&'"').is_some() => double_quoted_word(&mut chars, &mut word),
            '$' => {
                expansion(&mut chars, &mut word);
                word.loose = true;
            }
            '*' | '?' | '[' | '{' => {
                word.expands = true;
                word.loose = true;
                word.text.push(c);
            }
            _ => word.text.push(c),
        }
        started = true;
    }
    words
}

/// Reads the double-quoted text whose `"` was just taken into `word`.
fn double_quoted_word(chars: &mut Peekable<Chars>, word: &mut ShellWord) {
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => match chars.next_if(|c| matches!(c, '$' | '`' | '"' | '\\' | '\n')) {
                Some('\n') => {}
                escaped => word.text.push(escaped.unwrap_or(c)),
            },
            // A `$` that ends the quoted text is a `$`, as in the pattern `"x$"`.
            '$' if chars.peek() != Some(&'"') => {
                // `"$@"` and `"${a[@]}"` are as many words as there are values.
                word.loose |= chars.peek() == Some(&'@')
                    || chars.peek() == Some(&'{')
                        && chars.clone().take_while(|&c| c != '}').any(|c| c == '@');
                expansion(chars, word);
            }
            _ => word.text.push(c),
        }
    }
}

/// Takes the parameter after a `$`, so that its characters are not read as the word's: `$$`,
/// `$name`, `${...}`. A `$` with none after it is also what [`scan`] leaves for a `$(...)`.
fn expansion(chars: &mut Peekable<Chars>, word: &mut ShellWord) {
    word.expands = true;
    if chars
        .next_if(|&c| c.is_ascii_digit() || "?#$!@*-".contains(c))
        .is_some()
    {
        return;
    }
    if chars.next_if_eq(&'{').is_some() {
        while chars.next().is_some_and(|c| c != '}') {}
        return;
    }
    while chars
        .next_if(|&c| c.is_ascii_alphanumeric() || c == '_')
        .is_some()
    {}
}

/// Reads the `$'...'` text whose quote was just taken into `word`, decoding its escapes. bash
/// drops everything after a NUL.
fn ansi_quoted_word(chars: &mut Peekable<Chars>, word: &mut ShellWord) {
    let mut ended = false;
    while let Some(c) = chars.next() {
        let c = match c {
            '\'' => break,
            '\\' => ansi_escape(chars),
            _ => c,
        };
        ended |= c == '\0';
        if !ended {
            word.text.push(c);
        }
    }
}

/// The character of the `$'...'` escape whose backslash was just taken. An escape bash keeps as
/// written stands for its backslash alone.
fn ansi_escape(chars: &mut Peekable<Chars>) -> char {
    let Some(&c) = chars.peek() else {
        return '\\';
    };
    let (radix, length) = match c {
        '0'..='7' => (8, 3),
        'x' => (16, 2),
        'u' => (16, 4),
        'U' => (16, 8),
        _ => {
            let decoded = match c {
                'a' => '\x07',
                'b' => '\x08',
                'e' | 'E' => '\x1b',
                'f' => '\x0c',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'v' => '\x0b',
                '\\' | '\'' | '"' | '?' => c,
                'c' => {
                    chars.next();
                    return chars.next().map_or('\\', |c| char::from(c as u8 & 0x1f));
                }
                _ => return '\\',
            };
            chars.next();
            return decoded;
        }
    };
    if radix == 16 {
        chars.next();
    }
    let mut value = 0;
    for _ in 0..length {
        let Some(digit) = chars.peek().and_then(|c| c.to_digit(radix)) else {
            break;
        };
        value = value * radix + digit;
        chars.next();
    }
    char::from_u32(value).unwrap_or('\\')
}

/// `git reflog` reads when bare, `show` or `exists`; `expire`, `delete` and `drop` write. No
/// spelling of `--output`, which writes a file, is allowed.
fn reflog_reads(words: &[&str]) -> bool {
    let writes_file = words.iter().any(|word| {
        let name = word.split_once('=').map_or(*word, |(name, _)| name);
        name.starts_with('-') && name.contains(['"', '\'']) || spells(word, "--output")
    });
    let mode = words.iter().find(|word| !word.starts_with('-'));
    !writes_file && matches!(mode, None | Some(&("show" | "exists")))
}

/// `git symbolic-ref` reads when given one name; a second name, `-d` or `-m` writes.
fn symbolic_ref_reads(words: &[&str]) -> bool {
    let mut names = 0;
    for word in words {
        if word.starts_with('-') {
            if !matches!(
                *word,
                "--short" | "-q" | "--quiet" | "--recurse" | "--no-recurse"
            ) {
                return false;
            }
        } else if word.contains(GLOB_CHARS) {
            return false;
        } else {
            names += 1;
        }
    }
    names == 1
}

/// `git config` reads only with an explicit read action. The action must come before the first
/// non-dash word: git stops reading options there, so `git config a.b --list` writes `--list`.
fn config_reads(words: &[&str]) -> bool {
    let mut action = false;
    let mut operand = false;
    for word in words {
        match *word {
            "--get" | "--get-all" | "--get-regexp" | "--get-urlmatch" | "--list" | "-l" => {
                action |= !operand;
            }
            "--global" | "--system" | "--local" | "--worktree" | "--show-origin"
            | "--show-scope" | "--null" | "-z" | "--name-only" | "--includes" | "--no-includes"
            | "--bool" | "--int" | "--bool-or-int" | "--path" => {}
            flag if flag.starts_with("--type=") => {}
            flag if flag.starts_with('-') => return false,
            _ => operand = true,
        }
    }
    action
}

/// `git tag` reads only in list mode, where the non-dash words are patterns.
fn tag_reads(words: &[&str]) -> bool {
    let mut lists = false;
    for word in words {
        match *word {
            "-l" | "--list" => lists = true,
            "-i" | "--ignore-case" => {}
            flag if flag.starts_with("--sort=") || flag.starts_with("--format=") => {}
            flag if flag
                .strip_prefix("-n")
                .is_some_and(|count| count.chars().all(|c| c.is_ascii_digit())) => {}
            flag if flag.starts_with('-') => return false,
            _ => {}
        }
    }
    lists
}

/// The `git branch` flags that read with at most one value, as `=value` or the next word.
const BRANCH_VALUE_FLAGS: &[&str] = &[
    "--contains",
    "--no-contains",
    "--merged",
    "--no-merged",
    "--points-at",
    "--format",
    "--sort",
];

/// The characters the shell may expand into other words.
const GLOB_CHARS: [char; 3] = ['*', '?', '['];

/// A double-quoted parameter, `"$name"`: one word bash hands on, whatever value it holds.
fn quoted_parameter(word: &str) -> bool {
    word.strip_prefix("\"$")
        .and_then(|rest| rest.strip_suffix('"'))
        .is_some_and(|name| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// Whether a `git branch` argument list only lists branches. A pattern after `--list`
/// (`git branch --list 'feat/*'`) lists them too, and a flag after `--list` does not undo it.
/// A [`BRANCH_VALUE_FLAGS`] flag takes its own value and permits no other word: `--format` and
/// `--sort` do not list, so `git branch --format=x name` creates `name`. Without `=value` it is
/// refused when the next word starts with `-`: git takes that word as the value, so
/// `git branch --format --list name` creates `name`.
fn branch_reads(args: &[&str]) -> bool {
    // The word after `--contains` is the commit git reads, even when it starts with `-`. A quoted
    // parameter is one such word whatever it holds, so it stands here for a plain commit name.
    let judged: Vec<&str> = args
        .iter()
        .enumerate()
        .map(|(at, &arg)| {
            if at > 0 && args[at - 1] == "--contains" && quoted_parameter(arg) {
                "commit"
            } else {
                arg
            }
        })
        .collect();
    let Some(words) = plain_words(&judged) else {
        return false;
    };
    let mut lists = false;
    let mut words = words.into_iter().peekable();
    while let Some(word) = words.next() {
        if word.starts_with('-') {
            let (name, glued) = match word.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (word, None),
            };
            if BRANCH_VALUE_FLAGS.contains(&name) {
                if glued.is_none() && words.peek().is_some_and(|next| next.starts_with('-')) {
                    return false;
                }
                let value = glued.or_else(|| words.next());
                if value.is_some_and(|value| value.contains(GLOB_CHARS)) {
                    return false;
                }
            } else if !BRANCH_READ_FLAGS.contains(&word) {
                return false;
            }
            if word == "--list" {
                lists = true;
            }
        } else if !lists {
            return false;
        }
    }
    true
}

/// Whether a `git ls-remote` argument list only reads: every dash-word is in
/// [`LS_REMOTE_READ_FLAGS`], is `--sort`/`--sort=<key>` (its separate-word key is skipped as a
/// value), or is a combined `-q`/`-t`/`-b` short flag; non-flag words are the repository and
/// ref patterns, which only filter what is listed. No word may carry the `$` marker [`scan`]
/// leaves for a `$(...)`/backtick substitution: spliced output is not the word on the line, so
/// e.g. `--sort=$(printf "%s" " --upload-pack=touch")` must not read as a plain sort key.
fn ls_remote_reads(args: &[&str]) -> bool {
    let mut words = args.iter().map(|word| word.trim_matches(['"', '\'']));
    while let Some(raw) = words.next() {
        if raw.contains('$') || raw.contains('`') {
            return false;
        }
        // The shell removes a backslash before the next character, so `\--upload-pack=touch`
        // reaches git as `--upload-pack=touch`; judge the effective word, not the raw one.
        let effective = raw.replace('\\', "");
        let word = effective.as_str();
        if word == "--sort" {
            match words.next() {
                Some(key) if !key.contains('$') && !key.contains('`') => continue,
                _ => return false,
            }
        }
        let short = word.strip_prefix('-').filter(|rest| !rest.starts_with('-'));
        let allowed = LS_REMOTE_READ_FLAGS.contains(&word)
            || word.starts_with("--sort=")
            || short.is_some_and(|rest| {
                !rest.is_empty() && rest.chars().all(|c| matches!(c, 'q' | 't' | 'b'))
            });
        if !allowed && word.starts_with('-') {
            return false;
        }
    }
    true
}

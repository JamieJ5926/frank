use super::*;
use std::borrow::Cow;
mod ansi;
mod unmask;
use ansi::code_text;
pub(super) use unmask::runs_text;

/// Words a shell reads as the start of a compound command, not as a word of a simple command.
const RESERVED: [&str; 10] = [
    "{", "!", "if", "then", "else", "elif", "do", "while", "until", "time",
];

/// What ends a simple command: `;` or a newline, `&&`, `||`, `|`, `&`, or a parenthesis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    Seq,
    And,
    Or,
    Pipe,
    Bg,
    Paren,
}

/// Stands in for text this scanner cannot know (unset name, `$1`, `$?`, a substitution); a NUL cannot be in an argument.
pub(super) const UNKNOWN: char = '\0';

/// Replaces each character of data in the text a regex is matched against.
pub(super) const MASKED: char = '_';
/// How deep substitutions nest before text is called unreadable, so nesting without end cannot overflow the stack.
const MAX_NESTING: usize = 32;

pub(super) fn unknown(word: &str) -> bool {
    word.contains(UNKNOWN)
}

pub(super) struct Simple {
    pub(super) words: Vec<String>,
    /// The expansion of each word, in step with `words`.
    pub(super) expansions: Vec<Expansion>,
    pub(super) end: End,
    /// Negated by `!`, so its exit status is inverted and a `cd` in it is not trusted to have run.
    pub(super) negated: bool,
    /// Began with `NAME=value` words, which can change what `cd` reads (HOME, CDPATH).
    pub(super) assigned: bool,
    /// Read from a `NAME=value` value: kept for pattern rules, but stored rather than run.
    pub(super) stored: bool,
    /// Names its leading `NAME=value` words set; assignments alone are kept with `:` as program.
    pub(super) sets: Vec<String>,
    /// Command substitutions in its words and live heredoc bodies; each runs before the command.
    pub(super) subs: Vec<Vec<Simple>>,
    /// Output redirection targets as written; `None` when a target's value is not literal.
    pub(super) writes: Vec<Option<String>>,
    /// Nonzero ids of the groups this begins (nested opens before any simple), 0-padded: a walk back stops at its target.
    pub(super) group_starts: [u16; 3],
    /// Nonzero id of the group this ends, 0 when none.
    pub(super) group_close: u16,
    /// Stdout redirected away, so these words are not fed to a following pipe.
    pub(super) stdout_off: bool,
}

/// A bash command as the scanner read it.
pub(super) struct Parsed {
    pub(super) simples: Vec<Simple>,
    /// Quoted strings/heredoc bodies: data passed on (substitutions inside run).
    pub(super) data: Vec<Range<usize>>,
    /// Every heredoc body, whatever its delimiter. The data in one is a document, so it stays masked
    /// even inside one of [`Parsed::run_values`].
    pub(super) bodies: Vec<Range<usize>>,
    /// Each command substitution. Data in one nested in a value is an argument of a command there, not
    /// stored text, so it stays masked.
    pub(super) substitutions: Vec<Range<usize>>,
    /// The `NAME=value` words whose quoted text a program the command runs can receive. Deny patterns
    /// match their data as written; every other rule sees it as data.
    pub(super) run_values: Vec<Range<usize>>,
    /// The value of each of those words that is an argument of `export`, `env` and the like. Unlike a
    /// leading value it has no stored simples, so deny literals read it on its own.
    pub(super) handed: Vec<String>,
    /// Unquoted arithmetic (`$((...))`, `((...))`) and `[[ ]]` comparisons: no program, no write.
    pub(super) inert: Vec<Range<usize>>,
    /// Whether any simple hands text to a shell/`eval`; such data may be code.
    pub(super) runs_text: bool,
    /// Names assigned/exported/unset/read, see [`command_value`].
    pub(super) touched: BTreeSet<String>,
    /// Functions the command defines whose body may change the directory.
    pub(super) movers: BTreeSet<String>,
}

/// The command split into simples, with substitutions and data ranges; `None` on an unclosed
/// quote/substitution or nesting deeper than [`MAX_NESTING`].
pub(super) fn parse_commands(
    text: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
    wrappers: &[String],
) -> Option<Parsed> {
    // Names a loop body sets are read first, then the words are read knowing them all.
    let mut seed = BTreeSet::new();
    if lookup("IFS").is_some() {
        seed.insert(EVERY_NAME.to_owned());
    }
    // Only a subscript can make arithmetic run code, so a command that can spell one has no numbers;
    // sqlite3 runs a dot command that can write a file, so a command naming it beside one has no numbers.
    let sqlite = unmask::sqlite_dot_command(text);
    let mut reads = Reads {
        numbers: unmask::no_code_forms(text) && !sqlite,
        date: false,
        loose_values: !sqlite,
    };
    let first = read_commands(text, lookup, wrappers, seed, 0, reads)?;
    reads.date = unmask::real_date(&first, text);
    read_commands(text, lookup, wrappers, first.touched, 0, reads)
}

/// What a read of a command may assume about it.
#[derive(Clone, Copy)]
struct Reads {
    /// Whether arithmetic may count as a number, see [`parse_commands`].
    numbers: bool,
    /// Whether `date` in this command is the real program.
    date: bool,
    /// Whether a NAME=value's value may hold what does not parse as a command.
    loose_values: bool,
}

/// One read of `text`, which starts knowing the names in `touched`.
fn read_commands(
    text: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
    wrappers: &[String],
    touched: BTreeSet<String>,
    depth: usize,
    reads: Reads,
) -> Option<Parsed> {
    let mut splitter = Splitter {
        chars: text.chars().collect(),
        pos: 0,
        lookup,
        wrappers,
        frame: Frame::default(),
        data: Vec::new(),
        bodies: Vec::new(),
        substitutions: Vec::new(),
        depth,
        malformed: false,
        touched,
        conditional: false,
        movers: BTreeSet::new(),
        inert: Vec::new(),
        reads,
        value: depth > 0,
        values: Vec::new(),
    };
    splitter.read(Close::Eof)?;
    if splitter.malformed {
        return None;
    }
    let mut parsed = Parsed {
        simples: splitter.frame.simples,
        data: splitter.data,
        bodies: splitter.bodies,
        substitutions: splitter.substitutions,
        run_values: Vec::new(),
        handed: Vec::new(),
        inert: splitter.inert,
        runs_text: false,
        touched: splitter.touched,
        movers: splitter.movers,
    };
    parsed.runs_text = unmask::unmasks(&parsed, text, wrappers);
    unmask::read_values(&mut parsed, splitter.values, lookup);
    Some(parsed)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Close {
    Eof,
    Paren,
    Backtick,
}

/// A heredoc opened on a line, whose body is the lines after it.
struct Heredoc {
    delim: String,
    /// `<<-`: leading tabs are dropped from each line before it is compared with the delimiter.
    strip_tabs: bool,
    /// The delimiter was not quoted, so the body is expanded: its substitutions run.
    expand: bool,
    /// The index of the simple command that opened it, set when that command ends.
    owner: Option<usize>,
}

/// Commands read so far and the word being read; a substitution starts a fresh frame, then returns.
#[derive(Default)]
struct Frame {
    simples: Vec<Simple>,
    words: Vec<String>,
    /// The word being read; `open` once started, even when empty.
    word: String,
    open: bool,
    /// Whether the word has quoting, an escape or an expansion, so it is not a file descriptor.
    quoted: bool,
    /// Where in the text the word being read starts, and the span of each word, in step with `words`.
    word_start: usize,
    spans: Vec<Range<usize>>,
    /// How many of the word's [`UNKNOWN`]s are results of inert arithmetic, see [`Dollar::Number`].
    word_numbers: usize,
    target_next: bool,
    /// Substitutions read in the simple being read; heredocs opened on its line.
    subs: Vec<Vec<Simple>>,
    heredocs: Vec<Heredoc>,
    expansions: Vec<Expansion>,
    /// Whether each word was quoted/escaped, so keywords in it are not reserved.
    quoted_words: Vec<bool>,
    /// The `word_numbers` of each word, in step with `words`.
    numbers: Vec<usize>,
    /// Byte index in `word` of first unquoted `*`/`?`/`[` (may glob).
    glob_at: Option<usize>,
    /// Byte index in `word` of the first unquoted `{` (brace-expandable).
    brace_at: Option<usize>,
    /// The redirection whose target is being read writes a file: its operator has a `>`.
    write_next: bool,
    /// Its operator has a `&` after `>`/`<`: a digit/`-` target is a descriptor.
    dup_next: bool,
    /// The write targets of the simple command being read, see [`Simple::writes`].
    writes: Vec<Option<String>>,
    /// How many `{` groups are open, and each function whose body is being read, with the count it
    /// was defined at.
    braces: usize,
    defining: Vec<(String, usize)>,
    pending_bids: Vec<u16>,
    braced: Vec<u16>,
    parens: Vec<u16>,
    /// Ordered fd state for the simple being read: fd 1 off the pipe, fd 2 copying the pipe.
    fd1_off: bool,
    fd2_pipe: bool,
    /// Redirect whose target is being read: 0 default, 1, 2, 4 other/explicit, 5 both (`&>`).
    redir_fd: u8,
    next_bid: u16,
}

impl Frame {
    /// How the shell expands the word: a glob has `*`/`?`/closing `[` from its first pattern character on; a brace list has `}` after `{` with a `,` or `..` between.
    fn expansion(&self, word: &str) -> Expansion {
        if self
            .glob_at
            .is_some_and(|at| word[at..].contains(['*', '?', ']']))
        {
            return Expansion::Glob;
        }
        match self.brace_at {
            Some(at)
                if word[at..].contains('}')
                    && (word[at..].contains(',') || word[at..].contains("..")) =>
            {
                Expansion::Brace
            }
            _ => Expansion::Literal,
        }
    }
}

/// How the shell expands an unquoted word; a non-literal word names files the gate cannot see.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Expansion {
    #[default]
    Literal,
    Glob,
    Brace,
}

/// What a `$` stood for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dollar {
    /// Arithmetic made only of number literals, operators, parentheses and `$(date +%X..)` digit
    /// formats of the real `date`. Safety assumption: its result is digits and `-`, so it can name no
    /// program.
    Number,
    Substitution,
    Other,
}

struct Splitter<'a> {
    chars: Vec<char>,
    pos: usize,
    lookup: &'a dyn Fn(&str) -> Option<String>,
    /// The programs that run a command string of their own as an argument, see [`runs_shell`].
    wrappers: &'a [String],
    frame: Frame,
    data: Vec<Range<usize>>,
    /// The span of each heredoc body, see [`Parsed::bodies`].
    bodies: Vec<Range<usize>>,
    /// The span of each command substitution, see [`Parsed::substitutions`].
    substitutions: Vec<Range<usize>>,
    depth: usize,
    malformed: bool,
    touched: BTreeSet<String>,
    /// Inside `[[ ]]`, where `<` and `>` are comparisons, not redirections.
    conditional: bool,
    /// See [`Parsed::movers`].
    movers: BTreeSet<String>,
    inert: Vec<Range<usize>>,
    reads: Reads,
    /// Reading a NAME=value's value, which is data until something runs it.
    value: bool,
    /// Each `NAME=value` word that leads a command or is an argument that declares a variable.
    values: Vec<unmask::Value>,
}

impl Splitter<'_> {
    /// Reads commands up to `close`, leaving them in the frame. `None` when the text ends first inside a quote, or inside a substitution that `close` was to end.
    fn read(&mut self, close: Close) -> Option<()> {
        // Parentheses opened in this run, so only an unmatched `)` ends a `$(`.
        let mut nested = 0usize;
        while let Some(ch) = self.next() {
            if !self.frame.open {
                self.frame.word_start = self.pos - 1;
            }
            match ch {
                ' ' | '\t' | '\r' => self.end_word(),
                '\n' => {
                    self.end_simple(End::Seq);
                    self.heredoc_bodies()?;
                }
                ';' => self.end_simple(End::Seq),
                '|' => {
                    let end = if self.eat('|') { End::Or } else { End::Pipe };
                    self.end_simple(end);
                }
                '&' => {
                    if self.peek() == Some('>') {
                        self.redirect('>', true)?;
                    } else {
                        let end = if self.eat('&') { End::And } else { End::Bg };
                        self.end_simple(end);
                    }
                }
                '(' => {
                    // `((` at a command's start is arithmetic when a `))` closes it.
                    if self.frame.words.is_empty()
                        && !self.frame.open
                        && let Some(end) = self.arithmetic_end()
                    {
                        self.arithmetic(end)?;
                        continue;
                    }
                    nested += 1;
                    let function = self.function_name();
                    self.end_simple(End::Paren);
                    if let Some(name) = function {
                        self.frame.defining.push((name, self.frame.braces));
                    }
                    let id = self.bid();
                    self.frame.parens.push(id);
                    self.frame.pending_bids.push(id);
                }
                ')' => {
                    if nested == 0 && close == Close::Paren {
                        self.end_simple(End::Seq);
                        return Some(());
                    }
                    nested = nested.saturating_sub(1);
                    self.end_simple(End::Paren);
                    // `) |` or unpiped `)`: retarget (and group-close, when piped) the last inner simple; nested groups pop inner ids first.
                    let piped = self.after_close_piped();
                    let close_id = self.frame.parens.pop().unwrap_or(0);
                    if let Some(last) = self.frame.simples.last_mut() && ((piped && matches!(last.end, End::Paren | End::Seq | End::Bg)) || (!piped && last.end == End::Paren)) {
                        last.end = if piped { End::Pipe } else { End::Seq };
                        last.group_close = piped.then_some(close_id).unwrap_or(0);
                    }
                }
                // A `[[ ]]` comparison runs no program; a `]]` still being read ends the conditional,
                // so the `>` after it (`[[ 1 ]]>f`) is a redirect.
                '<' | '>' if self.conditional && !self.closes_conditional() => {
                    self.end_word();
                    self.data.push(self.pos - 1..self.pos);
                    self.inert.push(self.pos - 1..self.pos);
                }
                '<' | '>' => self.redirect(ch, false)?,
                '\\' => match self.next()? {
                    '\n' => {}
                    other => self.push(other, true),
                },
                '\'' => {
                    let value = self.single_quoted()?;
                    self.begin_quoted();
                    self.frame.word.push_str(&value);
                }
                '"' => {
                    let value = self.double_quoted()?;
                    self.begin_quoted();
                    self.frame.word.push_str(&value);
                }
                '`' => {
                    if close == Close::Backtick {
                        self.end_simple(End::Seq);
                        return Some(());
                    }
                    self.backtick()?;
                    self.push(UNKNOWN, true);
                }
                '#' if !self.frame.open => {
                    let start = self.pos - 1;
                    while self.peek().is_some_and(|c| c != '\n') {
                        self.pos += 1;
                    }
                    self.data.push(start..self.pos);
                }
                '$' if self.peek() == Some('\'') => {
                    // ANSI-C quoting: escapes decoded, word quoted.
                    self.pos += 1;
                    let value = self.ansi_quoted()?;
                    self.begin_quoted();
                    self.frame.word.push_str(&value);
                }
                '$' if self.peek() == Some('"') => {
                    // Locale quoting reads as double-quoted.
                    self.pos += 1;
                    let value = self.double_quoted()?;
                    self.begin_quoted();
                    self.frame.word.push_str(&value);
                }
                '$' => {
                    // Only a value with no whitespace or glob char is read here; empty makes no word.
                    let (mut value, kind) = self.dollar()?;
                    self.frame.word_numbers += usize::from(kind == Dollar::Number);
                    if value
                        .chars()
                        .any(|c| c.is_whitespace() || matches!(c, '*' | '?' | '['))
                    {
                        value = UNKNOWN.to_string();
                    }
                    if !value.is_empty() {
                        self.begin_quoted();
                        self.frame.word.push_str(&value);
                    }
                }
                other => {
                    match other {
                        '*' | '?' | '[' => {
                            self.frame.glob_at = self.frame.glob_at.or(Some(self.frame.word.len()));
                        }
                        '{' => {
                            self.frame.brace_at =
                                self.frame.brace_at.or(Some(self.frame.word.len()));
                        }
                        _ => {}
                    }
                    self.push(other, false);
                }
            }
        }
        if close != Close::Eof {
            return None;
        }
        self.end_simple(End::Seq);
        Some(())
    }

    fn single_quoted(&mut self) -> Option<String> {
        let start = self.pos;
        let mut value = String::new();
        loop {
            match self.next()? {
                '\'' => {
                    self.data.push(start..self.pos - 1);
                    return Some(value);
                }
                inner => value.push(inner),
            }
        }
    }

    /// The text of an ANSI-C quoted string (`$'...'`), escapes decoded as bash decodes them.
    fn ansi_quoted(&mut self) -> Option<String> {
        let start = self.pos;
        let mut value = String::new();
        loop {
            match self.next()? {
                '\'' => {
                    self.data.push(start..self.pos - 1);
                    return Some(value);
                }
                '\\' => {
                    let escaped = self.next()?;
                    value.push_str(&self.ansi_escape(escaped)?);
                }
                inner => value.push(inner),
            }
        }
    }

    /// The text one ANSI-C escape stands for.
    fn ansi_escape(&mut self, first: char) -> Option<String> {
        let code = match first {
            'a' => 7,
            'b' => 8,
            'e' | 'E' => 27,
            'f' => 12,
            'n' => 10,
            'r' => 13,
            't' => 9,
            'v' => 11,
            '\\' | '\'' | '"' | '?' => return Some(first.to_string()),
            'c' => self.next()? as u32 & 0x1f,
            '0'..='7' => {
                self.pos -= 1;
                self.digits(8, 3)? & 0xff
            }
            'x' => match self.digits(16, 2) {
                Some(code) => code,
                None => return Some("\\x".to_owned()),
            },
            'u' => match self.digits(16, 4) {
                Some(code) => code,
                None => return Some("\\u".to_owned()),
            },
            'U' => match self.digits(16, 8) {
                Some(code) => code,
                None => return Some("\\U".to_owned()),
            },
            other => return Some(format!("\\{other}")),
        };
        Some(code_text(code))
    }

    /// Text of a double-quoted string: expansions between the quotes run, so their text is not data.
    fn double_quoted(&mut self) -> Option<String> {
        let mut value = String::new();
        let mut data_from = self.pos;
        loop {
            let at = self.pos;
            match self.next()? {
                '"' => {
                    self.data.push(data_from..at);
                    return Some(value);
                }
                '`' => {
                    self.data.push(data_from..at);
                    self.backtick()?;
                    value.push(UNKNOWN);
                    data_from = self.pos;
                }
                '$' => {
                    self.data.push(data_from..at);
                    let (text, kind) = self.dollar()?;
                    self.frame.word_numbers += usize::from(kind == Dollar::Number);
                    value.push_str(&text);
                    data_from = self.pos;
                }
                '\\' => match self.next()? {
                    c @ ('"' | '\\' | '$' | '`') => value.push(c),
                    '\n' => {}
                    other => {
                        value.push('\\');
                        value.push(other);
                    }
                },
                other => value.push(other),
            }
        }
    }

    /// Runs `read` one level deeper; deep nesting is unreadable, not overflow.
    fn nested<T>(&mut self, read: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        if self.depth >= MAX_NESTING {
            return None;
        }
        self.depth += 1;
        let out = read(self);
        self.depth -= 1;
        out
    }

    fn substitution(&mut self, close: Close) -> Option<Vec<Simple>> {
        let outer = std::mem::take(&mut self.frame);
        // A substitution inside `[[ ]]` runs commands, so its `>` is a redirect again.
        let conditional = std::mem::replace(&mut self.conditional, false);
        let start = self.pos;
        let read = self.read(close);
        self.substitutions.push(start..self.pos);
        self.conditional = conditional;
        let inner = std::mem::replace(&mut self.frame, outer);
        read?;
        Some(inner.simples)
    }

    /// The index of the `))` closing arithmetic, when the next char is the second `(` of `((`/`$((` with no quote/backslash before it.
    fn arithmetic_end(&self) -> Option<usize> {
        if self.chars.get(self.pos) != Some(&'(') {
            return None;
        }
        let mut depth = 0usize;
        for i in self.pos + 1..self.chars.len() {
            match self.chars[i] {
                '(' => depth += 1,
                ')' if depth > 0 => depth -= 1,
                ')' => return (self.chars.get(i + 1) == Some(&')')).then_some(i),
                '"' | '\'' | '`' | '\\' => return None,
                _ => {}
            }
        }
        None
    }

    /// Reads arithmetic whose `))` is at `end`: no program runs, but `$`/backtick expansions inside
    /// do, and a name it touches is noted, since `((x=5))` sets `x`. Returns whether it holds only what
    /// [`Dollar::Number`] allows: bash evaluates a variable's or an output's text as arithmetic.
    fn arithmetic(&mut self, end: usize) -> Option<bool> {
        self.pos += 1;
        let mut numeric = true;
        while self.pos < end {
            match self.next()? {
                '$' => {
                    let before = self.frame.subs.len();
                    let kind = self.dollar()?.1;
                    numeric &= self.reads.date
                        && kind == Dollar::Substitution
                        && unmask::date_number(&self.frame.subs[before..]);
                }
                c if c.is_ascii_alphabetic() || c == '_' => {
                    self.pos -= 1;
                    // The letters of a digit-led token such as `0x1f` are part of a number.
                    numeric &= self.chars[..self.pos]
                        .iter()
                        .rev()
                        .take_while(|c| c.is_ascii_alphanumeric() || **c == '_')
                        .last()
                        .is_some_and(char::is_ascii_digit);
                    let name = self.name();
                    note_name(&mut self.touched, &name);
                }
                _ => {
                    self.data.push(self.pos - 1..self.pos);
                    self.inert.push(self.pos - 1..self.pos);
                }
            }
        }
        if self.pos != end {
            return None;
        }
        self.pos += 2;
        Some(numeric)
    }

    fn backtick(&mut self) -> Option<()> {
        self.nested(|this| {
            let sub = this.substitution(Close::Backtick)?;
            this.frame.subs.push(sub);
            Some(())
        })
    }

    /// The text `$` stands for: a known name's value, or [`UNKNOWN`] for a substitution or a valueless expansion; a `$` starting none of these is a plain `$`.
    fn dollar(&mut self) -> Option<(String, Dollar)> {
        self.nested(|this| {
            let unset = || UNKNOWN.to_string();
            match this.peek() {
                Some('(') => {
                    this.pos += 1;
                    if let Some(end) = this.arithmetic_end() {
                        let number = this.arithmetic(end)? && this.reads.numbers;
                        let kind = if number { Dollar::Number } else { Dollar::Other };
                        return Some((unset(), kind));
                    }
                    let sub = this.substitution(Close::Paren)?;
                    this.frame.subs.push(sub);
                    Some((unset(), Dollar::Substitution))
                }
                Some('{') => {
                    this.pos += 1;
                    Some((this.braced()?, Dollar::Other))
                }
                Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                    let name = this.name();
                    Some((this.variable(&name).unwrap_or_else(unset), Dollar::Other))
                }
                Some(c)
                    if c.is_ascii_digit()
                        || matches!(c, '?' | '!' | '$' | '#' | '@' | '*' | '-') =>
                {
                    this.pos += 1;
                    Some((unset(), Dollar::Other))
                }
                _ => Some(("$".to_owned(), Dollar::Other)),
            }
        })
    }

    fn variable(&self, name: &str) -> Option<String> {
        command_value(name, &self.touched, self.lookup)
    }

    fn name(&mut self) -> String {
        let start = self.pos;
        let len = self.chars[start..]
            .iter()
            .take_while(|c| c.is_ascii_alphanumeric() || **c == '_')
            .count();
        self.pos = start + len;
        self.chars[start..start + len].iter().collect()
    }

    /// A `${` expansion: `${NAME}` is the variable; any other form reads to its `}` and gives [`UNKNOWN`].
    fn braced(&mut self) -> Option<String> {
        let start = self.pos;
        if self
            .peek()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            let name = self.name();
            if self.eat('}') {
                return Some(self.variable(&name).unwrap_or_else(|| UNKNOWN.to_string()));
            }
            // `${NAME:=value}` and `${NAME=value}` set the name when it is unset or null.
            if matches!(self.peek(), Some('=' | ':')) {
                note_name(&mut self.touched, &name);
            }
            self.pos = start;
        }
        loop {
            match self.next()? {
                '}' => return Some(UNKNOWN.to_string()),
                '\\' => {
                    self.next()?;
                }
                '\'' => {
                    self.single_quoted()?;
                }
                '"' => {
                    self.double_quoted()?;
                }
                '$' => {
                    self.dollar()?;
                }
                '`' => self.backtick()?,
                _ => {}
            }
        }
    }

    /// Bodies of heredocs opened on the line just ended; `None` if no delimiter line.
    fn heredoc_bodies(&mut self) -> Option<()> {
        for heredoc in std::mem::take(&mut self.frame.heredocs) {
            let start = self.pos;
            let mut line = start;
            let end = loop {
                if line >= self.chars.len() {
                    return None;
                }
                let stop = self.chars[line..]
                    .iter()
                    .position(|c| *c == '\n')
                    .map_or(self.chars.len(), |at| line + at);
                let text: String = self.chars[line..stop].iter().collect();
                let text = if heredoc.strip_tabs {
                    text.trim_start_matches('\t')
                } else {
                    text.as_str()
                };
                if text == heredoc.delim {
                    self.pos = (stop + 1).min(self.chars.len());
                    break line;
                }
                line = stop + 1;
            };
            self.bodies.push(start..end);
            if heredoc.expand {
                self.expansions(start, end, heredoc.owner?)?;
            } else {
                self.data.push(start..end);
            }
        }
        Some(())
    }

    /// The expansions of an unquoted heredoc body, `start..end`; their substitutions belong to `owner`.
    fn expansions(&mut self, start: usize, end: usize, owner: usize) -> Option<()> {
        let resume = self.pos;
        self.pos = start;
        let mut data_from = start;
        while self.pos < end {
            let at = self.pos;
            match self.next()? {
                '\\' => self.pos = (self.pos + 1).min(end),
                '$' => {
                    self.data.push(data_from..at);
                    self.dollar()?;
                    data_from = self.pos;
                }
                '`' => {
                    self.data.push(data_from..at);
                    self.backtick()?;
                    data_from = self.pos;
                }
                _ => {}
            }
        }
        if self.pos > end {
            return None;
        }
        if data_from < end {
            self.data.push(data_from..end);
        }
        let subs = std::mem::take(&mut self.frame.subs);
        self.frame.simples.get_mut(owner)?.subs.extend(subs);
        self.pos = resume;
        Some(())
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn eat(&mut self, want: char) -> bool {
        if self.peek() == Some(want) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn push(&mut self, ch: char, quoted: bool) {
        self.frame.open = true;
        self.frame.quoted |= quoted;
        self.frame.word.push(ch);
    }

    fn begin_quoted(&mut self) {
        self.frame.open = true;
        self.frame.quoted = true;
    }

    fn bid(&mut self) -> u16 {
        self.frame.next_bid = self.frame.next_bid.wrapping_add(1).max(1);
        self.frame.next_bid
    }

    /// Whether a `|` (not `||`) follows at `pos`, past blanks, continuations and redirect tokens.
    fn after_close_piped(&self) -> bool {
        let at = |look: usize| self.chars.get(look).copied();
        let mut look = self.pos;
        loop {
            while matches!(at(look), Some(' ' | '\t' | '\r')) { look += 1; }
            match at(look) {
                Some('\\') if at(look + 1) == Some('\n') => look += 2,
                Some('|') => return at(look + 1) != Some('|'),
                Some(c) if c == '<' || c == '>' || (c.is_ascii_digit() && matches!(at(look + 1), Some('<' | '>'))) => {
                    if c.is_ascii_digit() { look += 1; }
                    while matches!(at(look), Some('<' | '>' | '&' | ' ' | '\t' | '\r')) { look += 1; }
                    while matches!(at(look), Some(c) if !matches!(c, ' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '(' | ')')) { look += 1; }
                }
                _ => return false,
            }
        }
    }

    /// Whether the word being read is `]]`.
    fn closes_conditional(&self) -> bool {
        self.frame.open && !self.frame.quoted && self.frame.word == "]]"
    }

    fn end_word(&mut self) {
        if !self.frame.open {
            return;
        }
        let word = std::mem::take(&mut self.frame.word);
        let numbers = std::mem::take(&mut self.frame.word_numbers);
        let expansion = self.frame.expansion(&word);
        self.frame.glob_at = None;
        self.frame.brace_at = None;
        if self.frame.target_next {
            self.frame.target_next = false;
            let descriptor =
                self.frame.dup_next && word.bytes().all(|b| b.is_ascii_digit() || b == b'-');
            let dup = self.frame.dup_next && word.bytes().all(|b| b.is_ascii_digit());
            match self.frame.redir_fd {
                0 | 1 if dup && word == "2" => self.frame.fd1_off = !self.frame.fd2_pipe,
                0 | 1 if dup && word == "1" => {}
                0 | 1 => self.frame.fd1_off = true,
                2 if dup && word == "1" => self.frame.fd2_pipe = !self.frame.fd1_off,
                2 => self.frame.fd2_pipe = false,
                5 => { self.frame.fd1_off = true; self.frame.fd2_pipe = false; }
                _ => {}
            } // `>&1` (bare) dups stdout onto itself: a no-op (cases 54/55); `>&N` (N>1) moves it off;
              // `&>file` (`5`) offs both fds, so a later `1>&2` cannot revive it (case 57).
            self.frame.redir_fd = 0;
            if self.frame.write_next && !descriptor {
                let plain = expansion == Expansion::Literal && !unknown(&word);
                self.frame.writes.push(plain.then_some(word));
            }
            self.frame.write_next = false;
            self.frame.dup_next = false;
        } else {
            // The words before `[[` are reserved words, or the `-p` of `time -p`, so `[[` opens a conditional.
            let only_reserved = self.frame.words.iter().enumerate().all(|(at, w)| {
                w == "!"
                    || RESERVED.contains(&w.as_str())
                    || (w == "-p" && at > 0 && self.frame.words[at - 1] == "time")
            });
            if !self.frame.quoted && word == "[[" && only_reserved {
                self.conditional = true;
            }
            if !self.frame.quoted && word == "]]" {
                self.conditional = false;
            }
            self.frame.words.push(word);
            self.frame.expansions.push(expansion);
            self.frame.quoted_words.push(self.frame.quoted);
            self.frame.numbers.push(numbers);
            self.frame.spans.push(self.frame.word_start..self.pos);
        }
        self.frame.open = false;
        self.frame.quoted = false;
    }

    /// Ends the simple with `end`; reserved front words are not part of it; a wordless command
    /// holding a substitution or heredoc runs `:`.
    fn end_simple(&mut self, end: End) {
        self.end_word();
        if matches!(end, End::Seq | End::Pipe | End::Bg) {
            // No `;`, `|`, `&` or newline inside `[[ ]]`: a command ending here is outside it.
            self.conditional = false;
        }
        // An unnamed redirect target (`> >(cmd)`) makes the parse refused, except in a value that
        // nothing has run yet, such as SQL's `>(select 1)`.
        if self.frame.target_next && !(self.value && self.reads.loose_values) {
            self.malformed = true;
        }
        self.frame.target_next = false;
        let writes = std::mem::take(&mut self.frame.writes);
        let mut words = std::mem::take(&mut self.frame.words);
        let mut expansions = std::mem::take(&mut self.frame.expansions);
        let mut quoted = std::mem::take(&mut self.frame.quoted_words);
        let mut numbers = std::mem::take(&mut self.frame.numbers);
        let mut spans = std::mem::take(&mut self.frame.spans);
        let mut start = words
            .iter()
            .position(|word| !RESERVED.contains(&word.as_str()))
            .unwrap_or(words.len());
        // `time -p`: the option after the reserved word is not the program word.
        if words[..start].iter().any(|word| word == "time")
            && words.get(start).is_some_and(|word| word == "-p")
        {
            start += 1;
        }
        let negated = words[..start].iter().any(|word| word == "!");
        let braced = words[..start].iter().any(|word| word == "{");
        let opens = words[..start].iter().filter(|word| *word == "{").count();
        let brace_id = if braced { let id = self.bid(); self.frame.braced.push(id); id } else if words.len() == 1 && words[0] == "}" { self.frame.braced.pop().unwrap_or(0) } else { 0 };
        words.drain(..start);
        expansions.drain(..start);
        quoted.drain(..start);
        numbers.drain(..start);
        spans.drain(..start);
        let assigned = words.iter().take_while(|word| is_assignment(word)).count();
        let sets: Vec<String> = words[..assigned]
            .iter()
            .map(|word| assigned_name(word).to_owned())
            .collect();
        let prefixes = unmask::prefixes_program(&words[assigned..]);
        let (arguments, passed) = unmask::argument_values(&words[assigned..], self.wrappers);
        self.values.extend(arguments.into_iter().map(|at| {
            let word = &words[assigned + at];
            unmask::Value {
                span: spans[assigned + at].clone(),
                name: assigned_name(word).to_owned(),
                prefixes: passed,
                argument: word.split_once('=').map(|(_, value)| value.to_owned()),
            }
        }));
        self.values.extend(spans.drain(..assigned).zip(&sets).map(|(span, name)| {
            unmask::Value {
                span,
                name: name.clone(),
                prefixes,
                argument: None,
            }
        }));
        note_command_names(&mut self.touched, &words, &expansions, self.wrappers);
        let mut subs = std::mem::take(&mut self.frame.subs);
        for (word, &numbers) in words[..assigned].iter().zip(&numbers) {
            let mut value = Cow::Borrowed(word.split_once('=').map_or("", |(_, value)| value));
            // A value whose only unknowns are numbers is known to the stored read; the word is unchanged.
            if numbers > 0 && value.matches(UNKNOWN).count() == numbers {
                value = Cow::Owned(value.replace(UNKNOWN, "0"));
            }
            match self.nested(|this| read_commands(&value, this.lookup, this.wrappers, this.touched.clone(), this.depth, this.reads)) {
                Some(mut parsed) => {
                    for simple in &mut parsed.simples {
                        simple.stored = true;
                    }
                    subs.push(parsed.simples);
                }
                None => self.malformed = true,
            }
        }
        words.drain(..assigned);
        expansions.drain(..assigned);
        quoted.drain(..assigned);
        self.note_function(&words, &quoted, opens);
        let opens_heredoc = self
            .frame
            .heredocs
            .iter()
            .any(|heredoc| heredoc.owner.is_none());
        if words.is_empty()
            && (opens_heredoc || !subs.is_empty() || assigned > 0 || !writes.is_empty())
        {
            words.push(":".to_owned());
            expansions.push(Expansion::Literal);
        }
        if words.is_empty() { if braced { self.frame.pending_bids.push(brace_id); } self.frame.fd1_off = false; self.frame.fd2_pipe = false; return; }
        // `case` patterns close with a `)` this reader would take for the substitution's end.
        if self.depth > 0 && words[0] == "case" {
            self.malformed = true;
        }
        let owner = self.frame.simples.len();
        for heredoc in &mut self.frame.heredocs {
            heredoc.owner.get_or_insert(owner);
        }
        let stdout_off = std::mem::take(&mut self.frame.fd1_off); self.frame.fd2_pipe = false;
        let mut group_starts = [0; 3];
        if braced { group_starts[0] = brace_id; } else { for (slot, bid) in group_starts.iter_mut().zip(self.frame.pending_bids.drain(..)) { *slot = bid; } }
        self.frame.simples.push(Simple {
            words,
            expansions,
            end,
            negated,
            assigned: assigned > 0,
            stored: false,
            sets,
            subs,
            writes,
            group_starts,
            group_close: (brace_id != 0 && !braced).then_some(brace_id).unwrap_or(0),
            stdout_off,
        });
    }

    /// The name the `(` just read defines a function by (`name ()`), unless its body is a subshell,
    /// whose `cd` does not reach the caller.
    fn function_name(&self) -> Option<String> {
        let skip = |mut at: usize| {
            loop {
                match self.chars.get(at) {
                    Some(c) if c.is_whitespace() => at += 1,
                    Some('\\') if self.chars.get(at + 1) == Some(&'\n') => at += 2,
                    _ => return at,
                }
            }
        };
        let close = skip(self.pos);
        if self.chars.get(close) != Some(&')') || self.chars.get(skip(close + 1)) == Some(&'(') {
            return None;
        }
        let name = if self.frame.open {
            Some(&self.frame.word)
        } else {
            self.frame.words.last()
        };
        name.filter(|name| !name.contains('=')).cloned()
    }

    /// Follows the `{` groups and function bodies past one simple command, so a function whose body
    /// may change the directory is in [`Parsed::movers`].
    fn note_function(&mut self, words: &[String], quoted: &[bool], mut opens: usize) {
        let may_move = |word: &str| matches!(word, "cd" | "pushd" | "popd" | "eval" | "source" | ".");
        let moves = if words.first().is_some_and(|word| word == "function") && words.len() > 1 {
            // `function name { cd x`: the name, the `{` and the first body command are one simple.
            self.frame.defining.push((words[1].clone(), self.frame.braces));
            opens += words[2..].iter().filter(|word| *word == "{").count();
            words[2..].iter().any(|word| may_move(word))
        } else {
            program_word(words).is_some_and(|program| may_move(program) || self.movers.contains(program))
        };
        self.frame.braces += opens;
        if moves {
            self.movers.extend(self.frame.defining.iter().map(|(name, _)| name.clone()));
        }
        if words.first().is_some_and(|word| word == "}") && quoted.first() == Some(&false) {
            let braces = self.frame.braces.saturating_sub(1);
            self.frame.braces = braces;
            self.frame.defining.retain(|(_, at)| *at < braces);
        }
    }

    /// A redirection operator; its target is the next word, a write's kept in the frame.
    fn redirect(&mut self, op: char, amp_first: bool) -> Option<()> {
        let heredoc =
            op == '<' && self.peek() == Some('<') && self.chars.get(self.pos + 1) != Some(&'<');
        let fd = self.frame.open
            && !self.frame.quoted
            && self.frame.word.bytes().all(|b| b.is_ascii_digit());
        let redir_fd = if !fd || self.frame.word.is_empty() { 0 } else if self.frame.word == "1" { 1 } else if self.frame.word == "2" { 2 } else { 4 };
        if fd {
            self.frame.word.clear();
            self.frame.open = false;
        } else {
            self.end_word();
        }
        if heredoc {
            self.pos += 1;
            let strip_tabs = self.eat('-');
            return self.heredoc_delimiter(strip_tabs);
        }
        self.frame.target_next = true;
        let run_start = self.pos;
        while matches!(self.peek(), Some('<' | '>' | '&' | '|')) {
            self.pos += 1;
        }
        let run: String = self.chars[run_start..self.pos].iter().collect();
        self.frame.write_next = op == '>' || run.contains('>');
        self.frame.dup_next = run.contains('&');
        self.frame.redir_fd = if op == '<' { 4 } else if amp_first && redir_fd == 0 { 5 } else { redir_fd };
        Some(())
    }

    fn heredoc_delimiter(&mut self, strip_tabs: bool) -> Option<()> {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.pos += 1;
        }
        let mut delim = String::new();
        let mut quoted = false;
        while let Some(ch) = self.peek() {
            if ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '(' | ')' | '<' | '>') {
                break;
            }
            self.pos += 1;
            match ch {
                '\\' => {
                    quoted = true;
                    delim.push(self.next()?);
                }
                '\'' | '"' => {
                    quoted = true;
                    loop {
                        let inner = self.next()?;
                        if inner == ch {
                            break;
                        }
                        delim.push(inner);
                    }
                }
                other => delim.push(other),
            }
        }
        if delim.is_empty() {
            return None;
        }
        self.frame.heredocs.push(Heredoc {
            delim,
            strip_tabs,
            expand: !quoted,
            owner: None,
        });
        Some(())
    }
}

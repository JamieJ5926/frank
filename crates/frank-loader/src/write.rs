//! Writes one key of a `role.toml`, `profile.toml` or playbook frontmatter by patching that key's line in
//! place. Re-serialising the file through the `toml` crate would drop the author's comments and reflow their
//! layout, so every line the writer does not own stays byte for byte. Frontmatter is YAML, so its key lines
//! are written as `key: value` rather than `key = value`.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Makes each write's temp file name unique within the process, so concurrent writers never share one.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A value to write. `Text` renders as a quoted string, `Integer` as digits, `List` as a bracketed list.
pub enum Value {
    Text(String),
    Integer(i64),
    List(Vec<String>),
    /// Any TOML value, rendered as its inline TOML text.
    Toml(toml::Value),
}

/// The file a key lives in. A TOML `section` of `None` is the root table.
pub enum Target<'a> {
    Toml {
        path: &'a Path,
        section: Option<&'a str>,
    },
    Frontmatter {
        path: &'a Path,
    },
}

impl Target<'_> {
    fn path(&self) -> &Path {
        match self {
            Target::Toml { path, .. } | Target::Frontmatter { path } => path,
        }
    }
}

/// The file's text with `key` set to `value`, or with the key removed when `value` is `None`. Nothing
/// is written: `commit` does that, so a caller can check the result first.
pub fn preview(target: &Target<'_>, key: &str, value: Option<&Value>) -> Result<String, String> {
    validate_key(key)?;
    let path = target.path();
    let text = read_or_empty(path)?;
    let next = match (target, value) {
        (Target::Toml { section, .. }, Some(value)) => {
            toml_with(&text, *section, key, &render(value))
        }
        (Target::Toml { section, .. }, None) => toml_without(&text, *section, key),
        (Target::Frontmatter { .. }, Some(value)) => frontmatter_with(&text, key, &render(value)),
        (Target::Frontmatter { .. }, None) => Err("frontmatter keys cannot be removed".to_owned()),
    }
    .map_err(|error| format!("cannot update {}: {error}", path.display()))?;
    Ok(next)
}

/// Writes `text` to `path`, replacing the file atomically.
pub fn commit(path: &Path, text: &str) -> Result<(), String> {
    write_atomic(path, text)
}

pub fn validate_key(key: &str) -> Result<(), String> {
    if !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        Ok(())
    } else {
        Err(format!(
            "invalid key `{key}`: keys are bare names of letters, digits, `_` and `-`"
        ))
    }
}

fn read_or_empty(path: &Path) -> Result<String, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!("cannot read {}: {error}", path.display())),
    }
}

fn render(value: &Value) -> String {
    match value {
        Value::Text(text) => quote_string(text),
        Value::Integer(number) => number.to_string(),
        Value::List(items) => {
            let quoted: Vec<String> = items.iter().map(|item| quote_string(item)).collect();
            format!("[{}]", quoted.join(", "))
        }
        Value::Toml(value) => value.to_string(),
    }
}

fn quote_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

#[derive(Clone, Copy)]
enum Syntax {
    Toml,
    Yaml,
}

impl Syntax {
    fn separator(self) -> char {
        match self {
            Syntax::Toml => '=',
            Syntax::Yaml => ':',
        }
    }

    fn assignment(self, key: &str, rendered: &str) -> String {
        match self {
            Syntax::Toml => format!("{key} = {rendered}"),
            Syntax::Yaml => format!("{key}: {rendered}"),
        }
    }
}

/// The file as lines without their endings, so an edit touches only the lines it names.
struct Doc {
    lines: Vec<String>,
    trailing_newline: bool,
    newline: &'static str,
}

impl Doc {
    fn parse(text: &str) -> Doc {
        let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
        if text.is_empty() {
            return Doc {
                lines: Vec::new(),
                trailing_newline: true,
                newline,
            };
        }
        let trailing_newline = text.ends_with('\n');
        let mut pieces: Vec<&str> = text.split('\n').collect();
        if trailing_newline {
            pieces.pop();
        }
        let crlf = newline == "\r\n";
        let lines: Vec<String> = pieces
            .into_iter()
            .map(|piece| {
                let kept = if crlf {
                    piece.strip_suffix('\r').unwrap_or(piece)
                } else {
                    piece
                };
                kept.to_owned()
            })
            .collect();
        Doc {
            lines,
            trailing_newline,
            newline,
        }
    }

    fn to_text(&self) -> String {
        let mut out = self.lines.join(self.newline);
        if self.trailing_newline && !self.lines.is_empty() {
            out.push_str(self.newline);
        }
        out
    }
}

fn toml_with(
    text: &str,
    section: Option<&str>,
    key: &str,
    rendered: &str,
) -> Result<String, String> {
    let mut doc = Doc::parse(text);
    let headers = header_lines(&doc.lines);
    match section {
        None => {
            let end = headers.first().copied().unwrap_or(doc.lines.len());
            upsert(&mut doc, 0..end, end, key, rendered)?;
        }
        Some(name) => match find_section(&doc, &headers, name)? {
            None => append_section(&mut doc, name, key, rendered),
            Some(header) => {
                let end = section_end(&headers, header, doc.lines.len());
                upsert(&mut doc, header + 1..end, header + 1, key, rendered)?;
            }
        },
    }
    Ok(doc.to_text())
}

/// `text` with `key` removed from `section`, and the section dropped when no significant line is left
/// in it. An error when the key is not there, so a removal never silently does nothing.
fn toml_without(text: &str, section: Option<&str>, key: &str) -> Result<String, String> {
    let mut doc = Doc::parse(text);
    let headers = header_lines(&doc.lines);
    let Some(name) = section else {
        let end = headers.first().copied().unwrap_or(doc.lines.len());
        remove_key(&mut doc, 0..end, key)?;
        return Ok(doc.to_text());
    };
    let header =
        find_section(&doc, &headers, name)?.ok_or_else(|| format!("`{key}` is not set"))?;
    let end = section_end(&headers, header, doc.lines.len());
    let removed = remove_key(&mut doc, header + 1..end, key)?;
    let end = end - removed;
    if !doc.lines[header + 1..end]
        .iter()
        .any(|line| is_significant(line))
    {
        // The comment lines at the end of the section stay: they sit above the next header, and only the
        // header and the lines before those comments belong to this section.
        let mut own_end = end;
        while own_end > header + 1 && doc.lines[own_end - 1].trim_start().starts_with('#') {
            own_end -= 1;
        }
        doc.lines.drain(header..own_end);
    }
    Ok(doc.to_text())
}

/// Removes the key and every line of its value; returns how many lines were removed.
fn remove_key(doc: &mut Doc, scope: Range<usize>, key: &str) -> Result<usize, String> {
    let end = scope.end;
    let index = find_key(&doc.lines, scope, key, Syntax::Toml)
        .ok_or_else(|| format!("`{key}` is not set"))?;
    let separator = doc.lines[index]
        .find(Syntax::Toml.separator())
        .ok_or_else(|| format!("cannot find the separator of `{key}`"))?;
    // A value that spans lines ends on the first line where `value_range` accepts the lines so far.
    let mut last = index;
    loop {
        let joined = doc.lines[index..=last].join("\n");
        match value_range(&joined, separator + 1, Syntax::Toml) {
            Some(_) => break,
            None if last + 1 >= end => {
                return Err(format!(
                    "`{key}` spans more than one line; only single-line values are written"
                ));
            }
            None => last += 1,
        }
    }
    doc.lines.drain(index..=last);
    Ok(last + 1 - index)
}

/// The line index of every table header, in file order. A header is a line that starts with `[` outside
/// any multi-line value, so a continuation line of an array is not one.
fn header_lines(lines: &[String]) -> Vec<usize> {
    let mut headers = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        if lines[index].trim().starts_with('[') {
            headers.push(index);
        }
        index = statement_end(lines, index);
    }
    headers
}

/// The line of the one `[name]` header: `None` when the file has no such section, an error when it has
/// more than one.
fn find_section(doc: &Doc, headers: &[usize], name: &str) -> Result<Option<usize>, String> {
    let named: Vec<usize> = headers
        .iter()
        .copied()
        .filter(|&header| plain_name(&doc.lines[header]) == Some(name))
        .collect();
    match named.as_slice() {
        [] => Ok(None),
        &[header] => Ok(Some(header)),
        _ => Err(format!("section [{name}] appears more than once")),
    }
}

/// The line where the section whose header is at `header` ends: the next header, or the end of the file.
fn section_end(headers: &[usize], header: usize, len: usize) -> usize {
    headers
        .iter()
        .copied()
        .find(|&next| next > header)
        .unwrap_or(len)
}

/// Patches the key when it is in `scope`. Otherwise inserts it after the last statement of the scope that
/// starts with a key, or at `fallback` when the scope has none.
fn upsert(
    doc: &mut Doc,
    scope: Range<usize>,
    fallback: usize,
    key: &str,
    rendered: &str,
) -> Result<(), String> {
    if let Some(index) = find_key(&doc.lines, scope.clone(), key, Syntax::Toml) {
        let patched = patch_line(&doc.lines[index], key, rendered, Syntax::Toml)?;
        doc.lines[index] = patched;
        return Ok(());
    }
    // The key goes after the last statement that starts with a key. A statement that spans lines ends on the
    // line that closes its value, so a `#` line inside a multi-line string is never the insertion point.
    let mut at = fallback;
    let mut index = scope.start;
    while index < scope.end {
        let next = statement_end(&doc.lines, index);
        if is_significant(&doc.lines[index]) {
            at = next;
        }
        index = next;
    }
    doc.lines.insert(at, Syntax::Toml.assignment(key, rendered));
    Ok(())
}

fn append_section(doc: &mut Doc, section: &str, key: &str, rendered: &str) {
    if doc.lines.last().is_some_and(|last| !last.trim().is_empty()) {
        doc.lines.push(String::new());
    }
    doc.lines.push(format!("[{section}]"));
    doc.lines.push(Syntax::Toml.assignment(key, rendered));
}

fn frontmatter_with(text: &str, key: &str, rendered: &str) -> Result<String, String> {
    let mut doc = Doc::parse(text);
    let opens = doc
        .lines
        .first()
        .is_some_and(|line| line.trim_end() == "---");
    if !opens {
        let mut lines = vec![
            "---".to_owned(),
            Syntax::Yaml.assignment(key, rendered),
            "---".to_owned(),
        ];
        lines.append(&mut doc.lines);
        doc.lines = lines;
        return Ok(doc.to_text());
    }
    let close = doc
        .lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| line.trim_end() == "---")
        .map(|(index, _)| index)
        .ok_or("frontmatter has no closing `---` line")?;
    match find_key(&doc.lines, 1..close, key, Syntax::Yaml) {
        Some(index) => {
            let patched = patch_line(&doc.lines[index], key, rendered, Syntax::Yaml)?;
            doc.lines[index] = patched;
        }
        None => doc.lines.insert(1, Syntax::Yaml.assignment(key, rendered)),
    }
    Ok(doc.to_text())
}

fn is_significant(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty() && !trimmed.starts_with('#')
}

/// The name of a plain `[name]` table header. Array-of-tables headers `[[name]]` return `None`.
fn plain_name(line: &str) -> Option<&str> {
    let inner = line.trim().strip_prefix('[')?;
    if inner.starts_with('[') {
        return None;
    }
    inner.split(']').next().map(str::trim)
}

/// The line index of the first line in `scope` that assigns `key`. A TOML value that runs past its line
/// hides the lines it spans, so a line inside a multi-line string or array is never a key.
fn find_key(lines: &[String], scope: Range<usize>, key: &str, syntax: Syntax) -> Option<usize> {
    let mut index = scope.start;
    while index < scope.end {
        let line = &lines[index];
        // Frontmatter is YAML: an indented key belongs to a nested mapping, not to the top level.
        let nested = matches!(syntax, Syntax::Yaml) && line.starts_with(char::is_whitespace);
        if !nested && assigns_key(line, key, syntax) {
            return Some(index);
        }
        index = match syntax {
            Syntax::Toml => statement_end(lines, index),
            Syntax::Yaml => index + 1,
        };
    }
    None
}

/// Whether `line` assigns `key`, with the key bare or quoted as `"key"` or `'key'`, then the separator.
fn assigns_key(line: &str, key: &str, syntax: Syntax) -> bool {
    let trimmed = line.trim_start();
    let after_key = trimmed.strip_prefix(key).or_else(|| {
        ["\"", "'"].into_iter().find_map(|quote| {
            trimmed
                .strip_prefix(quote)?
                .strip_prefix(key)?
                .strip_prefix(quote)
        })
    });
    after_key.is_some_and(|rest| rest.trim_start().starts_with(syntax.separator()))
}

/// The line after the statement that starts at `index`. A key whose value runs past its line ends on the
/// line that closes the value; any other line ends on the next one.
fn statement_end(lines: &[String], index: usize) -> usize {
    let line = &lines[index];
    let Some(separator) = assignment_separator(line) else {
        return index + 1;
    };
    if value_range(line, separator + 1, Syntax::Toml).is_some() {
        return index + 1;
    }
    for last in index + 1..lines.len() {
        if value_range(&lines[index..=last].join("\n"), separator + 1, Syntax::Toml).is_some() {
            return last + 1;
        }
    }
    lines.len()
}

/// The byte index of the `=` that separates a key from its value, skipping any `=` inside a quoted key.
/// `None` for a line that starts no assignment: a blank line, a comment or a table header.
fn assignment_separator(line: &str) -> Option<usize> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') || trimmed.starts_with('[') {
        return None;
    }
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, c) in line.char_indices() {
        match quote {
            Some(_) if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            Some(open) if c == open => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '=' => return Some(index),
            None => {}
        }
    }
    None
}

fn patch_line(line: &str, key: &str, rendered: &str, syntax: Syntax) -> Result<String, String> {
    let separator = line
        .find(syntax.separator())
        .ok_or_else(|| format!("cannot find the separator of `{key}`"))?;
    let (start, end) = value_span(line, separator + 1, key, syntax)?;
    Ok(format!("{}{}{}", &line[..start], rendered, &line[end..]))
}

/// Byte range of the value that starts at `from` in `line`, for a patch of that line. An error when the
/// value is still open at the end of the line, or when it has no value there.
fn value_span(
    line: &str,
    from: usize,
    key: &str,
    syntax: Syntax,
) -> Result<(usize, usize), String> {
    match value_range(line, from, syntax) {
        None => Err(format!(
            "`{key}` spans more than one line; only single-line values are written"
        )),
        Some((start, finish)) if finish == start => {
            Err(format!("`{key}` has no value on its line"))
        }
        Some(span) => Ok(span),
    }
}

/// Byte range of the value that starts at `from` in `text`, without the whitespace around it. It ends
/// before a `#` comment and before the whitespace that precedes it, so the comment and that whitespace
/// survive the patch. `None` while the value is still open at the end of `text`: a multi-line string whose
/// closing delimiter has not come, or a bracket that is not closed. In TOML any `#` outside a string starts
/// a comment; in YAML only a `#` after whitespace does, so `c#-dev` is a value.
fn value_range(text: &str, from: usize, syntax: Syntax) -> Option<(usize, usize)> {
    let value = &text[from..];
    let lead = value.len() - value.trim_start().len();
    let rest = &value[lead..];
    // A triple-quoted value is open until its closing delimiter, whatever quotes its text holds.
    if let Some((quote, escapes)) = triple_opener(rest).filter(|_| matches!(syntax, Syntax::Toml)) {
        let start = from + lead;
        return multi_line_close(rest, quote, escapes).map(|close| (start, start + close));
    }
    let mut open_quote: Option<char> = None;
    let mut escaped = false;
    let mut in_comment = false;
    let mut depth: i32 = 0;
    let mut prev = text[..from].chars().next_back();
    let mut end = text.len();
    let mut index = from;
    while let Some(c) = text[index..].chars().next() {
        let at = index;
        index += c.len_utf8();
        if in_comment {
            // Inside brackets a comment runs to the end of its line, and its text is not part of the value.
            in_comment = c != '\n';
        } else if let Some(open) = open_quote {
            if escaped {
                escaped = false;
            } else if open == '"' && c == '\\' {
                escaped = true;
            } else if c == open {
                // In YAML a doubled `''` inside a single-quoted scalar is one escaped quote, not its end.
                if open == '\'' && matches!(syntax, Syntax::Yaml) && text[index..].starts_with('\'') {
                    index += 1;
                } else {
                    open_quote = None;
                }
            }
        } else if c == '#'
            && (matches!(syntax, Syntax::Toml) || prev.is_none_or(char::is_whitespace))
        {
            if depth > 0 {
                in_comment = true;
            } else {
                end = at;
                break;
            }
        } else if let Some((quote, escapes)) =
            triple_opener(&text[at..])
                .filter(|_| matches!(syntax, Syntax::Toml) && !prev.is_some_and(char::is_alphanumeric))
        {
            // A triple-quoted string nested in brackets or an inline table ends at its closing delimiter.
            index = at + multi_line_close(&text[at..], quote, escapes)?;
            prev = Some(char::from(quote));
            continue;
        } else {
            match c {
                '"' | '\'' if !prev.is_some_and(char::is_alphanumeric) => open_quote = Some(c),
                '[' | '{' => depth += 1,
                ']' | '}' => depth -= 1,
                _ => {}
            }
        }
        prev = Some(c);
    }
    if open_quote.is_some() || depth != 0 {
        return None;
    }
    let raw = &text[from..end];
    let start = from + (raw.len() - raw.trim_start().len());
    let finish = start + raw.trim().len();
    Some((start, finish))
}

/// The quote byte and whether its strings honour backslash escapes, when `text` starts with a triple-quoted
/// opener. A basic multi-line string (`"""`) has escapes; a literal one (`'''`) has none.
fn triple_opener(text: &str) -> Option<(u8, bool)> {
    [("\"\"\"", b'"', true), ("'''", b'\'', false)]
        .into_iter()
        .find(|(opener, _, _)| text.starts_with(opener))
        .map(|(_, quote, escapes)| (quote, escapes))
}

/// Byte offset just past the closing delimiter of the multi-line string that `rest` opens with three `quote`
/// bytes. A basic string (`escapes`) honours backslash escapes; a literal string has none. The closing
/// delimiter is the last three quotes of a run, so up to two quotes may sit before it.
fn multi_line_close(rest: &str, quote: u8, escapes: bool) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut index = 3;
    while index < bytes.len() {
        let byte = bytes[index];
        if escapes && byte == b'\\' {
            index += 2;
        } else if byte == quote {
            let run = bytes[index..].iter().take_while(|&&b| b == quote).count();
            if run >= 3 {
                return Some(index + run);
            }
            index += run;
        } else {
            index += 1;
        }
    }
    None
}

const MAX_SYMLINK_HOPS: usize = 40;

/// The file a write lands in: a symbolic link is followed to its target, and a target that does not exist
/// yet is created there, so the link itself is never replaced.
fn write_target(path: &Path) -> Result<PathBuf, String> {
    let mut target = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        if !fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Ok(target);
        }
        let link = fs::read_link(&target)
            .map_err(|error| format!("cannot read {}: {error}", target.display()))?;
        target = match target.parent() {
            Some(parent) => parent.join(link),
            None => link,
        };
    }
    Err(format!("too many symbolic links at {}", path.display()))
}

fn write_atomic(path: &Path, contents: &str) -> Result<(), String> {
    if path.exists() {
        OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    }
    // A symlink is replaced at its target, so the link itself stays a link.
    let path = write_target(path)?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create directory {}: {error}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("{} has no file name", path.display()))?;
    let mut temp_name = OsString::from(".");
    temp_name.push(file_name);
    temp_name.push(format!(
        ".{}.{}.frank-tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let temp = path.with_file_name(temp_name);
    let result = write_then_rename(&temp, &path, contents);
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn write_then_rename(temp: &Path, path: &Path, contents: &str) -> Result<(), String> {
    let mut file =
        File::create(temp).map_err(|error| format!("cannot write {}: {error}", temp.display()))?;
    file.write_all(contents.as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", temp.display()))?;
    file.sync_all()
        .map_err(|error| format!("cannot sync {}: {error}", temp.display()))?;
    drop(file);
    if path.exists() {
        let mode = fs::metadata(path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?
            .permissions();
        fs::set_permissions(temp, mode)
            .map_err(|error| format!("cannot set permissions on {}: {error}", temp.display()))?;
    }
    fs::rename(temp, path)
        .map_err(|error| format!("cannot replace {}: {error}", path.display()))?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| format!("cannot sync directory {}: {error}", parent.display()))?;
    }
    Ok(())
}


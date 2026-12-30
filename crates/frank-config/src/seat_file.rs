//! One seat's `agent.md` frontmatter: its `model` list, and one key of it written in place.
//! The writer replaces only the lines of the key it names, so the author's other keys and comments keep their text.

use std::path::{Path, PathBuf};

use crate::model_row;

/// The lines of `text` and the index of its closing `---` line; the opening `---` is line 0.
fn frontmatter_lines(text: &str) -> Result<(Vec<String>, usize), String> {
    let lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    if lines.first().map(|line| line.trim_end()) != Some("---") {
        return Err("the seat file has no `---` frontmatter block".to_owned());
    }
    let close = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| line.trim_end() == "---")
        .map(|(index, _)| index)
        .ok_or("frontmatter has no closing `---` line")?;
    Ok((lines, close))
}

/// The `model` entries of a seat file, in order: a YAML list, or a comma string, as the loader reads them.
pub fn read_models(text: &str) -> Result<Vec<String>, String> {
    let (lines, close) = frontmatter_lines(text)?;
    let yaml = lines[1..close].join("\n");
    let fields: serde_yaml::Value = serde_yaml::from_str(&yaml)
        .map_err(|error| format!("invalid frontmatter YAML: {error}"))?;
    let entries: Vec<String> = match fields.get("model") {
        Some(serde_yaml::Value::Sequence(items)) => items
            .iter()
            .filter_map(serde_yaml::Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(serde_yaml::Value::String(text)) => text.split(',').map(str::to_owned).collect(),
        _ => Vec::new(),
    };
    Ok(entries
        .iter()
        .map(|entry| entry.trim().to_owned())
        .filter(|entry| !entry.is_empty())
        .collect())
}

/// The `name` the frontmatter of a seat file gives, which the loader keys a flat agent file by.
pub fn read_name(text: &str) -> Result<String, String> {
    let (lines, close) = frontmatter_lines(text)?;
    let yaml = lines[1..close].join("\n");
    let fields: serde_yaml::Value = serde_yaml::from_str(&yaml)
        .map_err(|error| format!("invalid frontmatter YAML: {error}"))?;
    fields
        .get("name")
        .and_then(serde_yaml::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "the seat file has no `name` in its frontmatter".to_owned())
}

/// `text` with the frontmatter key `key` set to the scalar `value`. The spacing before the value, the
/// comment on the key's line and the line end stay.
pub fn set_scalar(text: &str, key: &str, value: &str) -> Result<String, String> {
    let old_value = scalar_value(text, key)?;
    let next = replace_key(text, key, |old| {
        let before = split_comment(key_rest(old, key)).0;
        let spacing = &before[..before.len() - before.trim_start().len()];
        let spacing = if before.trim().is_empty() || spacing.is_empty() {
            " "
        } else {
            spacing
        };
        vec![format!("{key}:{spacing}{value}{}", key_comment(old, key))]
    })?;
    if old_value.as_deref() == Some(value.trim()) {
        Ok(next)
    } else {
        drop_why(&next, key)
    }
}

/// `text` with the reason line `why` right above the frontmatter key `key`, in place of an earlier
/// reason there. Every other line stays.
pub fn set_why(text: &str, key: &str, why: &str) -> Result<String, String> {
    let (lines, close) = frontmatter_lines(text)?;
    let at = key_at(&lines, close, key)
        .ok_or_else(|| format!("the seat file sets no `{key}`, so a reason has no place there"))?;
    let above: String = lines[1..at].iter().map(|line| format!("{line}\n")).collect();
    let eol = if lines[at].ends_with('\r') { "\r" } else { "" };
    let above = model_row::with_why(&above, &format!("{why}{eol}"));
    Ok(format!("{}\n{above}{}", lines[0], lines[at..].join("\n")))
}

/// The line of the frontmatter that sets the top-level `key`, or none.
fn key_at(lines: &[String], close: usize, key: &str) -> Option<usize> {
    let prefix = format!("{key}:");
    lines[1..close]
        .iter()
        .position(|line| line.starts_with(&prefix))
        .map(|offset| offset + 1)
}

/// `text` with the reason line above the frontmatter key `key` taken out. A text with no such key, or a
/// key with no reason line above it, comes back unchanged.
fn drop_why(text: &str, key: &str) -> Result<String, String> {
    let (lines, close) = frontmatter_lines(text)?;
    let Some(at) = key_at(&lines, close, key) else {
        return Ok(text.to_owned());
    };
    let above: String = lines[1..at].iter().map(|line| format!("{line}\n")).collect();
    let above = model_row::without_why(&above);
    Ok(format!("{}\n{above}{}", lines[0], lines[at..].join("\n")))
}

/// `text` with the frontmatter key `key` set to a block list of `items`. The comment on the key's line
/// stays, and each entry that is kept takes its comments with it, on its line and above it. A removed
/// entry's comments go with it.
pub fn set_list(text: &str, key: &str, items: &[String]) -> Result<String, String> {
    let old_items = list_values(text, key)?;
    let next = replace_key(text, key, |old| {
        let (mut entries, rest) = old_entries(old, key);
        let indent = entries.first().map_or_else(
            || "  ".to_owned(),
            |entry| entry.line[..entry.line.len() - entry.line.trim_start().len()].to_owned(),
        );
        let mut block = vec![format!("{key}:{}", key_comment(old, key))];
        for item in items {
            match entries.iter().position(|entry| entry.value == *item) {
                Some(at) => {
                    let entry = entries.remove(at);
                    block.extend(entry.lead);
                    block.push(entry.line);
                }
                None => block.push(format!("{indent}- \"{item}\"")),
            }
        }
        if rest.iter().any(|line| !line.trim().is_empty()) {
            block.extend(rest);
        }
        block
    })?;
    if old_items.as_slice() == items {
        Ok(next)
    } else {
        drop_why(&next, key)
    }
}

/// What follows `key:` on the key line that opens the block `old`, or empty.
fn key_rest<'a>(old: &'a [String], key: &str) -> &'a str {
    old.first()
        .and_then(|line| line.strip_prefix(key)?.strip_prefix(':'))
        .unwrap_or("")
}

/// The end of the key line that opens the block `old`: its comment with the spacing before it, or else its
/// trailing white space, such as a CRLF file's `\r`.
fn key_comment<'a>(old: &'a [String], key: &str) -> &'a str {
    let rest = key_rest(old, key);
    let comment = split_comment(rest).1;
    if comment.is_empty() {
        &rest[rest.trim_end().len()..]
    } else {
        comment
    }
}

/// One entry of the list a key already holds: its value, the comment and blank lines above it, and the
/// block line it is written back as.
struct OldEntry {
    value: String,
    lead: Vec<String>,
    line: String,
}

/// The entries of the block `old` of `key` (its line, then the lines under it), and the comment and blank
/// lines after the last of them. A block list keeps each entry's line; an entry of a wrapped flow list
/// becomes a block line, and the comment of its line goes on the last entry there.
fn old_entries(old: &[String], key: &str) -> (Vec<OldEntry>, Vec<String>) {
    let mut entries = Vec::new();
    let mut lead = Vec::new();
    let Some((header, body)) = old.split_first() else {
        return (entries, lead);
    };
    let header = header
        .strip_prefix(key)
        .and_then(|rest| rest.strip_prefix(':'))
        .map_or("", |rest| split_comment(rest).0.trim());
    let flow = header.starts_with('[')
        || header.is_empty()
            && body
                .iter()
                .map(|line| line.trim_start())
                .find(|line| !line.is_empty() && !line.starts_with('#'))
                .is_some_and(|line| line.starts_with('['));
    for line in body {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            lead.push(line.clone());
        } else if flow {
            let (code, comment) = split_flow_comment(line);
            let before = entries.len();
            for piece in code.split(',') {
                let parsed = serde_yaml::from_str::<serde_yaml::Value>(flow_core(piece));
                if let Some(value) = parsed.ok().as_ref().and_then(serde_yaml::Value::as_str) {
                    let value = value.trim().to_owned();
                    entries.push(OldEntry {
                        line: format!("  - \"{value}\""),
                        value,
                        lead: std::mem::take(&mut lead),
                    });
                }
            }
            if !comment.is_empty() {
                match entries[before..].last_mut() {
                    Some(entry) => entry.line.push_str(comment),
                    None => lead.push(format!("  {}", comment.trim_start())),
                }
            }
        } else if let Some(value) = item_value(line) {
            entries.push(OldEntry {
                value,
                lead: std::mem::take(&mut lead),
                line: line.clone(),
            });
        }
    }
    (entries, lead)
}

/// `text` with each `model` entry equal to `old` set to `new`; the other entries and every comment keep
/// their text, except the reason line above `model`, which goes when the value changes. `text` comes back
/// unchanged when no entry equals `old`.
pub fn replace_model(text: &str, old: &str, new: &str) -> Result<String, String> {
    let models = read_models(text)?;
    if !models.iter().any(|entry| entry == old) {
        return Ok(text.to_owned());
    }
    let next = rewrite_models(text, models, old, new)?;
    if old == new {
        Ok(next)
    } else {
        drop_why(&next, "model")
    }
}

/// `text` with each entry of its `models` equal to `old` written as `new`, in the form `model` has there.
fn rewrite_models(
    text: &str,
    models: Vec<String>,
    old: &str,
    new: &str,
) -> Result<String, String> {
    let (mut lines, close) = frontmatter_lines(text)?;
    let key = lines[1..close]
        .iter()
        .position(|line| line.starts_with("model:"))
        .map(|offset| offset + 1);
    let expected = models.iter().filter(|entry| *entry == old).count();
    if let Some(key) = key
        && let Some((value, comment)) = scalar_model(&lines[key])
        && value == old
    {
        lines[key] = format!("model: \"{new}\"{comment}");
        return Ok(lines.join("\n"));
    }
    if let Some(key) = key
        && !is_block_header(&lines[key])
        && let Some((line, count)) = inline_chain(&lines[key], old, new)
        && count == expected
    {
        lines[key] = line;
        return Ok(lines.join("\n"));
    }
    if let Some(key) = key
        && let Some(end) = flow_close(&lines, key, close)?.filter(|&end| end > key)
    {
        let mut rewritten = 0;
        for line in &mut lines[key..=end] {
            let (next, count) = rewrite_flow_line(line, old, new);
            *line = next;
            rewritten += count;
        }
        if rewritten != expected {
            return Err(format!(
                "wrapped model list rewrote {rewritten} of {expected} entries equal to {old}"
            ));
        }
        return Ok(lines.join("\n"));
    }
    match key {
        Some(key) if is_block_header(&lines[key]) => {
            let end = block_end(&lines, key, close)?;
            let mut rewritten = 0;
            for line in &mut lines[key + 1..end] {
                if item_value(line).as_deref() == Some(old) {
                    let indent = line.len() - line.trim_start().len();
                    let comment = split_comment(line.as_str()).1;
                    *line = format!("{}- \"{new}\"{comment}", &line[..indent]);
                    rewritten += 1;
                }
            }
            if rewritten != expected {
                return Err(format!(
                    "model block rewrote {rewritten} of {expected} entries equal to {old}"
                ));
            }
            Ok(lines.join("\n"))
        }
        _ => {
            let items: Vec<String> = models
                .into_iter()
                .map(|entry| if entry == old { new.to_owned() } else { entry })
                .collect();
            set_list(text, "model", &items)
        }
    }
}

/// The value of a one-line `model:` scalar and the comment after it (from ` #` on, or empty). `None` for a
/// block, a flow list or a comma list, which `inline_chain` or the block rewrite handles.
fn scalar_model(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("model:")?;
    let parsed: serde_yaml::Value = serde_yaml::from_str(rest).ok()?;
    let value = parsed.as_str()?.trim();
    if value.contains(',') {
        return None;
    }
    let (_, comment) = split_comment(rest);
    Some((value.to_owned(), comment.to_owned()))
}

/// The index of the `#` that starts the comment of `line`, or its length. A `#` or a bracket inside a quoted
/// scalar is text. `quote` and `depth` carry the open quote and the open `[` count from one line to the next.
fn scan(line: &str, quote: &mut Option<char>, depth: &mut usize) -> usize {
    let mut chars = line.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        match (*quote, c) {
            (Some('"'), '\\') => {
                chars.next();
            }
            // `''` inside single quotes is one quote character, not the end of the scalar.
            (Some('\''), '\'') if chars.next_if(|&(_, next)| next == '\'').is_some() => {}
            (Some(open), _) => {
                if c == open {
                    *quote = None;
                }
            }
            (None, '#') if index == 0 || line[..index].ends_with(char::is_whitespace) => {
                return index;
            }
            (None, '"' | '\'') => {
                // A quote opens a scalar only where one can start; elsewhere it is text, as in `it's`.
                let before = line[..index].trim();
                if before.is_empty()
                    || before == "-"
                    || *depth > 0 && before.ends_with(['[', '{', ',', ':'])
                {
                    *quote = Some(c);
                }
            }
            (None, '[') => *depth += 1,
            (None, ']') => *depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    line.len()
}

/// `rest` split at its comment: the value before it, and the comment with the whitespace before its `#`, or an
/// empty comment. Any amount of spacing before the `#` counts.
fn split_comment(rest: &str) -> (&str, &str) {
    split_at_comment(rest, 0)
}

/// [`split_comment`] for a line inside a flow list, where a quoted entry may follow a comma.
fn split_flow_comment(line: &str) -> (&str, &str) {
    split_at_comment(line, 1)
}

fn split_at_comment(rest: &str, mut depth: usize) -> (&str, &str) {
    let at = scan(rest, &mut None, &mut depth);
    if at == rest.len() {
        return (rest, "");
    }
    rest.split_at(rest[..at].trim_end().len())
}

/// True for a `model:` line with no value before its comment: its entries are on the lines under it.
fn is_block_header(line: &str) -> bool {
    line.strip_prefix("model:")
        .is_some_and(|rest| split_comment(rest).0.trim().is_empty())
}

/// The `model:` line rewritten when its value is one flow list (`[a, "@b"]`), one comma chain (`a, "@b"`) or one
/// quoted comma chain (`"a, @b"`): each entry equal to `old` becomes `new`, and the rest of the line stays,
/// comment included. Also returns how many entries it rewrote. `None` for any other line, such as a flow list
/// that runs onto the next line.
fn inline_chain(line: &str, old: &str, new: &str) -> Option<(String, usize)> {
    let rest = line.strip_prefix("model:")?;
    let (value, comment) = split_comment(rest);
    let body = value.trim();
    let flow = body.starts_with('[');
    // A quoted chain is split on its decoded text, so a comma inside the quotes is the chain's own.
    let decoded = if body.starts_with(['"', '\'']) {
        let parsed: serde_yaml::Value = serde_yaml::from_str(body).ok()?;
        Some(parsed.as_str()?.to_owned())
    } else {
        None
    };
    let quoted = decoded.is_some();
    let inner = match &decoded {
        Some(text) => text.as_str(),
        None if flow => body.strip_prefix('[')?.strip_suffix(']')?,
        None => body,
    };
    if inner.contains(['[', ']']) {
        return None;
    }
    let mut count = 0;
    let entries: Vec<String> = inner
        .split(',')
        .map(|piece| {
            let text = piece.trim();
            let entry = if flow {
                serde_yaml::from_str::<serde_yaml::Value>(text)
                    .ok()
                    .and_then(|value| value.as_str().map(|entry| entry.trim().to_owned()))
            } else {
                Some(text.to_owned())
            };
            if entry.as_deref() != Some(old) {
                return piece.to_owned();
            }
            count += 1;
            let lead = &piece[..piece.len() - piece.trim_start().len()];
            let trail = &piece[lead.len() + text.len()..];
            let item = if flow { format!("\"{new}\"") } else { new.to_owned() };
            format!("{lead}{item}{trail}")
        })
        .collect();
    let joined = entries.join(",");
    let lead = &value[..value.len() - value.trim_start().len()];
    let trail = &value[value.trim_end().len()..];
    let body = if flow {
        format!("[{joined}]")
    } else if quoted {
        format!("\"{joined}\"")
    } else {
        joined
    };
    Some((format!("model:{lead}{body}{trail}{comment}"), count))
}

/// `line` (a line of a wrapped flow list, or its `model:` header) with each entry equal to `old` set to `new`.
/// The brackets, the spacing and the comment keep their text. Also returns how many entries it rewrote.
fn rewrite_flow_line(line: &str, old: &str, new: &str) -> (String, usize) {
    let (prefix, body) = match line.strip_prefix("model:") {
        Some(rest) => ("model:", rest),
        None => ("", line),
    };
    let (value, comment) = split_flow_comment(body);
    let mut count = 0;
    let pieces: Vec<String> = value
        .split(',')
        .map(|piece| match rewrite_flow_piece(piece, old, new) {
            Some(next) => {
                count += 1;
                next
            }
            None => piece.to_owned(),
        })
        .collect();
    (format!("{prefix}{}{comment}", pieces.join(",")), count)
}

/// One comma-separated `piece` of a flow list with its entry set to `new` when the entry equals `old`; `None`
/// when it does not. The `[` or `]` around the entry and the spacing around it stay.
fn rewrite_flow_piece(piece: &str, old: &str, new: &str) -> Option<String> {
    let core = flow_core(piece);
    let entry = serde_yaml::from_str::<serde_yaml::Value>(core).ok()?;
    if entry.as_str()?.trim() != old {
        return None;
    }
    let at = piece.find(core)?;
    Some(format!("{}\"{new}\"{}", &piece[..at], &piece[at + core.len()..]))
}

/// A comma-separated `piece` of a flow list without the brackets and spacing around its entry.
fn flow_core(piece: &str) -> &str {
    piece
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim()
}

/// The value of a `- item` line as the YAML parser reads it, trimmed as `read_models` trims it, or `None`
/// for another line. Quotes and a trailing comment are the parser's to strip, so a value that keeps a
/// quote character is not taken for the one without it.
fn item_value(line: &str) -> Option<String> {
    let item = line.trim_start().strip_prefix("- ")?;
    let value: serde_yaml::Value = serde_yaml::from_str(item).ok()?;
    value.as_str().map(|value| value.trim().to_owned())
}

/// The index of the line that closes the flow list of the top-level key at `key`, whose `[` is on the key line
/// or on the first line under it that is not blank or a comment. `None` when the key holds no flow list.
fn flow_close(lines: &[String], key: usize, close: usize) -> Result<Option<usize>, String> {
    let Some((name, rest)) = lines[key].split_once(':') else {
        return Ok(None);
    };
    let header = split_comment(rest).0.trim();
    let (open, first) = if header.starts_with('[') {
        (key, rest)
    } else if header.is_empty() {
        let under = (key + 1..close).find(|&index| {
            let line = lines[index].trim_start();
            !line.is_empty() && !line.starts_with('#')
        });
        match under {
            Some(index) if lines[index].trim_start().starts_with('[') => {
                (index, lines[index].as_str())
            }
            _ => return Ok(None),
        }
    } else {
        return Ok(None);
    };
    let (mut quote, mut depth) = (None, 0);
    for index in open..close {
        let line = if index == open { first } else { &lines[index] };
        scan(line, &mut quote, &mut depth);
        if depth == 0 {
            return Ok(Some(index));
        }
    }
    Err(format!("the `{name}` list has no closing `]`"))
}

/// The index just past the lines of the top-level key at `key`. A flow list ends on the line of its closing
/// `]`, at any indent. Any other value takes its indented and `-` lines, and the blank and comment lines
/// before the last of them. Blank and comment lines after the last such line belong to what follows the key,
/// so they stay.
fn block_end(lines: &[String], key: usize, close: usize) -> Result<usize, String> {
    if let Some(end) = flow_close(lines, key, close)? {
        return Ok(end + 1);
    }
    // In a `|` or `>` scalar an indented `#` line is the value's own text, not a comment.
    let literal = lines[key]
        .split_once(':')
        .is_some_and(|(_, rest)| rest.trim_start().starts_with(['|', '>']));
    let mut end = key + 1;
    let mut probe = key + 1;
    while probe < close {
        let line = &lines[probe];
        let comment = if literal { line } else { line.trim_start() }.starts_with('#');
        // Blank is tested first: a line of white space, such as a CRLF file's `\r`, also starts with it.
        if line.trim().is_empty() || comment {
            probe += 1;
        } else if line.starts_with(char::is_whitespace) || line.starts_with('-') {
            probe += 1;
            end = probe;
        } else {
            break;
        }
    }
    Ok(end)
}

/// The value of the scalar `key` in `text`, as written and trimmed, or none when the frontmatter does not set it.
fn scalar_value(text: &str, key: &str) -> Result<Option<String>, String> {
    let (lines, close) = frontmatter_lines(text)?;
    Ok(key_at(&lines, close, key)
        .map(|at| split_comment(key_rest(&lines[at..], key)).0.trim().to_owned()))
}

/// The values of the entries of the block list `key` in `text`; none when the frontmatter does not set it.
fn list_values(text: &str, key: &str) -> Result<Vec<String>, String> {
    let (lines, close) = frontmatter_lines(text)?;
    let Some(at) = key_at(&lines, close, key) else {
        return Ok(Vec::new());
    };
    let end = block_end(&lines, at, close)?;
    Ok(old_entries(&lines[at..end], key).0.into_iter().map(|entry| entry.value).collect())
}

/// `text` with the lines of top-level `key` (its line, then the block lines under it) replaced by what
/// `block` makes of them. A key the frontmatter does not set has no old lines, and takes the new ones as its
/// first lines. The new lines end in CRLF when the key's line, or for a new key the opening `---`, does.
fn replace_key(
    text: &str,
    key: &str,
    block: impl FnOnce(&[String]) -> Vec<String>,
) -> Result<String, String> {
    let (mut lines, close) = frontmatter_lines(text)?;
    let prefix = format!("{key}:");
    let found = lines[1..close]
        .iter()
        .position(|line| line.starts_with(&prefix));
    let (start, end, eol_line) = match found {
        Some(offset) => {
            let start = offset + 1;
            (start, block_end(&lines, start, close)?, start)
        }
        None => (1, 1, 0),
    };
    let crlf = lines[eol_line].ends_with('\r');
    let mut next = block(&lines[start..end]);
    if crlf {
        for line in next.iter_mut().filter(|line| !line.ends_with('\r')) {
            line.push('\r');
        }
    }
    lines.splice(start..end, next);
    Ok(lines.join("\n"))
}

/// `text` (a role.toml) with the key `key` set to `value`, a string or a list of strings. The key's
/// trailing comment stays on its line; the other keys, comments and formatting keep their text.
pub fn set_role_key(text: &str, key: &str, value: &toml::Value) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|error| format!("invalid role.toml: {error}"))?;
    let slot = doc
        .as_table_mut()
        .get_mut(key)
        .and_then(|item| item.as_value_mut())
        .ok_or_else(|| format!("role.toml has no `{key}` value to set"))?;
    let decor = slot.decor().clone();
    let mut next = match value {
        toml::Value::String(text) => toml_edit::Value::from(text.as_str()),
        toml::Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                let text = item
                    .as_str()
                    .ok_or_else(|| format!("`{key}` takes only strings"))?;
                array.push(text);
            }
            toml_edit::Value::Array(array)
        }
        _ => return Err(format!("`{key}` must be a string or a list of strings")),
    };
    *next.decor_mut() = decor;
    *slot = next;
    Ok(doc.to_string())
}

/// Writes `text` to `path` durably, by publishing a complete file in place of the old one.
pub fn write_seat(path: &Path, text: &str) -> Result<(), String> {
    frank_fs::durable_write::durable_write(path, text.as_bytes())
        .map_err(|error| format!("cannot write {}: {error:#}", path.display()))
}

/// Writes `text` to `path` durably, after copying the old file to `<name>.bak-<unix seconds>`.
/// Returns the backup path, or `None` when the file did not exist.
pub fn write_with_backup(path: &Path, text: &str) -> Result<Option<PathBuf>, String> {
    let backup = model_row::backup(path)?;
    write_seat(path, text)?;
    Ok(backup)
}

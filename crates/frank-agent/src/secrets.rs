//! Secret obfuscation (L2): the values of configured secrets and credential-shaped tokens are
//! replaced with a deterministic `$$HASH:hint$$` placeholder as a message enters the transcript.
//! The provider, the context and the session file therefore hold the placeholder, never the value,
//! and a placeholder the model passes back in a tool call's arguments is turned back into its
//! value before the tool runs.
//!
//! Values come from two sources: the ones the caller passes (the process environment) and the
//! project's env files (`.env`, `.env.*` but not `.env.example`, in the session's directory only),
//! re-checked at each masking so a file written mid-session is covered. A value once seen is kept.
//!
//! The rule set and the lengths come from settings, and the caller supplies the path of the
//! per-install key. The placeholder base is an HMAC of the value under that key, so a transcript
//! reader cannot dictionary-hash a placeholder back to its secret.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use frank_types::{JsonObject, Message, ToolResultMessage, UserContent, UserMessageContent};
use hmac::{Hmac, Mac};
use regex::{Captures, Regex};
use serde_json::Value;
use sha2::Sha256;

use crate::safety_gate::shared_regex;

/// Characters of the placeholder base: ~62 bits of the keyed digest, enough that two unrelated
/// secrets do not share a base.
pub const HASH_LEN: usize = 12;
/// Cap on a friendly label, so a placeholder stays short.
pub const MAX_LABEL_LEN: usize = 32;
/// Bytes read of one env file.
const MAX_ENV_FILE_BYTES: u64 = 64 * 1024;
/// Words of a name that hold a fragment only by their spelling, as `AUTHOR` holds `AUTH`.
const ORDINARY_WORDS: [&str; 6] = [
    "author", "authors", "keyboard", "monkey", "compass", "bypass",
];

/// One regex the caller wants masked, with the label its placeholder carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretPattern {
    pub label: Option<String>,
    pub regex: String,
}

/// A pattern's regex, shared with every session that holds the same text (see `shared_regex`).
/// `deferred` compiles it on the first match; `compiled` compiles it when the session is built.
struct LazyRegex {
    text: String,
    re: OnceLock<Arc<Regex>>,
}

impl LazyRegex {
    fn deferred(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            re: OnceLock::new(),
        }
    }

    fn compiled(text: &str) -> Result<Self, regex::Error> {
        let re = shared_regex(text)?;
        Ok(Self {
            text: text.to_owned(),
            re: OnceLock::from(re),
        })
    }

    /// The regex. A built-in pattern ships with the binary, so one that does not compile is a
    /// defect in the shipped asset and fails the first turn that masks with it.
    fn get(&self) -> &Regex {
        self.re
            .get_or_init(|| shared_regex(&self.text).expect("a built-in secret pattern compiles"))
    }
}

struct Rule {
    regex: LazyRegex,
    label: Option<String>,
}

/// The literal values to mask, longest first, and the env files that add to them.
struct Plain {
    values: Vec<String>,
    files: Option<EnvFiles>,
}

/// The env files of one directory, with what was last seen of them, so an unchanged project costs
/// only a `stat` of the directory and of each file.
struct EnvFiles {
    dir: PathBuf,
    /// Lowercase, as `sensitive_name` takes them.
    names: Vec<String>,
    min_length: usize,
    listed: Option<SystemTime>,
    files: Vec<(PathBuf, Option<FileStamp>)>,
}

type FileStamp = (Option<SystemTime>, u64);

impl EnvFiles {
    /// The secret values of every file that changed since the last call. The directory is listed
    /// again only when its mtime moved, and a file is read again only when its mtime or length did.
    fn changed_values(&mut self) -> Vec<String> {
        let listed = std::fs::metadata(&self.dir)
            .and_then(|meta| meta.modified())
            .ok();
        if listed != self.listed
            && let Ok(entries) = std::fs::read_dir(&self.dir)
        {
            let files = entries
                .filter_map(Result::ok)
                .filter(|entry| is_env_file_name(&entry.file_name().to_string_lossy()))
                .map(|entry| {
                    let path = entry.path();
                    let stamp = self
                        .files
                        .iter()
                        .find(|(held, _)| *held == path)
                        .and_then(|(_, stamp)| *stamp);
                    (path, stamp)
                })
                .collect();
            self.files = files;
            self.listed = listed;
        }
        let mut pairs = Vec::new();
        for (path, stamp) in &mut self.files {
            // Only a regular file is opened: opening a FIFO would block.
            let Some(meta) = std::fs::metadata(&*path).ok().filter(|meta| meta.is_file()) else {
                *stamp = None;
                continue;
            };
            let seen = Some((meta.modified().ok(), meta.len()));
            if *stamp == seen {
                continue;
            }
            let mut bytes = Vec::new();
            let read = std::fs::File::open(&*path)
                .and_then(|file| file.take(MAX_ENV_FILE_BYTES).read_to_end(&mut bytes));
            // A file that cannot be read keeps its old stamp, so the next call tries again.
            if read.is_ok() {
                parse_env(&String::from_utf8_lossy(&bytes), &self.names, &mut pairs);
                *stamp = seen;
            }
        }
        if pairs.is_empty() {
            return Vec::new();
        }
        env_values(&self.names, self.min_length, pairs.into_iter())
    }
}

fn is_env_file_name(name: &str) -> bool {
    name == ".env" || (name.starts_with(".env.") && name != ".env.example")
}

/// The `NAME=VALUE` pairs of an env file. A quoted value may span lines; it is pushed whole and
/// line by line, since a tool that numbers lines never prints it whole. Only a secret-looking line
/// is pushed alone (see `push_value`). A double-quoted value with escapes is pushed both as written
/// and decoded.
fn parse_env(text: &str, fragments: &[String], pairs: &mut Vec<(String, String)>) {
    let mut rest = text;
    while !rest.is_empty() {
        let (line, after) = rest.split_once('\n').unwrap_or((rest, ""));
        let current = rest;
        rest = after;
        if line.trim_start().starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let name = name.strip_prefix("export ").unwrap_or(name).trim();
        let start = current[line.len() - value.len()..].trim_start_matches([' ', '\t']);
        let quote = start.chars().next().filter(|c| matches!(c, '"' | '\''));
        let quoted = quote.and_then(|quote| {
            let body = &start[1..];
            closing_quote(body, quote).map(|end| (quote, &body[..end], &body[end + 1..]))
        });
        let Some((quote, body, tail)) = quoted else {
            let value = value.trim_start_matches([' ', '\t', '"', '\'']);
            let end = [" #", "\t#"]
                .iter()
                .filter_map(|mark| line[line.len() - value.len() - 1..].find(mark))
                .min()
                .map_or(value.len(), |at| at.saturating_sub(1));
            pairs.push((name.to_owned(), value[..end].trim().to_owned()));
            continue;
        };
        rest = tail.split_once('\n').map_or("", |(_, after)| after);
        push_value(name, body, fragments, pairs);
        if quote == '"' && body.contains('\\') {
            push_value(name, &decode_escapes(body), fragments, pairs);
        }
    }
}

/// Pushes `value` whole, and each line of a multi-line one that is secret on its own: any line
/// without whitespace (a base64 or PEM body line, a URL, a token), and a line with whitespace only
/// under a sensitive key (`key: value`, `key=value`). A `-----` PEM marker is skipped: every key of
/// that type shares it.
fn push_value(name: &str, value: &str, fragments: &[String], pairs: &mut Vec<(String, String)>) {
    pairs.push((name.to_owned(), value.to_owned()));
    if value.contains('\n') {
        pairs.extend(
            value
                .lines()
                .filter(|line| {
                    let line = line.trim();
                    !line.starts_with("-----")
                        && (!line.contains(char::is_whitespace)
                            || line
                                .split_once([':', '='])
                                .is_some_and(|(key, _)| sensitive_name(key, fragments)))
                })
                .map(|line| (name.to_owned(), line.to_owned())),
        );
    }
}

/// True when `name` contains one of `fragments` (lowercase), whatever its case, not counting a
/// match inside one of `ORDINARY_WORDS` that is not itself a fragment.
fn sensitive_name(name: &str, fragments: &[String]) -> bool {
    let name = name.to_lowercase();
    let kept: String = name
        .split_inclusive(|c: char| !c.is_alphanumeric())
        .map(|piece| {
            // An ordinary word is dropped, its separator stays: a fragment may span separators.
            let word = piece.trim_end_matches(|c: char| !c.is_alphanumeric());
            if ORDINARY_WORDS.contains(&word) && !fragments.iter().any(|f| f == word) {
                &piece[word.len()..]
            } else {
                piece
            }
        })
        .collect();
    fragments
        .iter()
        .any(|fragment| kept.contains(fragment.as_str()))
}

/// The byte offset of the quote that closes `body`; inside double quotes a backslash escapes.
fn closing_quote(body: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    body.char_indices()
        .find(|&(_, c)| {
            let closes = c == quote && !escaped;
            escaped = quote == '"' && c == '\\' && !escaped;
            closes
        })
        .map(|(at, _)| at)
}

fn decode_escapes(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some(next @ ('"' | '\\')) => out.push(next),
            Some(next) => out.extend(['\\', next]),
            None => out.push('\\'),
        }
    }
    out
}

/// The masking rules, the key that makes each placeholder deterministic, and the placeholders
/// already handed out. One instance covers one session: it is the only map from a placeholder
/// back to its value.
pub struct Secrets {
    /// Locked before `placeholders`, never after it.
    plain: Mutex<Plain>,
    /// True when there are values to mask or env files that may bring some.
    has_plain: bool,
    rules: Vec<Rule>,
    key: [u8; 32],
    placeholders: Mutex<BTreeMap<String, String>>,
}

impl Secrets {
    /// Builds the rule set. Plain values shorter than `min_length` are dropped, as obfuscating
    /// them would redact ordinary short words. A configured pattern that does not compile is an
    /// error naming its label; a built-in pattern compiles on its first match.
    pub fn new(
        values: &[String],
        built_in: &[SecretPattern],
        patterns: &[SecretPattern],
        min_length: usize,
        key: [u8; 32],
    ) -> Result<Self> {
        let mut plain: Vec<String> = values
            .iter()
            .filter(|value| value.chars().count() >= min_length)
            .cloned()
            .collect();
        sort_longest_first(&mut plain);
        let mut rules = Vec::with_capacity(built_in.len() + patterns.len());
        for pattern in built_in {
            rules.push(Rule {
                regex: LazyRegex::deferred(&pattern.regex),
                label: pattern.label.clone(),
            });
        }
        for pattern in patterns {
            let regex = LazyRegex::compiled(&pattern.regex).with_context(|| {
                format!(
                    "secrets: pattern {} is not a valid regex",
                    pattern.label.as_deref().unwrap_or(pattern.regex.as_str())
                )
            })?;
            rules.push(Rule {
                regex,
                label: pattern.label.clone(),
            });
        }
        let secrets = Self {
            has_plain: !plain.is_empty(),
            plain: Mutex::new(Plain {
                values: plain,
                files: None,
            }),
            rules,
            key,
            placeholders: Mutex::new(BTreeMap::new()),
        };
        secrets.register_plain_values(values, min_length);
        Ok(secrets)
    }

    /// Adds the env files of `dir` as a second source of values: the variables whose name
    /// contains one of `names`, filtered as `env_values` filters the process environment.
    pub fn with_env_files(mut self, dir: &Path, names: &[String], min_length: usize) -> Self {
        self.has_plain = true;
        self.plain
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .files = Some(EnvFiles {
            dir: dir.to_owned(),
            names: names.iter().map(|name| name.to_lowercase()).collect(),
            min_length,
            listed: None,
            files: Vec::new(),
        });
        drop(self.refreshed_plain());
        self
    }

    /// The plain values, after adding any an env file gained. Each new one gets its placeholder
    /// registered, as `new` does.
    fn refreshed_plain(&self) -> MutexGuard<'_, Plain> {
        let mut plain = self
            .plain
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(files) = plain.files.as_mut() else {
            return plain;
        };
        let mut found = files.changed_values();
        found.retain(|value| !plain.values.contains(value));
        if !found.is_empty() {
            let mut placeholders = self.lock();
            for value in &found {
                self.token(value, None, &mut placeholders);
            }
            plain.values.append(&mut found);
            sort_longest_first(&mut plain.values);
        }
        plain
    }

    /// True when no rule can mask anything, so callers skip the walk.
    pub fn is_disabled(&self) -> bool {
        self.rules.is_empty() && !self.has_plain
    }

    /// Registers the placeholder of every configured value up front, so a placeholder from an
    /// earlier run over the same secrets restores even before its text is masked again.
    fn register_plain_values(&self, values: &[String], min_length: usize) {
        let mut placeholders = self.lock();
        for value in values {
            if value.chars().count() < min_length {
                continue;
            }
            self.token(value, None, &mut placeholders);
        }
    }

    /// Replaces every configured value and every pattern match in `text`.
    pub fn obfuscate(&self, text: &str) -> String {
        if self.is_disabled() {
            return text.to_owned();
        }
        let mut mapped = text.to_owned();
        let plain = self.refreshed_plain();
        let mut placeholders = self.lock();
        for value in &plain.values {
            if !mapped.contains(value.as_str()) {
                continue;
            }
            let token = self.token(value, None, &mut placeholders);
            mapped = mapped.replace(value.as_str(), &token);
        }
        for rule in &self.rules {
            let regex = rule.regex.get();
            let label = rule.label.as_deref();
            if regex.capture_names().any(|name| name == Some("secret")) {
                if let Some(masked) = self.mask_group(regex, &mapped, label, &mut placeholders) {
                    mapped = masked;
                }
                continue;
            }
            if !regex.is_match(&mapped) {
                continue;
            }
            mapped = regex
                .replace_all(&mapped, |caps: &Captures<'_>| {
                    let hit = caps.get(0).map_or("", |matched| matched.as_str());
                    // A match may hold placeholders (a PEM body line); one restore must
                    // bring back the real text.
                    let value = replace_held(hit, &placeholders, |_, value| value.to_owned());
                    self.token(&value, label, &mut placeholders)
                })
                .into_owned();
        }
        mapped
    }

    /// Masks only the `secret` group of each match; `None` when nothing changed. The regex reads
    /// a copy in which held placeholders are filler of the same length, so their `:` cannot split
    /// a match. A group that is only placeholders is already masked; one that holds a placeholder
    /// among other text is masked whole, under its real value, so one restore brings it back.
    fn mask_group(
        &self,
        regex: &Regex,
        text: &str,
        label: Option<&str>,
        placeholders: &mut BTreeMap<String, String>,
    ) -> Option<String> {
        let scan = replace_held(text, placeholders, |token, _| "x".repeat(token.len()));
        let mut out = String::new();
        let mut done = 0;
        for caps in regex.captures_iter(&scan) {
            let Some(span) = caps.name("secret").or_else(|| caps.get(0)) else {
                continue;
            };
            let hit = &text[span.range()];
            if replace_held(hit, placeholders, |_, _| String::new()).is_empty() {
                continue;
            }
            let value = replace_held(hit, placeholders, |_, value| value.to_owned());
            out.push_str(&text[done..span.start()]);
            out.push_str(&self.token(&value, label, placeholders));
            done = span.end();
        }
        if done == 0 {
            return None;
        }
        out.push_str(&text[done..]);
        Some(out)
    }

    /// Masks a message's text, so the context and the session file never hold a secret. An
    /// assistant reply is left alone: it can only repeat what the context already held masked.
    pub fn obfuscate_message(&self, message: &mut Message) {
        if self.is_disabled() {
            return;
        }
        match message {
            Message::System(system) => system.content = self.obfuscate(&system.content),
            Message::User(user) => self.obfuscate_user_content(&mut user.content),
            Message::Custom(custom) => {
                self.obfuscate_user_content(&mut custom.content);
                self.obfuscate_details(&mut custom.details);
            }
            Message::ToolResult(result) => self.obfuscate_tool_result(result),
            Message::Assistant(_) => {}
        }
    }

    /// Masks a user-side message's content, the same way for a user message and a custom one.
    fn obfuscate_user_content(&self, content: &mut UserMessageContent) {
        match content {
            UserMessageContent::Text(text) => *text = self.obfuscate(text),
            UserMessageContent::Blocks(blocks) => obfuscate_blocks(self, blocks),
        }
    }

    /// Masks a tool result's text and its details, the two places a tool's output reaches the
    /// transcript.
    pub fn obfuscate_tool_result(&self, result: &mut ToolResultMessage) {
        self.obfuscate_output(&mut result.content, &mut result.details);
    }

    /// Masks a tool's output: each text block, and every string in the structured details.
    pub fn obfuscate_output(&self, content: &mut [UserContent], details: &mut Option<Value>) {
        if self.is_disabled() {
            return;
        }
        obfuscate_blocks(self, content);
        self.obfuscate_details(details);
    }

    /// Masks every string in a structured details value.
    fn obfuscate_details(&self, details: &mut Option<Value>) {
        if let Some(details) = details {
            map_strings(details, &mut |text| self.obfuscate(text));
        }
    }

    /// Restores every placeholder in `text` that this session is holding.
    pub fn restore(&self, text: &str) -> String {
        if !text.contains("$$") {
            return text.to_owned();
        }
        let placeholders = self.lock();
        replace_held(text, &placeholders, |_, value| value.to_owned()).into_owned()
    }

    /// Restores every placeholder in a tool call's arguments, before the tool runs. A placeholder
    /// this session does not hold is left as it is: it came from another session's secrets.
    pub fn restore_arguments(&self, arguments: &mut JsonObject) {
        if self.is_disabled() {
            return;
        }
        let mut value = Value::Object(std::mem::take(arguments));
        map_strings(&mut value, &mut |text| self.restore(text));
        if let Value::Object(map) = value {
            *arguments = map;
        }
    }

    /// The placeholder token for `value`: `$$LABEL_BASE:hint$$`, with the label dropped when it
    /// would itself expose the value. Registers the token so a later tool argument restores it.
    fn token(
        &self,
        value: &str,
        label: Option<&str>,
        placeholders: &mut BTreeMap<String, String>,
    ) -> String {
        let hint = match case_hint(value) {
            Some(hint) => format!(":{hint}"),
            None => String::new(),
        };
        let label = label
            .and_then(sanitize_label)
            .filter(|label| !leaks(label, value))
            .map(|label| format!("{label}_"))
            .unwrap_or_default();
        let token = format!("$${label}{}{hint}$$", self.base(value));
        placeholders
            .entry(token.clone())
            .or_insert_with(|| value.to_owned());
        token
    }

    fn base(&self, value: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key)
            .expect("HMAC takes a key of any length");
        mac.update(value.as_bytes());
        let digest = mac.finalize().into_bytes();
        let bits = u64::from_be_bytes(digest[..8].try_into().expect("the digest holds 8 bytes"));
        base36(bits)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, String>> {
        self.placeholders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The values a secret is read from: every environment variable whose name contains one of
/// `names`, whatever its case (see `sensitive_name`), with a value at least `min_length`
/// characters long. Duplicates collapse, so two variables holding the same token mask the same way.
pub fn env_values(
    names: &[String],
    min_length: usize,
    vars: impl Iterator<Item = (String, String)>,
) -> Vec<String> {
    let wanted: Vec<String> = names.iter().map(|name| name.to_lowercase()).collect();
    let mut values: Vec<String> = Vec::new();
    for (name, value) in vars {
        if !sensitive_name(&name, &wanted) {
            continue;
        }
        if value.chars().count() < min_length || values.contains(&value) {
            continue;
        }
        values.push(value);
    }
    values
}

/// The per-install key the placeholder base is keyed with, so a transcript reader cannot
/// dictionary-hash a placeholder back to its secret.
pub struct SecretKey;

impl SecretKey {
    /// Reads the key at `path`, or writes a fresh random one there so placeholders stay stable
    /// across restarts. The file is readable by its owner only.
    pub fn load_or_create(path: &Path) -> Result<[u8; 32]> {
        match std::fs::read_to_string(path) {
            // An empty file is a key write that a crash cut short: there is no key in it to keep.
            Ok(text) if text.trim().is_empty() => write_new_key(path),
            Ok(text) => match parse_key(text.trim()) {
                Some(key) => Ok(key),
                None => bail!(
                    "secret placeholder key {} is not 64 hex characters",
                    path.display()
                ),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => write_new_key(path),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }
}

/// Writes a fresh random key to `path`, replacing an empty file. The file is private from the
/// moment it exists: it is created with mode 0600 and narrowed to 0600 before the key is written.
fn write_new_key(path: &Path) -> Result<[u8; 32]> {
    let key = random_key().context("reading the system random source")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("protecting {}", path.display()))?;
    }
    std::io::Write::write_all(&mut file, format!("{}\n", hex(&key)).as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(key)
}

/// The placeholder scan, compiled on first use and shared by every session.
fn placeholder_scan() -> &'static Regex {
    static SCAN: OnceLock<Regex> = OnceLock::new();
    SCAN.get_or_init(|| Regex::new(r"\$\$[A-Z0-9_:]+\$\$").expect("the placeholder scan compiles"))
}

/// Replaces each placeholder of `text` that `held` knows with what `with` makes of it and its
/// value.
fn replace_held<'t>(
    text: &'t str,
    held: &BTreeMap<String, String>,
    with: impl Fn(&str, &str) -> String,
) -> Cow<'t, str> {
    if held.is_empty() || !text.contains("$$") {
        return Cow::Borrowed(text);
    }
    placeholder_scan().replace_all(text, |caps: &Captures<'_>| match held.get(&caps[0]) {
        Some(value) => with(&caps[0], value),
        None => caps[0].to_owned(),
    })
}

/// A value that is a prefix of a longer one must not mask the longer one first, so the longer
/// values are tried first and each keeps its own placeholder.
fn sort_longest_first(values: &mut [String]) {
    values.sort_by_key(|value| std::cmp::Reverse(value.chars().count()));
}

fn obfuscate_blocks(secrets: &Secrets, blocks: &mut [UserContent]) {
    for block in blocks {
        if let UserContent::Text(text) = block {
            text.text = secrets.obfuscate(&text.text);
        }
    }
}

/// Rewrites every string under `value`, in document order.
fn map_strings(value: &mut Value, f: &mut dyn FnMut(&str) -> String) {
    match value {
        Value::String(text) => *text = f(text),
        Value::Array(items) => items.iter_mut().for_each(|item| map_strings(item, f)),
        Value::Object(map) => map.values_mut().for_each(|item| map_strings(item, f)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// The label as a placeholder carries it: uppercase letters and digits only, capped.
fn sanitize_label(label: &str) -> Option<String> {
    let sanitized: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .take(MAX_LABEL_LEN)
        .collect();
    (!sanitized.is_empty()).then_some(sanitized)
}

/// True when the label would expose the value it labels, so it must be dropped.
fn leaks(label: &str, value: &str) -> bool {
    let normalized: String = value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if normalized.is_empty() {
        return false;
    }
    if label.contains(&normalized) {
        return true;
    }
    label.len() >= MAX_LABEL_LEN && normalized.starts_with(label)
}

/// The casing a placeholder records: `U` all upper, `L` all lower, `C` first upper and the rest
/// lower, `M` mixed. `None` when the value holds no ASCII letter.
fn case_hint(value: &str) -> Option<char> {
    let letters: Vec<char> = value.chars().filter(char::is_ascii_alphabetic).collect();
    let first = *letters.first()?;
    if letters.iter().all(char::is_ascii_uppercase) {
        return Some('U');
    }
    if letters.iter().all(char::is_ascii_lowercase) {
        return Some('L');
    }
    let rest_lower = letters[1..].iter().all(char::is_ascii_lowercase);
    if first.is_ascii_uppercase() && rest_lower {
        return Some('C');
    }
    Some('M')
}

fn base36(bits: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut number = bits;
    let mut out = vec![b'0'; HASH_LEN];
    for slot in out.iter_mut().rev() {
        *slot = DIGITS[(number % 36) as usize];
        number /= 36;
    }
    String::from_utf8(out).expect("base36 digits are ASCII")
}

fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn parse_key(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut key = [0u8; 32];
    for (index, slot) in key.iter_mut().enumerate() {
        *slot = u8::from_str_radix(text.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(key)
}

fn random_key() -> std::io::Result<[u8; 32]> {
    let mut key = [0u8; 32];
    // /dev/urandom never reaches EOF, so a whole-file read never returns; read only the key's 32 bytes.
    std::fs::File::open("/dev/urandom").and_then(|mut urandom| urandom.read_exact(&mut key))?;
    Ok(key)
}

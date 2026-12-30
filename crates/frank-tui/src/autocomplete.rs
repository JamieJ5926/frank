//! Autocomplete provider: slash commands and file paths.
//!
//! Port of the TypeScript autocomplete module at commit `746d995`
//! (`CombinedAutocompleteProvider`). The editor holds the provider behind
//! `Arc<dyn AutocompleteProvider>` and calls `get_suggestions` from a worker
//! thread, so the trait is `Send + Sync`; `apply_completion` runs on the UI
//! thread. `cursor_col` is a byte index into the line, matching
//! `tui-utils`/`word_navigation`.
//!
//! Use [`is_autocomplete_separator`] for the boundary test instead of
//! duplicating the separator set.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// One completion choice. `value` is the text spliced into the line,
/// `label` is what the list shows (`name + "/"` for directories). An empty
/// `value` is a row that only informs: it draws muted and completes nothing.
/// `hint` is a command's argument syntax, which the list draws apart from the
/// description. `directory` marks a directory in a file list.
#[derive(Debug, Clone, PartialEq)]
pub struct AutocompleteItem {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
    pub hint: Option<String>,
    pub directory: bool,
}

/// Suggestions for the token under the cursor. `prefix` is the exact text
/// being matched (for example `/he` or `src/ma`).
#[derive(Debug, Clone, PartialEq)]
pub struct AutocompleteSuggestions {
    pub items: Vec<AutocompleteItem>,
    pub prefix: String,
}

/// A slash command the provider can complete. Carries the bare name
/// (`skill:` keeps its prefix, matching the reference) plus the optional hint and
/// description shown as `hint — description`.
/// Argument completions live behind `Arc` (not `Box<dyn FnMut>`) because
/// the provider is shared across threads.
pub type ArgumentCompletions = Arc<dyn Fn(&str) -> Option<Vec<AutocompleteItem>> + Send + Sync>;

#[derive(Clone)]
pub struct SlashCommand {
    pub name: String,
    pub description: Option<String>,
    pub argument_hint: Option<String>,
    /// Argument completions for this command. `None` takes no arguments.
    pub get_argument_completions: Option<ArgumentCompletions>,
}

/// Options for one suggestion request.
pub struct SuggestionOptions {
    /// Set when a newer keystroke supersedes this request. The provider
    /// checks it between the `fd` base-dir scan and the recursive scan and
    /// after both return, matching the reference's `AbortSignal` handling.
    pub cancel: Arc<AtomicBool>,
    /// From the Tab key: also suggest where a natural trigger would not.
    pub force: bool,
}

/// New line state after applying a completion.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionResult {
    pub lines: Vec<String>,
    pub cursor_line: usize,
    pub cursor_col: usize,
}

/// Source of suggestions plus the splice that applies one, as the reference's
/// `AutocompleteProvider` has them. Methods take `&self` (not `&mut self`)
/// so the editor can share the provider as `Arc<dyn AutocompleteProvider>`
/// across its worker and UI threads.
pub trait AutocompleteProvider: Send + Sync {
    /// Suggestions for the token under the cursor, or `None` when this
    /// provider has nothing. Never panics on out-of-range positions.
    fn get_suggestions(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        options: &SuggestionOptions,
    ) -> Option<AutocompleteSuggestions>;

    /// Splice `item` over `prefix`, returning the new lines and cursor.
    /// Never panics on out-of-range positions; unknown prefixes and
    /// positions fall back to inserting at the cursor.
    fn apply_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        item: &AutocompleteItem,
        prefix: &str,
    ) -> CompletionResult;

    /// A suggestion lookup too slow for the UI thread: the caller runs the returned job on a
    /// worker and passes it a flag that it sets when a newer keystroke supersedes the lookup.
    /// `None` when [`get_suggestions`](Self::get_suggestions) answers at once.
    fn deferred_suggestions(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
    ) -> Option<DeferredSuggestions> {
        let _ = (lines, cursor_line, cursor_col);
        None
    }
}

/// Separator between prose and a completion token: Unicode whitespace
/// (`\s` minus U+0085, plus U+FEFF, matching the reference and `tui-utils`) or CJK
/// punctuation as the reference's `autocompleteSeparatorRegex` defines it.
#[must_use]
pub fn is_autocomplete_separator(c: char) -> bool {
    if c == '\u{feff}' {
        return true;
    }
    if c == '\u{85}' {
        return false;
    }
    if c.is_whitespace() {
        return true;
    }
    is_cjk_punctuation_char(c)
}

/// CJK punctuation per the reference's `cjkPunctuationRegex`: a CJK-break character
/// with the Unicode `Punctuation` property, or one of the reference's fullwidth
/// quote/bracket marks. Local copy so this module needs no dependency on
/// the in-flight `tui-utils` branch; keep in sync with its
/// private CJK punctuation check.
fn is_cjk_punctuation_char(c: char) -> bool {
    if matches!(
        c,
        '，' | '．'
            | '：'
            | '；'
            | '！'
            | '？'
            | '（'
            | '）'
            | '［'
            | '］'
            | '｛'
            | '｝'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '…'
            | '—'
    ) {
        return true;
    }
    is_cjk_break_char(c) && is_punctuation(c)
}

/// CJK break characters per the reference's `cjkBreakRegex`: Han, Hiragana, Katakana,
/// Hangul, Bopomofo script extensions. Block ranges, narrowed by a Node
/// differential against the reference's regex: fullwidth ASCII (FF00-FF60) and most
/// vertical forms (FE30-FE44, FE47-FE4F) carry no listed script extension,
/// while separators FE45-FE46 and fullwidth punctuation FF61-FF65 keep it.
fn is_cjk_break_char(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x2E80..=0x2EFF
            | 0x3000..=0x303F
            | 0x3040..=0x309F
            | 0x30A0..=0x30FF
            | 0x3100..=0x312F
            | 0x31A0..=0x31BF
            | 0x31C0..=0x31EF
            | 0x31F0..=0x31FF
            | 0x3200..=0x32FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xB7
            | 0xF900..=0xFAFF
            | 0xFE45..=0xFE46
            | 0xFF61..=0xFF65
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
            | 0x2CEB0..=0x2EBEF
            | 0x2F800..=0x2FA1F
            | 0x30000..=0x3134F
    )
}

/// Unicode general-category `P*`, covering the reference's `\\p{Punctuation}` test.
fn is_punctuation(c: char) -> bool {
    matches!(c, '\u{21}'..='\u{2F}' | '\u{3A}'..='\u{40}' | '\u{5B}'..='\u{60}' | '\u{7B}'..='\u{7E}')
        || matches!(
            c.general_category(),
            GeneralCategory::ConnectorPunctuation
                | GeneralCategory::DashPunctuation
                | GeneralCategory::OpenPunctuation
                | GeneralCategory::ClosePunctuation
                | GeneralCategory::InitialPunctuation
                | GeneralCategory::FinalPunctuation
                | GeneralCategory::OtherPunctuation
        )
}

use crate::fuzzy::fuzzy_filter;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::Duration;
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

/// One entry in the provider's command list: either a slash command with
/// optional argument completions, or a plain item, as the reference's
/// `(SlashCommand | AutocompleteItem)[]` has it.
#[derive(Clone)]
pub enum CommandSpec {
    Command(SlashCommand),
    Item(AutocompleteItem),
}

fn spec_name(spec: &CommandSpec) -> &str {
    match spec {
        CommandSpec::Command(command) => &command.name,
        CommandSpec::Item(item) => &item.value,
    }
}

/// Combined slash-command and file-path provider, ported from the reference's
/// `CombinedAutocompleteProvider`. `fd_path` is the `fd` binary the reference shells
/// out to for `@` fuzzy search (a constructor argument like the reference's `fdPath`;
/// no location is hardcoded). `None` disables `@` fuzzy suggestions, and a
/// spawn failure or non-zero exit yields no suggestions, as the reference has it.
/// Synchronous: `cancel` replaces the reference's `AbortSignal`; while `fd` runs the
/// provider polls it and kills the child when `cancel` is set.
pub struct CombinedAutocompleteProvider {
    commands: Vec<CommandSpec>,
    base_path: String,
    fd: FdSearch,
}

/// A slow suggestion lookup, run off the UI thread. It stops early and returns `None` when the
/// flag it is given is set.
pub type DeferredSuggestions =
    Box<dyn FnOnce(&AtomicBool) -> Option<AutocompleteSuggestions> + Send + 'static>;

/// The `@` file search: everything it needs is owned, so a clone runs on a worker thread.
#[derive(Clone)]
pub struct FdSearch {
    fd_path: Option<String>,
    base_path: String,
    fd_max_results: usize,
    fd_base_depth: usize,
    max_fuzzy_items: usize,
    fd_poll_interval_ms: u64,
    missing_label: String,
}

/// `fd` is not set, or the binary could not be started.
struct FdUnavailable;

impl CombinedAutocompleteProvider {
    /// `base_path` is the working directory `@`/relative paths resolve
    /// against; `fd_path` is the `fd` binary or `None` to disable fuzzy
    /// `@` search.
    pub fn new(commands: Vec<CommandSpec>, base_path: String, fd_path: Option<String>) -> Self {
        Self {
            commands,
            fd: FdSearch {
                fd_path,
                base_path: base_path.clone(),
                fd_max_results: 100,
                fd_base_depth: 1,
                max_fuzzy_items: 20,
                fd_poll_interval_ms: 5,
                missing_label: String::new(),
            },
            base_path,
        }
    }

    pub fn set_file_limits(
        &mut self,
        max_results: usize,
        base_depth: usize,
        max_items: usize,
        poll_interval_ms: u64,
    ) {
        self.fd.fd_max_results = max_results;
        self.fd.fd_base_depth = base_depth;
        self.fd.max_fuzzy_items = max_items;
        self.fd.fd_poll_interval_ms = poll_interval_ms;
    }

    /// The row a `@` lookup yields when `fd` cannot run. Empty yields no row, as the reference does.
    pub fn set_fd_missing_label(&mut self, label: String) {
        self.fd.missing_label = label;
    }

    /// Replaces the command table in place: how a reload's new or changed commands reach the popup.
    pub fn set_commands(&mut self, commands: Vec<CommandSpec>) {
        self.commands = commands;
    }
}

impl FdSearch {
    /// Suggestions for an `@` token: files and directories under the working directory, or one
    /// informing row when `fd` cannot run.
    pub fn suggest(&self, at_prefix: &str, cancel: &AtomicBool) -> Option<AutocompleteSuggestions> {
        let parsed = parse_path_prefix(at_prefix);
        let items = match self.fuzzy_file_suggestions(&parsed.raw, parsed.is_quoted, cancel) {
            Ok(items) if items.is_empty() => return None,
            Ok(items) => items,
            Err(FdUnavailable) if self.missing_label.is_empty() => return None,
            Err(FdUnavailable) => vec![AutocompleteItem {
                value: String::new(),
                label: self.missing_label.clone(),
                description: None,
                hint: None,
                directory: false,
            }],
        };
        Some(AutocompleteSuggestions {
            items,
            prefix: at_prefix.to_string(),
        })
    }

    fn fuzzy_file_suggestions(
        &self,
        query: &str,
        is_quoted: bool,
        cancel: &AtomicBool,
    ) -> Result<Vec<AutocompleteItem>, FdUnavailable> {
        if self.fd_path.is_none() {
            return Err(FdUnavailable);
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        let scoped = self.resolve_scoped_fuzzy_query(query);
        let base_dir = scoped
            .as_ref()
            .map(|scope| scope.base_dir.clone())
            .unwrap_or_else(|| self.base_path.clone());
        let fd_query = scoped
            .as_ref()
            .map(|scope| scope.query.clone())
            .unwrap_or_else(|| query.to_string());
        let depth = self.fd_base_depth.to_string();
        let mut entries = self.walk_with_fd(&base_dir, &fd_query, Some(&depth), cancel)?;
        let recursive = self.walk_with_fd(&base_dir, &fd_query, None, cancel)?;
        let mut seen: std::collections::HashSet<String> =
            entries.iter().map(|entry| entry.path.clone()).collect();
        for entry in recursive {
            if seen.insert(entry.path.clone()) {
                entries.push(entry);
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        let mut scored: Vec<(FdEntry, i32)> = entries
            .into_iter()
            .map(|entry| {
                let score = if fd_query.is_empty() {
                    1
                } else {
                    score_entry(&entry.path, &fd_query, entry.is_directory)
                };
                (entry, score)
            })
            .filter(|(_, score)| *score > 0)
            .collect();
        let show_hidden = query_wants_hidden(&fd_query);
        scored.sort_by(|a, b| {
            if show_hidden {
                std::cmp::Ordering::Equal
            } else {
                is_hidden_path(&a.0.path).cmp(&is_hidden_path(&b.0.path))
            }
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| entry_depth(&a.0.path).cmp(&entry_depth(&b.0.path)))
            .then_with(|| a.0.path.len().cmp(&b.0.path.len()))
            .then_with(|| locale_order(&a.0.path, &b.0.path))
        });
        scored.truncate(self.max_fuzzy_items);
        Ok(scored
            .into_iter()
            .map(|(entry, _)| {
                let without_slash = entry.path.strip_suffix('/').unwrap_or(&entry.path);
                let display_path = match &scoped {
                    Some(scope) => scoped_path_for_display(&scope.display_base, without_slash),
                    None => without_slash.to_string(),
                };
                let entry_name = without_slash.rsplit('/').next().unwrap_or(without_slash);
                let completion_path = if entry.is_directory {
                    format!("{display_path}/")
                } else {
                    display_path.clone()
                };
                let parent = match display_path.rsplit_once('/') {
                    Some(("", _)) => Some("/".to_string()),
                    Some((parent, _)) => Some(parent.to_string()),
                    None => None,
                };
                AutocompleteItem {
                    value: build_completion_value(
                        &completion_path,
                        entry.is_directory,
                        true,
                        is_quoted,
                    ),
                    label: format!("{entry_name}{}", if entry.is_directory { "/" } else { "" }),
                    description: parent,
                    hint: None,
                    directory: entry.is_directory,
                }
            })
            .collect())
    }

    fn walk_with_fd(
        &self,
        base_dir: &str,
        query: &str,
        max_depth: Option<&str>,
        cancel: &AtomicBool,
    ) -> Result<Vec<FdEntry>, FdUnavailable> {
        let Some(fd_path) = self.fd_path.as_deref() else {
            return Err(FdUnavailable);
        };
        if cancel.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        let mut command = Command::new(fd_path);
        command
            .arg("--base-directory")
            .arg(base_dir)
            .arg("--max-results")
            .arg(self.fd_max_results.to_string())
            .arg("--type")
            .arg("f")
            .arg("--type")
            .arg("d")
            .arg("--follow")
            .arg("--exclude")
            .arg(".git")
            .arg("--exclude")
            .arg(".git/*")
            .arg("--exclude")
            .arg(".git/**");
        if let Some(depth) = max_depth {
            command.arg("--max-depth").arg(depth);
        }
        if query_wants_hidden(query) {
            command.arg("--hidden");
        }
        if query.replace('\\', "/").contains('/') {
            command.arg("--full-path");
        }
        if !query.is_empty() {
            command.arg("--").arg(build_fd_path_query(query));
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().map_err(|_| FdUnavailable)?;
        // fd blocks on a full pipe, so its stdout is read while it runs: a wait that never reads it never ends.
        let reader = child.stdout.take().map(|mut out| {
            std::thread::spawn(move || {
                use std::io::Read;
                let mut bytes = Vec::new();
                let _ = out.read_to_end(&mut bytes);
                bytes
            })
        });
        // Every exit reaps `fd` and joins the reader: `wait` closes its pipe, so the join ends.
        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.map(std::thread::JoinHandle::join);
                return Ok(Vec::new());
            }
            match child.try_wait() {
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.map(std::thread::JoinHandle::join);
                    return Ok(Vec::new());
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(self.fd_poll_interval_ms)),
                Ok(Some(status)) => {
                    let stdout = reader
                        .and_then(|reader| reader.join().ok())
                        .unwrap_or_default();
                    if cancel.load(Ordering::Relaxed) || !status.success() || stdout.is_empty() {
                        return Ok(Vec::new());
                    }
                    return Ok(parse_fd_output(&stdout));
                }
            }
        }
    }

    fn resolve_scoped_fuzzy_query(&self, raw_query: &str) -> Option<ScopedQuery> {
        let normalized: String = raw_query.replace('\\', "/");
        let slash = normalized.rfind('/')?;
        let display_base = normalized[..=slash].to_string();
        let query = normalized[slash + 1..].to_string();
        let base_dir = if display_base.starts_with("~/") {
            expand_home_path(&display_base)
        } else if display_base.starts_with('/') {
            display_base.clone()
        } else {
            join_base(&self.base_path, &display_base)
        };
        if !std::fs::metadata(&base_dir).is_ok_and(|metadata| metadata.is_dir()) {
            return None;
        }
        Some(ScopedQuery {
            base_dir,
            query,
            display_base,
        })
    }
}

impl CombinedAutocompleteProvider {
    fn file_suggestions(&self, prefix: &str) -> Vec<AutocompleteItem> {
        let parsed = parse_path_prefix(prefix);
        let expanded = if parsed.raw.starts_with('~') {
            expand_home_path(&parsed.raw)
        } else {
            parsed.raw.clone()
        };
        let is_root = matches!(parsed.raw.as_str(), "" | "./" | "../" | "~" | "~/" | "/")
            || (parsed.is_at && parsed.raw.is_empty());
        let (search_dir, search_prefix) = if is_root || parsed.raw.ends_with('/') {
            let dir = if parsed.raw.starts_with('~') || expanded.starts_with('/') {
                expanded.clone()
            } else {
                join_base(&self.base_path, &expanded)
            };
            (dir, String::new())
        } else {
            let (dir_part, file_part) = split_dir_file(&expanded);
            let dir = if parsed.raw.starts_with('~') || expanded.starts_with('/') {
                dir_part
            } else {
                join_base(&self.base_path, &dir_part)
            };
            (dir, file_part)
        };
        let entries = match std::fs::read_dir(&search_dir) {
            Err(_) => return Vec::new(),
            Ok(entries) => entries,
        };
        let mut suggestions = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name
                .to_lowercase()
                .starts_with(&search_prefix.to_lowercase())
            {
                continue;
            }
            let file_type = entry.file_type().ok();
            let mut is_directory = file_type.is_some_and(|kind| kind.is_dir());
            if !is_directory && file_type.is_some_and(|kind| kind.is_symlink()) {
                // Broken symlinks and permission errors stay files, as the reference has it.
                if let Ok(metadata) = std::fs::metadata(entry.path()) {
                    is_directory = metadata.is_dir();
                }
            }
            let relative = Self::relative_display(self, &parsed.raw, &name);
            let display: String = relative.replace('\\', "/");
            let completion_path = if is_directory {
                format!("{display}/")
            } else {
                display
            };
            suggestions.push(AutocompleteItem {
                value: build_completion_value(
                    &completion_path,
                    is_directory,
                    parsed.is_at,
                    parsed.is_quoted,
                ),
                label: format!("{name}{}", if is_directory { "/" } else { "" }),
                description: None,
                hint: None,
                directory: is_directory,
            });
        }
        let show_hidden = search_prefix.starts_with('.');
        suggestions.sort_by(|a, b| {
            let a_is_dir = a.label.ends_with('/');
            let b_is_dir = b.label.ends_with('/');
            if show_hidden {
                std::cmp::Ordering::Equal
            } else {
                is_hidden_path(&a.label).cmp(&is_hidden_path(&b.label))
            }
            .then_with(|| b_is_dir.cmp(&a_is_dir))
            .then_with(|| locale_order(&a.label, &b.label))
        });
        suggestions
    }

    fn relative_display(_self: &Self, display_prefix: &str, name: &str) -> String {
        if display_prefix.ends_with('/') {
            return format!("{display_prefix}{name}");
        }
        if display_prefix.contains('/') || display_prefix.contains('\\') {
            if let Some(home_relative) = display_prefix.strip_prefix("~/") {
                let dir = posix_dirname(home_relative);
                if dir == "." {
                    return format!("~/{name}");
                }
                return format!("~/{}", posix_join(&dir, name));
            }
            if display_prefix.starts_with('/') {
                let dir = posix_dirname(display_prefix);
                if dir == "/" {
                    return format!("/{name}");
                }
                return format!("{dir}/{name}");
            }
            let mut relative = posix_join(&posix_dirname(display_prefix), name);
            // Rust keeps the `./` join produces; the reference re-adds what its join strips.
            if display_prefix.starts_with("./") && !relative.starts_with("./") {
                relative = format!("./{relative}");
            }
            return relative;
        }
        if display_prefix.starts_with('~') {
            return format!("~/{name}");
        }
        name.to_string()
    }
}

impl AutocompleteProvider for CombinedAutocompleteProvider {
    fn get_suggestions(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        options: &SuggestionOptions,
    ) -> Option<AutocompleteSuggestions> {
        let text_before = line_before_cursor(lines, cursor_line, cursor_col);
        if let Some(at_prefix) = extract_at_prefix(&text_before) {
            return self.fd.suggest(&at_prefix, &options.cancel);
        }
        let command_text = text_before.trim_start().to_string();
        if !options.force && command_text.starts_with('/') {
            if let Some(space) = command_text.find(' ') {
                let command_name = &command_text[1..space];
                let argument_text = &command_text[space + 1..];
                let completions = match self
                    .commands
                    .iter()
                    .find(|spec| spec_name(spec) == command_name)
                {
                    Some(CommandSpec::Command(command)) => command.get_argument_completions.clone(),
                    _ => None,
                };
                return match completions.and_then(|complete| complete(argument_text)) {
                    Some(items) if !items.is_empty() => Some(AutocompleteSuggestions {
                        items,
                        prefix: argument_text.to_string(),
                    }),
                    _ => None,
                };
            }
            let prefix = command_text[1..].to_string();
            let command_items: Vec<AutocompleteItem> = self
                .commands
                .iter()
                .map(|spec| {
                    let (name, description, hint) = match spec {
                        CommandSpec::Command(command) => (
                            command.name.clone(),
                            command.description.clone().unwrap_or_default(),
                            command.argument_hint.clone(),
                        ),
                        CommandSpec::Item(item) => (
                            item.value.clone(),
                            item.description.clone().unwrap_or_default(),
                            None,
                        ),
                    };
                    AutocompleteItem {
                        value: name.clone(),
                        label: name,
                        description: (!description.is_empty()).then_some(description),
                        hint,
                        directory: false,
                    }
                })
                .collect();
            let bare_matches = fuzzy_filter(&command_items, &prefix, |item: &AutocompleteItem| {
                item.value
                    .strip_prefix("skill:")
                    .unwrap_or(&item.value)
                    .to_string()
            });
            let bare_names: std::collections::HashSet<&str> = bare_matches
                .iter()
                .map(|item| item.value.as_str())
                .collect();
            let full_name_items: Vec<AutocompleteItem> = command_items
                .iter()
                .filter(|item| {
                    item.value.starts_with("skill:") && !bare_names.contains(item.value.as_str())
                })
                .cloned()
                .collect();
            let full_name_matches =
                fuzzy_filter(&full_name_items, &prefix, |item: &AutocompleteItem| {
                    item.value.clone()
                });
            let mut items: Vec<AutocompleteItem> =
                bare_matches.into_iter().chain(full_name_matches).collect();
            if items.is_empty() {
                return None;
            }
            let typed = prefix.to_lowercase();
            items.sort_by_key(|item| {
                let bare = item.value.strip_prefix("skill:").unwrap_or(&item.value);
                (
                    !bare.to_lowercase().starts_with(&typed),
                    item.value.starts_with("skill:"),
                )
            });
            return Some(AutocompleteSuggestions {
                items,
                prefix: command_text,
            });
        }
        let path_match = extract_path_prefix(&text_before, options.force)?;
        let suggestions = self.file_suggestions(&path_match);
        if suggestions.is_empty() {
            return None;
        }
        Some(AutocompleteSuggestions {
            items: suggestions,
            prefix: path_match,
        })
    }

    fn deferred_suggestions(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
    ) -> Option<DeferredSuggestions> {
        let text_before = line_before_cursor(lines, cursor_line, cursor_col);
        let at_prefix = extract_at_prefix(&text_before)?;
        let search = self.fd.clone();
        Some(Box::new(move |cancel| search.suggest(&at_prefix, cancel)))
    }

    fn apply_completion(
        &self,
        lines: &[String],
        cursor_line: usize,
        cursor_col: usize,
        item: &AutocompleteItem,
        prefix: &str,
    ) -> CompletionResult {
        let mut new_lines = lines.to_vec();
        while new_lines.len() <= cursor_line {
            new_lines.push(String::new());
        }
        let current = new_lines[cursor_line].clone();
        let cursor = floor_char_boundary(&current, cursor_col.min(current.len()));
        let Some(prefix_start) = cursor.checked_sub(prefix.len()).filter(|&start| {
            current.is_char_boundary(start) && current.get(start..cursor) == Some(prefix)
        }) else {
            let new_line = format!("{}{}{}", &current[..cursor], item.value, &current[cursor..]);
            new_lines[cursor_line] = new_line.clone();
            return CompletionResult {
                lines: new_lines,
                cursor_line,
                cursor_col: cursor + item.value.len(),
            };
        };
        let before_prefix = current[..prefix_start].to_string();
        let after_cursor_full = current[cursor..].to_string();
        let is_quoted_prefix = prefix.starts_with('"') || prefix.starts_with("@\"");
        let after_cursor = if is_quoted_prefix
            && item.value.ends_with('"')
            && after_cursor_full.starts_with('"')
        {
            after_cursor_full[1..].to_string()
        } else {
            after_cursor_full
        };
        // A slash command names the command at the line start with no path
        // separator after the first `/`; it gains a trailing space.
        let is_slash_command = prefix.starts_with('/')
            && before_prefix.trim().is_empty()
            && !prefix[1..].contains('/');
        if is_slash_command {
            let new_line = format!("{}/{} {}", before_prefix, item.value, after_cursor);
            let new_cursor = before_prefix.len() + item.value.len() + 2;
            new_lines[cursor_line] = new_line;
            return CompletionResult {
                lines: new_lines,
                cursor_line,
                cursor_col: new_cursor,
            };
        }
        // File attachments gain a trailing space except directories, so the
        // user can keep completing inside them. Command arguments and plain
        // paths splice the value with no suffix.
        let suffix = if prefix.starts_with('@') && !item.label.ends_with('/') {
            " "
        } else {
            ""
        };
        let new_line = format!("{before_prefix}{}{suffix}{after_cursor}", item.value);
        let mut new_cursor = before_prefix.len() + item.value.len() + suffix.len();
        // Inside quoted directories the cursor rests before the closing quote.
        if item.label.ends_with('/') && item.value.ends_with('"') {
            new_cursor = new_cursor.saturating_sub(1);
        }
        new_lines[cursor_line] = new_line;
        CompletionResult {
            lines: new_lines,
            cursor_line,
            cursor_col: new_cursor,
        }
    }
}

/// Text on the cursor line before `cursor_col` (a byte index, clamped to a
/// character boundary). Out-of-range lines read as empty, as the reference has it.
fn line_before_cursor(lines: &[String], cursor_line: usize, cursor_col: usize) -> String {
    let line = lines.get(cursor_line).map(String::as_str).unwrap_or("");
    line[..floor_char_boundary(line, cursor_col.min(line.len()))].to_string()
}

/// Round a byte index down to a character boundary.
fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Extra token cutters the reference splits `@`/path tokens on: space, tab, quotes,
/// `=`, plus every [`is_autocomplete_separator`].
fn is_path_delimiter(character: char) -> bool {
    matches!(character, ' ' | '\t' | '"' | '\'' | '=') || is_autocomplete_separator(character)
}

/// Byte index just past the last delimiter in `text`, or `None`.
fn find_last_delimiter(text: &str) -> Option<usize> {
    let mut last = None;
    for (index, character) in text.char_indices() {
        if is_path_delimiter(character) {
            last = Some(index);
        }
    }
    last
}

/// Byte index where the token starting at `index` begins after skipping
/// opening wrappers the reference allows before paths (`(`, `[`, `{`, `<`, backtick).
fn skip_opening_wrappers(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while let Some(previous) = text[..index].chars().next_back() {
        if !matches!(previous, '(' | '[' | '{' | '<' | '`') {
            break;
        }
        index -= previous.len_utf8();
    }
    index
}

/// Whether `index` starts a token: the line is empty up to the wrappers, or
/// the previous character is a delimiter or separator, as the reference's
/// `tokenStartRegex` test has it.
fn is_token_start(text: &str, index: usize) -> bool {
    let start = skip_opening_wrappers(text, index);
    if start == 0 {
        return true;
    }
    let Some(previous) = text[..start].chars().next_back() else {
        return true;
    };
    if is_path_delimiter(previous) {
        return true;
    }
    is_autocomplete_separator(previous)
}

/// Byte index of the opening quote when `text` holds an unclosed `"`.
fn find_unclosed_quote_start(text: &str) -> Option<usize> {
    let mut in_quotes = false;
    let mut quote_start = 0;
    for (index, character) in text.char_indices() {
        if character == '"' {
            in_quotes = !in_quotes;
            if in_quotes {
                quote_start = index;
            }
        }
    }
    if in_quotes { Some(quote_start) } else { None }
}

/// The quoted token under the cursor (`"my dir/ma`, `@"my dir/ma`), or
/// `None` outside an unclosed quote at a token start.
fn extract_quoted_prefix(text: &str) -> Option<String> {
    let quote_start = find_unclosed_quote_start(text)?;
    if quote_start > 0 && text[..quote_start].ends_with('@') {
        let at = quote_start - 1;
        if !is_token_start(text, at) {
            return None;
        }
        return Some(text[at..].to_string());
    }
    if !is_token_start(text, quote_start) {
        return None;
    }
    Some(text[quote_start..].to_string())
}

struct ParsedPathPrefix {
    raw: String,
    is_at: bool,
    is_quoted: bool,
}

/// Split a token into the raw path plus its `@`/quote markers.
fn parse_path_prefix(prefix: &str) -> ParsedPathPrefix {
    if let Some(rest) = prefix.strip_prefix("@\"") {
        return ParsedPathPrefix {
            raw: rest.to_string(),
            is_at: true,
            is_quoted: true,
        };
    }
    if let Some(rest) = prefix.strip_prefix('"') {
        return ParsedPathPrefix {
            raw: rest.to_string(),
            is_at: false,
            is_quoted: true,
        };
    }
    if let Some(rest) = prefix.strip_prefix('@') {
        return ParsedPathPrefix {
            raw: rest.to_string(),
            is_at: true,
            is_quoted: false,
        };
    }
    ParsedPathPrefix {
        raw: prefix.to_string(),
        is_at: false,
        is_quoted: false,
    }
}

/// Quote the completion when it was already quoted or holds a separator,
/// keeping the `@` marker outside the quotes, as the reference builds it.
fn build_completion_value(path: &str, is_directory: bool, is_at: bool, is_quoted: bool) -> String {
    let _ = is_directory;
    let needs_quotes = is_quoted || path.chars().any(is_autocomplete_separator);
    let marker = if is_at { "@" } else { "" };
    if !needs_quotes {
        return format!("{marker}{path}");
    }
    format!("{marker}\"{path}\"")
}

/// `@` token for fuzzy file search, or `None` for prose and addresses.
fn extract_at_prefix(text: &str) -> Option<String> {
    let quoted = extract_quoted_prefix(text);
    if quoted
        .as_deref()
        .is_some_and(|quoted| quoted.starts_with("@\""))
    {
        return quoted;
    }
    let token_start = match find_last_delimiter(text) {
        None => 0,
        Some(index) => {
            index
                + text[index..]
                    .chars()
                    .next()
                    .map(|c| c.len_utf8())
                    .unwrap_or(0)
        }
    };
    let token = strip_leading_wrappers(&text[token_start..]);
    if token.starts_with('@') {
        Some(token.to_string())
    } else {
        None
    }
}

/// Path token for direct completion, or `None` for prose. Forced (Tab)
/// extraction always returns the token; natural triggers need a `/`, a
/// leading `.`, a `~/`, or an empty token after a separator.
fn extract_path_prefix(text: &str, force: bool) -> Option<String> {
    if let Some(quoted) = extract_quoted_prefix(text) {
        return Some(quoted);
    }
    let token_start = match find_last_delimiter(text) {
        None => 0,
        Some(index) => {
            index
                + text[index..]
                    .chars()
                    .next()
                    .map(|c| c.len_utf8())
                    .unwrap_or(0)
        }
    };
    let path_prefix = strip_leading_wrappers(&text[token_start..]);
    if force {
        return Some(path_prefix.to_string());
    }
    if path_prefix.contains('/') || path_prefix.starts_with('.') || path_prefix.starts_with("~/") {
        return Some(path_prefix.to_string());
    }
    if path_prefix.is_empty()
        && text
            .chars()
            .next_back()
            .is_some_and(is_autocomplete_separator)
    {
        return Some(String::new());
    }
    None
}

/// Strip opening wrappers before a path, keeping a wrapper the token
/// closes itself (`app/[slug]/pa`), as the reference strips them.
fn strip_leading_wrappers(token: &str) -> &str {
    let mut result = token;
    while let Some(first) = result.chars().next() {
        let closer = match first {
            '(' => ')',
            '[' => ']',
            '{' => '}',
            '<' => '>',
            '`' => '`',
            _ => break,
        };
        if result[first.len_utf8()..].contains(closer) {
            break;
        }
        result = &result[first.len_utf8()..];
    }
    result
}

/// Expand `~` and `~/` against `HOME`, preserving a trailing slash, as the reference
/// expands against `os.homedir()`.
fn expand_home_path(path: &str) -> String {
    if path == "~" {
        return home_dir().unwrap_or_else(|| "~".to_string());
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        let expanded = format!("{home}/{rest}");
        if path.ends_with('/') && !expanded.ends_with('/') {
            return format!("{expanded}/");
        }
        return expanded;
    }
    path.to_string()
}

fn home_dir() -> Option<String> {
    std::env::var("HOME").ok().filter(|home| !home.is_empty())
}

struct ScopedQuery {
    base_dir: String,
    query: String,
    display_base: String,
}

/// Prefix a scoped fuzzy display path with its scope (`src/` +
/// `main.ts`), collapsing to `/`-rooted form for absolute scopes.
fn scoped_path_for_display(display_base: &str, relative_path: &str) -> String {
    let relative: String = relative_path.replace('\\', "/");
    if display_base == "/" {
        return format!("/{relative}");
    }
    format!("{}{relative}", display_base.replace('\\', "/"))
}

/// Join `base` and a `/`-separated relative path for filesystem use.
fn join_base(base: &str, relative: &str) -> String {
    std::path::Path::new(base)
        .join(relative)
        .to_string_lossy()
        .into_owned()
}

/// Split a path into directory and file parts, `dirname`/`basename`
/// style (`ma` → `.`/`ma`, `/a` → `/`/`a`).
fn split_dir_file(path: &str) -> (String, String) {
    match path.rfind('/') {
        None => (".".to_string(), path.to_string()),
        Some(0) => ("/".to_string(), path[1..].to_string()),
        Some(index) => (path[..index].to_string(), path[index + 1..].to_string()),
    }
}

fn posix_dirname(path: &str) -> String {
    match path.rfind('/') {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(index) => path[..index].to_string(),
    }
}

fn posix_join(first: &str, second: &str) -> String {
    if first == "." {
        second.to_string()
    } else {
        format!("{first}/{second}")
    }
}

/// Escape the reference's regex metacharacters for the `fd` pattern argument.
fn escape_regex(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if matches!(
            character,
            '.' | '*' | '+' | '?' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// Build the `fd` search pattern: path segments joined by a separator
/// class so either slash style matches, as the reference builds it.
fn build_fd_path_query(query: &str) -> String {
    let normalized: String = query.replace('\\', "/");
    if !normalized.contains('/') {
        return normalized;
    }
    let has_trailing_separator = normalized.ends_with('/');
    let trimmed = normalized.trim_matches('/');
    if trimmed.is_empty() {
        return normalized;
    }
    let segments: Vec<String> = trimmed
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(escape_regex)
        .collect();
    if segments.is_empty() {
        return normalized;
    }
    let mut pattern = segments.join("[\\\\/]");
    if has_trailing_separator {
        pattern.push_str("[\\\\/]");
    }
    pattern
}

struct FdEntry {
    path: String,
    is_directory: bool,
}

/// Parse `fd` output lines into display paths, dropping `.git` entries, as
/// the reference parses them. A trailing `/` marks a directory.
/// One entry per line. A line that is not UTF-8 is skipped: its name cannot be a `String` path, and the
/// other hits still count.
fn parse_fd_output(stdout: &[u8]) -> Vec<FdEntry> {
    let mut entries = Vec::new();
    for line in stdout
        .split(|byte| *byte == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let display: String = line.replace('\\', "/");
        let is_directory = display.ends_with('/');
        let normalized = display.strip_suffix('/').unwrap_or(&display);
        if normalized == ".git" || normalized.starts_with(".git/") || normalized.contains("/.git/")
        {
            continue;
        }
        entries.push(FdEntry {
            path: display,
            is_directory,
        });
    }
    entries
}

/// Rank an `fd` hit: exact filename, filename prefix, filename substring,
/// path substring, with a directory bonus, as the reference scores them.
fn score_entry(entry_path: &str, query: &str, is_directory: bool) -> i32 {
    let file_name = entry_path
        .strip_suffix('/')
        .unwrap_or(entry_path)
        .rsplit('/')
        .next()
        .unwrap_or(entry_path);
    let lower_name = file_name.to_lowercase();
    let lower_query = query.to_lowercase();
    let mut score = 0;
    if lower_name == lower_query {
        score = 100;
    } else if lower_name.starts_with(&lower_query) {
        score = 80;
    } else if lower_name.contains(&lower_query) {
        score = 50;
    } else if entry_path.to_lowercase().contains(&lower_query) {
        score = 30;
    }
    if is_directory && score > 0 {
        score += 10;
    }
    score
}

/// Whether a display path names a dot entry at any depth, as `fd` skips without `--hidden`.
fn is_hidden_path(path: &str) -> bool {
    path.strip_suffix('/')
        .unwrap_or(path)
        .split('/')
        .any(|segment| segment.starts_with('.') && segment != "." && segment != "..")
}

/// Whether a query names a dot segment, so the walk must include hidden entries.
fn query_wants_hidden(query: &str) -> bool {
    query
        .split(['/', '\\'])
        .any(|segment| segment.starts_with('.'))
}

/// Case-folded string order approximating the reference's `localeCompare` primary
/// weight, with byte order as the deterministic tiebreak. No ICU here.
fn locale_order(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

/// Slash-separated depth of a display path, for shallow-first ranking.
fn entry_depth(path: &str) -> usize {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .count()
}


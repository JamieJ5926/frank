//! Layers the theme files and reads the result into the look. A layer is a `toml::Table`: a key a
//! later layer sets replaces the same key, and two sub-tables merge key by key. The default theme
//! comes first, then the built-in layer, then the user file. The merged table is read into the look
//! once, by serde.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use anyhow::{Context, Result, anyhow, bail};

use super::Look;
use super::themes::{
    built_in_default_table, built_in_theme, default_look, default_text_is_built_in,
    default_theme_text, theme_dir,
};

/// The footer keys older theme files named, each with the key it is now. The rename runs before a
/// layer merges, so a merged table never holds both names.
const FOOTER_ALIASES: [(&str, &str); 9] = [
    ("spinnerStyle", "spinnerColour"),
    ("elapsedStyle", "elapsedColour"),
    ("contextStyle", "contextColour"),
    ("costStyle", "costColour"),
    ("ttftStyle", "ttftColour"),
    ("prefillRateStyle", "prefillRateColour"),
    ("decodeRateStyle", "decodeRateColour"),
    ("totalRateStyle", "totalRateColour"),
    ("separatorStyle", "separatorColour"),
];

/// The look keys a theme file may set that the default theme leaves out, because each is optional: the
/// six busy phases' spinner keys.
const OPTIONAL_KEYS: [&str; 18] = [
    "thinkingSpinnerFrames",
    "thinkingSpinnerIntervalMs",
    "thinkingSpinnerColour",
    "replyingSpinnerFrames",
    "replyingSpinnerIntervalMs",
    "replyingSpinnerColour",
    "toolSpinnerFrames",
    "toolSpinnerIntervalMs",
    "toolSpinnerColour",
    "retrySpinnerFrames",
    "retrySpinnerIntervalMs",
    "retrySpinnerColour",
    "compactingSpinnerFrames",
    "compactingSpinnerIntervalMs",
    "compactingSpinnerColour",
    "reattachingSpinnerFrames",
    "reattachingSpinnerIntervalMs",
    "reattachingSpinnerColour",
];

/// The footer keys a theme file may set that the default theme leaves out: its activity spinner.
const OPTIONAL_FOOTER_KEYS: [&str; 2] = ["activitySpinnerFrames", "activitySpinnerColour"];

/// The look keys an older default theme set that no look field reads any more. A theme file may still
/// set one: it loads and the key is ignored. `panelTodoCardTitle` has no replacement key, because the
/// HUD card's title is the Todos count the code draws.
const RETIRED_KEYS: [&str; 1] = ["panelTodoCardTitle"];

/// Reads an optional theme file. A missing file is `None`; any other read error fails.
fn read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("theme file {}", path.display())),
    }
}

/// The default theme's table: the keys every layer is checked against. Read once per process, so
/// checking a layer does not read the file again.
pub(super) fn default_table() -> Result<toml::Table> {
    static TABLE: LazyLock<std::result::Result<toml::Table, String>> = LazyLock::new(|| {
        let text = default_theme_text()?;
        toml::from_str(&text).map_err(|error| format!("parsing the default theme: {error}"))
    });
    match &*TABLE {
        Ok(table) => Ok(table.clone()),
        Err(error) => Err(anyhow::Error::msg(error.clone())),
    }
}

/// Merges one theme file onto `table`. The file's keys must be keys of `default`, the default
/// theme, sub-tables included, so a key outside the look fails the layer.
fn merge_layer(table: &mut toml::Table, default: &toml::Table, text: &str) -> Result<()> {
    let mut layer: toml::Table = toml::from_str(text)?;
    reject_moved_theme_keys(&layer)?;
    if let Some(footer) = layer.get_mut("footer").and_then(toml::Value::as_table_mut) {
        for (alias, key) in FOOTER_ALIASES {
            if let Some(value) = footer.remove(alias) {
                if footer.contains_key(key) {
                    bail!("theme key footer.{key} is set twice, once as its old name {alias}");
                }
                footer.insert(key.to_owned(), value);
            }
        }
    }
    check_known_keys(&layer, default, "")?;
    merge(table, layer);
    Ok(())
}

/// Rejects a picker height left in a theme file. Those heights are settings keys, so the error
/// names the one to set.
fn reject_moved_theme_keys(table: &toml::Table) -> Result<()> {
    for (key, setting) in [
        ("selectMaxVisible", "chat.selectMaxVisible"),
        ("pickerMaxVisible", "chat.pickerMaxVisible"),
    ] {
        if table.contains_key(key) {
            bail!(
                "theme key {key} moved to the settings key `{setting}`; set it in settings.toml, not a theme file"
            );
        }
    }
    Ok(())
}

/// Fails on a key of `layer` that `default` does not set and neither `OPTIONAL_KEYS` nor `RETIRED_KEYS`
/// names. A key inside a sub-table is named by its path, such as `footer.spinnerFrame`.
fn check_known_keys(layer: &toml::Table, default: &toml::Table, parent: &str) -> Result<()> {
    for (key, value) in layer {
        let path = if parent.is_empty() {
            key.clone()
        } else {
            format!("{parent}.{key}")
        };
        let optional = match parent {
            "" => OPTIONAL_KEYS.contains(&key.as_str()) || RETIRED_KEYS.contains(&key.as_str()),
            "footer" => OPTIONAL_FOOTER_KEYS.contains(&key.as_str()),
            _ => false,
        };
        match (default.get(key), value.as_table()) {
            (Some(toml::Value::Table(default_sub)), Some(sub)) => {
                check_known_keys(sub, default_sub, &path)?;
            }
            (Some(_), _) => {}
            (None, _) if optional => {}
            (None, _) => bail!("unknown theme key {path}"),
        }
    }
    Ok(())
}

/// Sets each key of `layer` on `table`. Sub-tables merge key by key; any other key is replaced.
fn merge(table: &mut toml::Table, layer: toml::Table) {
    for (key, value) in layer {
        match (table.remove(&key), value) {
            (Some(toml::Value::Table(mut base)), toml::Value::Table(sub)) => {
                merge(&mut base, sub);
                table.insert(key, toml::Value::Table(base));
            }
            (_, value) => {
                table.insert(key, value);
            }
        }
    }
}

/// The stack of the thread that reads the look. The `ChatLook` visitor is one function with a frame for
/// all of its keys, and by the time the look loads the chat's startup has already used most of the 8 MB
/// main-thread stack, so the read runs on a thread with its own stack.
const LOOK_STACK_BYTES: usize = 8 << 20;

/// Reads a merged table into the look. It first checks that every key a look needs is there, but the
/// optional ones, then reads the table, then checks what serde cannot: the progress keys name one of
/// their fixed values, and a phase spinner's interval is above 0, since the spinner steps by it.
pub(super) fn read_look(table: toml::Table) -> Result<Look> {
    for key in frank_chat_look::LOOK_KEYS {
        if !table.contains_key(*key) && !OPTIONAL_KEYS.contains(key) {
            bail!("missing field `{key}`");
        }
    }
    let look: Look = std::thread::Builder::new()
        .name("chat-look".into())
        .stack_size(LOOK_STACK_BYTES)
        .spawn(move || toml::Value::Table(table).try_into::<Look>())?
        .join()
        .map_err(|_| anyhow!("reading the chat look panicked"))??;
    check_progress_values(&look)?;
    check_phase_intervals(&look)?;
    Ok(look)
}

/// Fails a look whose progress keys hold a value outside their fixed set, naming the key and the value.
pub fn check_progress_values(look: &Look) -> Result<()> {
    check_one_of(
        "panelAgentsProgress",
        &look.panel_agents_progress,
        &["none", "bars", "rail"],
    )?;
    check_one_of(
        "panelHudProgress",
        &look.panel_hud_progress,
        &["none", "strip"],
    )
}

fn check_one_of(key: &str, value: &str, allowed: &[&str]) -> Result<()> {
    if allowed.contains(&value) {
        return Ok(());
    }
    bail!(
        "theme key {key} must be one of {}, found {value:?}",
        allowed.join(", ")
    )
}

fn check_phase_intervals(look: &Look) -> Result<()> {
    let intervals = [
        (
            "thinkingSpinnerIntervalMs",
            look.thinking_spinner_interval_ms,
        ),
        (
            "replyingSpinnerIntervalMs",
            look.replying_spinner_interval_ms,
        ),
        ("toolSpinnerIntervalMs", look.tool_spinner_interval_ms),
        ("retrySpinnerIntervalMs", look.retry_spinner_interval_ms),
        (
            "compactingSpinnerIntervalMs",
            look.compacting_spinner_interval_ms,
        ),
        (
            "reattachingSpinnerIntervalMs",
            look.reattaching_spinner_interval_ms,
        ),
    ];
    for (key, interval) in intervals {
        if interval == Some(0) {
            bail!("theme key {key} must be above 0");
        }
    }
    Ok(())
}

/// The look the theme `theme` names: the default theme, then the built-in layer for that name, then
/// the user layer in `theme_dir(agent_dir)`. A name with neither layer fails the load naming it. A
/// name holding a separator or `..` fails before any file is read. A layer that names a key outside
/// the look fails the load too.
pub fn resolve_chat(theme: &str, agent_dir: &Path) -> Result<Look> {
    // A separator or `..` would escape the themes directory, so refuse it before any read.
    if theme.contains('/') || theme.contains('\\') || theme.contains("..") {
        bail!("invalid theme name {theme:?}: it must not contain a path separator or '..'");
    }
    let user_path = theme_dir(agent_dir).join(format!("{theme}.toml"));
    let user = read_optional(&user_path)?;
    if built_in_theme(theme).is_none() && user.is_none() {
        bail!(
            "unknown theme {theme:?}: no built-in theme and no {}",
            user_path.display()
        );
    }
    let mut table = built_in_layers(theme)?;
    let Some(text) = user else {
        return read_look(table).with_context(|| format!("built-in theme {theme:?}"));
    };
    let path = user_path.display();
    merge_layer(&mut table, &default_table()?, &text)
        .with_context(|| format!("theme file {path}"))?;
    let mut look = read_look(table).with_context(|| format!("theme file {path}"))?;
    look.file_keys = keys_of(&text);
    Ok(look)
}

/// The top-level keys of the user theme file for `theme`, each with whether its value reads. `None`
/// when there is no file, it cannot be read, or it is not TOML.
pub fn theme_file_keys(theme: &str, agent_dir: &Path) -> Option<Arc<BTreeMap<String, bool>>> {
    let path = theme_dir(agent_dir).join(format!("{theme}.toml"));
    keys_of(&read_optional(&path).ok()??)
}

fn keys_of(text: &str) -> Option<Arc<BTreeMap<String, bool>>> {
    let table: toml::Table = toml::from_str(text).ok()?;
    let keys = table.into_iter().map(|(key, value)| {
        let reads = Look::reads_key(&key, value);
        (key, reads)
    });
    Some(Arc::new(keys.collect()))
}

/// `resolve_chat`, except that a user theme file which fails to load, or a name that is neither a
/// built-in nor a file, falls back to the built-in look: the default theme plus the shipped layer for
/// `theme` (none for an unknown name). The fallback prints one stderr line naming the file or the
/// name and the reason. A failure anywhere else (a bad separator in the name, a broken built-in
/// theme) is returned unchanged.
pub fn resolve_chat_lenient(theme: &str, agent_dir: &Path) -> Result<Look> {
    let error = match resolve_chat(theme, agent_dir) {
        Ok(look) => return Ok(look),
        Err(error) => error,
    };
    // `theme file <path>` is the outermost context only when the user layer failed; `unknown theme`
    // when the name has no built-in layer and no file.
    let unknown = error.to_string().starts_with("unknown theme ");
    if !unknown && !error.to_string().starts_with("theme file ") {
        return Err(error);
    }
    let reason = format!("{error:#}")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let shown = if unknown { "default" } else { theme };
    eprintln!("frank: {reason}; using the built-in {shown} theme");
    let mut look =
        read_look(built_in_layers(theme)?).with_context(|| format!("built-in theme {theme:?}"))?;
    look.file_keys = theme_file_keys(theme, agent_dir);
    Ok(look)
}

/// The run's chat look: `resolve_chat` for `theme`, except that `no_themes` (--no-themes) draws the
/// built-in default look and reads no user theme file, so a user file named like a built-in cannot
/// shadow it.
pub fn resolve_run_chat(theme: &str, no_themes: bool, agent_dir: &Path) -> Result<Look> {
    if no_themes {
        return default_look();
    }
    resolve_chat(theme, agent_dir)
}

/// `resolve_run_chat`, with `resolve_chat_lenient`'s fallback for a broken user theme file. With
/// `no_themes` (--no-themes) it draws the built-in default look and reads no user theme file, so a
/// user file named like a built-in cannot shadow it.
pub fn resolve_run_chat_lenient(theme: &str, no_themes: bool, agent_dir: &Path) -> Result<Look> {
    if no_themes {
        return default_look();
    }
    resolve_chat_lenient(theme, agent_dir)
}

/// A run's chat look as a holder keeps it: unparsed while it can only be a built-in one.
#[derive(Clone)]
pub enum RunLook {
    /// No user file takes part. `layer` is the shipped layer's text, or its read error, as it was
    /// at the hold; it is parsed on request.
    BuiltIn {
        layer: Option<std::result::Result<String, String>>,
    },
    /// The look as it was read.
    Read(Arc<Look>),
}

/// The look to hold for a run: `resolve_run_chat_lenient`, falling back to the default look. It
/// parses nothing when the default theme text is the compiled-in one and no user file takes part.
/// Every file the look comes from is read here.
pub fn hold_run_look(theme: &str, no_themes: bool, agent_dir: &Path) -> Result<RunLook> {
    // A name with no built-in layer and no file is not built-in: it goes through
    // `resolve_run_chat_lenient`, which says so before it falls back.
    let built_in = default_text_is_built_in()
        && (no_themes
            || (built_in_theme(theme).is_some()
                && std::fs::metadata(theme_dir(agent_dir).join(format!("{theme}.toml")))
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)));
    if built_in {
        let layer = if no_themes {
            None
        } else {
            built_in_theme(theme)
        };
        return Ok(RunLook::BuiltIn { layer });
    }
    let look = resolve_run_chat_lenient(theme, no_themes, agent_dir).or_else(|_| default_look())?;
    Ok(RunLook::Read(Arc::new(look)))
}

impl RunLook {
    /// The held look. No file is read, so a file edited or created after the hold still shows as a
    /// change on reload. A layer that failed to read, or fails to load, gives the compiled-in
    /// default look.
    pub fn look(&self) -> Result<Arc<Look>> {
        match self {
            Self::Read(look) => Ok(Arc::clone(look)),
            Self::BuiltIn { layer } => {
                let default = built_in_default_table()?;
                let layered = match layer {
                    Some(Ok(text)) => {
                        let mut table = default.clone();
                        merge_layer(&mut table, &default, text)
                            .and_then(|()| read_look(table))
                            .ok()
                    }
                    Some(Err(_)) | None => None,
                };
                let look = match layered {
                    Some(look) => look,
                    None => read_look(default).context("built-in theme \"default\"")?,
                };
                Ok(Arc::new(look))
            }
        }
    }
}

/// The default theme's table, then the shipped layer for `theme` when there is one.
fn built_in_layers(theme: &str) -> Result<toml::Table> {
    let mut table = default_table()?;
    if let Some(text) = built_in_theme(theme) {
        let text = text
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("built-in theme {theme:?}"))?;
        merge_layer(&mut table, &default_table()?, &text)
            .with_context(|| format!("built-in theme {theme:?}"))?;
    }
    Ok(table)
}

/// Rejects a look key left in app.toml under `[chat]` or `[chat.footer]`. The look keys are the
/// keys of the default theme, which sets the whole look, so they are read from there rather than
/// kept in a second list.
pub fn reject_moved_keys(app: &toml::Table) -> Result<()> {
    let default = default_table()?;
    let Some(chat) = app.get("chat").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    for key in chat.keys() {
        // `footer` is a table in the default theme too, and it stays in app.toml.
        if default.get(key).is_some_and(|value| !value.is_table()) {
            bail!("[chat] {key} moved to the theme file; set it in themes/, not app.toml");
        }
    }
    let look_footer = default.get("footer").and_then(toml::Value::as_table);
    if let Some(footer) = chat.get("footer").and_then(toml::Value::as_table) {
        for key in footer.keys() {
            if look_footer.is_some_and(|look| look.contains_key(key)) {
                bail!(
                    "[chat.footer] {key} moved to the theme file; set it in themes/, not app.toml"
                );
            }
        }
    }
    Ok(())
}

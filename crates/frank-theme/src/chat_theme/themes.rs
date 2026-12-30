//! The theme names the chat can draw with: the built-in themes, the user files, and the name `auto`
//! resolves to. It also holds the default theme every named theme layers over.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, OnceLock};

use anyhow::{Context, Result};

use super::Look;
use super::load::{default_table, read_look, resolve_chat};

/// Directory of user themes under the agent directory.
pub fn theme_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("themes")
}

/// Whether the last read of `themes/default.toml` beside the binary found no file, so the look
/// came from the compiled-in copy.
static DEFAULT_FILE_MISSING: AtomicBool = AtomicBool::new(false);

/// The theme file `theme` loads from: the user copy in `theme_dir` when present, else the shipped
/// `themes/<name>.toml` beside the binary. `None` when the look is the built-in one: for
/// `no_themes`, for a name with no user file and no built-in theme, and for `default` when the
/// load found no shipped file and used the compiled-in copy.
pub fn theme_path(theme: &str, no_themes: bool, agent_dir: &Path) -> Option<PathBuf> {
    if no_themes {
        return None;
    }
    let user = theme_dir(agent_dir).join(format!("{theme}.toml"));
    if user.is_file() {
        return Some(user);
    }
    // The panel asks on every paint, so the shipped file is not looked up here: the load
    // recorded whether it was there.
    let shipped = BUILT_IN_THEMES.iter().any(|(name, embedded)| {
        *name == theme && !(embedded.is_some() && DEFAULT_FILE_MISSING.load(Ordering::Relaxed))
    });
    if !shipped {
        return None;
    }
    shipped_dir()
        .ok()
        .map(|dir| dir.join(format!("themes/{theme}.toml")))
}

static SHIPPED_DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// The directory of the assets the install ships beside the binary. The pinned one after
/// [`pin_shipped_dir`], else resolved on every call.
fn shipped_dir() -> Result<PathBuf, String> {
    match SHIPPED_DIR.get() {
        Some(pinned) => pinned.clone(),
        None => resolve_shipped_dir(),
    }
}

/// Resolves the theme asset directory now and keeps it. Only the daemon pins, because it leases
/// its generation; see `frank_fs::assets::pin_shipped_dir`, which this crate has no dependency
/// edge to.
pub fn pin_shipped_dir() {
    SHIPPED_DIR.get_or_init(resolve_shipped_dir);
}

fn resolve_shipped_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("resolve the frank binary for its assets: {error}"))?;
    // A launcher symlink resolves to the generation binary it points at now.
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let dir = exe.parent().ok_or_else(|| {
        format!(
            "the frank binary {} has no parent directory to hold assets/",
            exe.display()
        )
    })?;
    Ok(dir.join("assets"))
}

/// The text of the theme file `rel` beside the binary, read from disk so an edit takes effect
/// without a rebuild. Only a file the install did not ship falls back to `embedded`, when there is
/// one; any other read error is returned naming the path.
fn theme_text(rel: &str, embedded: Option<&str>) -> Result<String, String> {
    let path = shipped_dir()?.join(rel);
    let read = std::fs::read_to_string(&path);
    // Only `default` has a compiled-in copy, so `embedded` marks the read of its file.
    if embedded.is_some() {
        let missing = matches!(&read, Err(error) if error.kind() == std::io::ErrorKind::NotFound);
        DEFAULT_FILE_MISSING.store(missing, Ordering::Relaxed);
    }
    match read {
        Ok(text) => Ok(text),
        Err(error) => match embedded {
            Some(text) if error.kind() == std::io::ErrorKind::NotFound => Ok(text.to_owned()),
            _ => Err(format!("read {}: {error}", path.display())),
        },
    }
}

/// The compiled-in default theme, the fallback when the install did not ship `themes/default.toml`.
const DEFAULT_THEME: &str = include_str!("../../../../assets/themes/default.toml");

/// The default theme's text, from `themes/default.toml` beside the binary. It sets the whole look,
/// so it is the base that every named theme applies over.
pub(super) fn default_theme_text() -> Result<String, String> {
    theme_text("themes/default.toml", Some(DEFAULT_THEME))
}

/// Whether the default theme text on disk, read once per process, is the compiled-in one.
static DEFAULT_IS_BUILT_IN: LazyLock<bool> =
    LazyLock::new(|| default_theme_text().is_ok_and(|text| text == DEFAULT_THEME));

/// Whether the default theme text that was read is the compiled-in one, so it is known to
/// parse without parsing it.
pub(super) fn default_text_is_built_in() -> bool {
    *DEFAULT_IS_BUILT_IN
}

/// The compiled-in default theme's table. No file is read.
pub(super) fn built_in_default_table() -> Result<toml::Table> {
    toml::from_str(DEFAULT_THEME).context("parsing the compiled-in default theme")
}

/// The `theme` setting value that asks the terminal for its own background at startup and draws
/// `chat.lightTheme` or `chat.darkTheme`. `resolve_chat` rejects it on purpose, so a caller that
/// skips `theme_name` fails loudly instead of drawing the dark look.
pub const AUTO_THEME: &str = "auto";

/// The built-in themes, by name, in the order `theme_names` lists them. Each is read from
/// `themes/<name>.toml` beside the binary. Only `default` is compiled in as a fallback, because
/// the default look is needed with no assets directory; the other nine are read from disk alone.
const BUILT_IN_THEMES: [(&str, Option<&str>); 10] = [
    ("default", Some(DEFAULT_THEME)),
    ("classic", None),
    ("light", None),
    ("progress-bars", None),
    ("progress-rail", None),
    ("progress-strip", None),
    ("strip", None),
    ("bars", None),
    ("dusk", None),
    ("paper", None),
];

/// The text of the built-in theme `name`, if `name` is a built-in. See `BUILT_IN_THEMES` for which
/// ones fall back to a compiled-in copy; any other read error is returned.
pub(super) fn built_in_theme(name: &str) -> Option<Result<String, String>> {
    BUILT_IN_THEMES
        .iter()
        .find(|(built_in, _)| *built_in == name)
        .map(|(built_in, embedded)| theme_text(&format!("themes/{built_in}.toml"), *embedded))
}

/// What the terminal said its own background is, recorded once by the chat at startup. `None`
/// until it has been asked, and for a terminal that did not answer.
static LIGHT_BACKGROUND: OnceLock<bool> = OnceLock::new();

/// Records the terminal's answer. The first answer wins: one process talks to one terminal.
pub fn set_light_background(light: bool) {
    let _ = LIGHT_BACKGROUND.set(light);
}

/// The terminal's answer, `None` when it was never asked or did not answer.
pub fn light_background() -> Option<bool> {
    LIGHT_BACKGROUND.get().copied()
}

/// The theme name a choice draws with: every name is itself, and `auto` is `light` when the
/// terminal reported a light background and `dark` otherwise, which includes a terminal that
/// did not answer.
pub fn theme_name<'a>(choice: &'a str, light: &'a str, dark: &'a str) -> &'a str {
    resolved(choice, light, dark, light_background())
}

/// The decision `theme_name` makes, given the terminal's answer. Takes the answer as an argument
/// because the answer is process-wide and first-wins, so a test cannot reach the light branch
/// through `theme_name`.
pub(super) fn resolved<'a>(
    choice: &'a str,
    light: &'a str,
    dark: &'a str,
    light_background: Option<bool>,
) -> &'a str {
    if choice != AUTO_THEME {
        choice
    } else if light_background == Some(true) {
        light
    } else {
        dark
    }
}

/// The theme names a user can pick, the ones the chat can draw with: `auto` first, then the
/// built-ins, then the user files in `theme_dir` sorted by name that `resolve_chat` loads. A user
/// file that shares a built-in's name is listed once, as the built-in, and a user file named `auto`
/// is skipped, because that name is the terminal's own choice. A user file that fails to load (bad
/// TOML, a key outside the look, a separator or `..` in its name) is left out, so `/settings`
/// cannot write it. A directory that cannot be read yields `auto` and the built-ins only.
pub fn theme_names(agent_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = vec![AUTO_THEME.to_owned()];
    names.extend(BUILT_IN_THEMES.iter().map(|(name, _)| (*name).to_owned()));
    let mut user: Vec<String> = std::fs::read_dir(theme_dir(agent_dir))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .filter_map(|path| path.file_stem()?.to_str().map(str::to_owned))
        .filter(|stem| stem != AUTO_THEME && built_in_theme(stem).is_none())
        .filter(|stem| resolve_chat(stem, agent_dir).is_ok())
        .collect();
    user.sort();
    names.extend(user);
    names
}

/// The built-in default look: the base every named theme layers over.
pub fn built_in_look() -> Look {
    default_look().expect("the built-in default theme parses")
}

/// The default theme alone, from its file. A run that draws no named theme uses it, so the look it
/// gets never depends on the `[chat] theme` name.
pub fn default_look() -> Result<Look> {
    read_look(default_table()?).context("built-in theme \"default\"")
}

/// The default look, parsed once per process, from the compiled-in text when the file on disk was
/// that text. A parse error is kept as its message, so every call reports it.
static DEFAULT_LOOK: LazyLock<std::result::Result<Look, String>> = LazyLock::new(|| {
    let look = if *DEFAULT_IS_BUILT_IN {
        built_in_default_table()
            .and_then(|table| read_look(table).context("built-in theme \"default\""))
    } else {
        default_look()
    };
    look.map_err(|error| format!("{error:#}"))
});

/// The shared, already validated look the `task` card draws with.
pub type TaskLook = Rc<&'static Look>;

/// `default_look`, shared. The first call parses it once so a theme error can be reported before
/// a chat captures the look for its task cards.
pub fn default_task_look() -> Result<TaskLook> {
    DEFAULT_LOOK.as_ref().map(Rc::new).map_err(|error| anyhow::anyhow!(error.clone()))
}

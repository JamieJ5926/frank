//! The portal page's stylesheet from the resolved chat theme and `panel.motion`.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use anyhow::Result;
use frank_settings::chat::ChatSettings;
use frank_settings::panel::PanelSettings;
use frank_theme::chat_theme::{self, Look};
use frank_tui::mermaid::ansi::ColorMode;
use frank_tui_chat::chat::palette;
use ratatui::style::Color;

/// The resolved portal stylesheet. An empty `css` leaves the shipped stylesheet unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalTheme {
    pub css: String,
    pub motion: bool,
}

/// The files the theme is read from, with their modified time and length when last resolved.
type Stamp = Vec<(PathBuf, Option<SystemTime>, u64)>;

static CACHE: Mutex<Option<(Stamp, PortalTheme)>> = Mutex::new(None);

/// Resolves the merged settings and chat theme under `agent_dir` into the portal's variables.
/// The settings, `settings.d` and theme files are parsed again only after one of them moved.
pub fn resolve(agent_dir: &Path) -> Result<PortalTheme> {
    let stamp = stamp(agent_dir);
    {
        let cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((seen, theme)) = cache.as_ref()
            && *seen == stamp
        {
            return Ok(theme.clone());
        }
    }
    let theme = resolve_now(agent_dir)?;
    *CACHE.lock().unwrap_or_else(PoisonError::into_inner) = Some((stamp, theme.clone()));
    Ok(theme)
}

fn resolve_now(agent_dir: &Path) -> Result<PortalTheme> {
    let file = agent_dir.join(frank_settings::FILE);
    let loaded = frank_settings::load(&file, &file, false)?;
    let settings = &loaded.settings;
    let chat = settings.get::<ChatSettings>();
    let motion = settings.get::<PanelSettings>().motion;
    let auto = settings.theme == chat_theme::AUTO_THEME;
    let default_look = matches!(settings.theme.as_str(), "auto" | "default")
        && chat.light_theme == "light"
        && chat.dark_theme == "default"
        && !user_theme(agent_dir, &chat.light_theme)
        && !user_theme(agent_dir, &chat.dark_theme);
    if default_look {
        return Ok(PortalTheme {
            css: if motion { String::new() } else { motion_off().to_owned() },
            motion,
        });
    }
    let mut css = if auto {
        // `theme = "auto"`: the page's dark and light states take `chat.darkTheme` and
        // `chat.lightTheme`, and the top-bar theme button switches between them.
        let light = chat_theme::resolve_chat(&chat.light_theme, agent_dir)?;
        let dark = chat_theme::resolve_chat(&chat.dark_theme, agent_dir)?;
        format!(
            "{}\n{}",
            rule("light", &colours(&light, light_bg(&light))),
            rule("dark", &colours(&dark, None))
        )
    } else {
        let look = chat_theme::resolve_chat(&settings.theme, agent_dir)?;
        // A named theme fixes the dark state; the top-bar button still switches to the shipped
        // light palette.
        rule("dark", &colours(&look, light_bg(&look)))
    };
    if !motion {
        css.push_str(motion_off());
    }
    Ok(PortalTheme { css, motion })
}

/// Whether a user theme file overrides the shipped theme `name`.
fn user_theme(agent_dir: &Path, name: &str) -> bool {
    chat_theme::theme_dir(agent_dir).join(format!("{name}.toml")).is_file()
}

/// `settings.toml` (or its `.yaml`/`.yml` twin), every `settings.d/*.toml` and every file under
/// `themes/`, by modified time and length. A file that cannot be stat'd is recorded as absent, so
/// a new file still moves the stamp.
fn stamp(agent_dir: &Path) -> Stamp {
    fn push(target: &mut Stamp, path: &Path) {
        let meta = std::fs::metadata(path).ok();
        target.push((
            path.to_path_buf(),
            meta.as_ref().and_then(|meta| meta.modified().ok()),
            meta.map_or(0, |meta| meta.len()),
        ));
    }
    let mut files: Stamp = Vec::new();
    for name in ["settings.toml", "settings.yaml", "settings.yml"] {
        push(&mut files, &agent_dir.join(name));
    }
    for dir in [agent_dir.join("settings.d"), chat_theme::theme_dir(agent_dir)] {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        paths.sort();
        for path in paths {
            push(&mut files, &path);
        }
    }
    files
}

/// Whether the look reads as a dark page: light text means a dark background.
fn is_dark(look: &Look) -> bool {
    let [r, g, b] = palette::rgb(look.panel_body).map(u16::from);
    r + g + b > 382
}

/// The background a light look with no `panelBg` gets: the portal's shipped light background.
fn light_bg(look: &Look) -> Option<[u8; 3]> {
    let no_bg = matches!(
        palette::terminal_colour(look.panel_bg, ColorMode::Truecolor),
        Color::Reset
    );
    (no_bg && !is_dark(look)).then_some([0xf4, 0xf0, 0xe6])
}

/// One rule for the page state `state` (`light` or `dark`), scoped above the shipped stylesheet.
fn rule(state: &str, vars: &str) -> String {
    format!(":root:root[data-theme=\"{state}\"]{{{vars}}}")
}

/// The variables for one look. A `"default"` colour is the terminal's own, so it sets nothing and
/// the portal keeps its own colour.
fn colours(look: &Look, bg_fallback: Option<[u8; 3]>) -> String {
    let index = |index: u8| Some(palette::rgb(index));
    let colour = |colour| match palette::terminal_colour(colour, ColorMode::Truecolor) {
        Color::Rgb(r, g, b) => Some([r, g, b]),
        Color::Indexed(n) => Some(palette::rgb(n)),
        _ => None,
    };
    let dark = is_dark(look);
    let scheme = if dark { "dark" } else { "light" };
    let own_bg = colour(look.panel_bg);
    let bg = own_bg.or(bg_fallback);
    let mut vars: Vec<String> = [
        ("--bg", bg),
        ("--body", index(look.panel_body)),
        ("--value", index(look.panel_value)),
        ("--label", index(look.panel_label)),
        ("--dim", index(look.panel_tab_dim)),
        ("--line", index(look.panel_border)),
        ("--accent", index(look.panel_title)),
        ("--sel", index(look.panel_tab_selected)),
        ("--ok", colour(look.meter_ok)),
        ("--warm", colour(look.meter_warm)),
        ("--hot", colour(look.meter_hot)),
        ("--tool", colour(look.status_tool)),
        ("--blue", colour(look.meter_cool)),
    ]
    .into_iter()
    .filter_map(|(name, rgb)| rgb.map(|[r, g, b]| format!("{name}:#{r:02x}{g:02x}{b:02x}")))
    .collect();
    if own_bg.is_none() && bg_fallback.is_some() {
        vars.push("--raise:#e9e2d1;--on-accent:#1c1b19;--sunk:color-mix(in srgb, var(--bg) 55%, var(--raise))".to_owned());
    } else if let Some([r, g, b]) = bg {
        let on = if u32::from(r) + u32::from(g) + u32::from(b) > 382 {
            "#1c1b19"
        } else {
            "#f4f0e6"
        };
        let sunk = if dark {
            "color-mix(in srgb, var(--bg) 84%, rgb(16 14 10))"
        } else {
            "color-mix(in srgb, var(--bg) 55%, var(--raise))"
        };
        vars.push(format!("--on-accent:{on};--sunk:{sunk}"));
    }
    format!("color-scheme:{scheme};{}", vars.join(";"))
}

/// `panel.motion = false`: no page animation or transition, as the page's reduced-motion rule does.
fn motion_off() -> &'static str {
    "*,*::before,*::after{animation:none!important;transition:none!important}"
}

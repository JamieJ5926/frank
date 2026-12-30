//! Builds the animation engine's config from the `fx` settings and the theme's per-surface
//! colours: the effect, timing and easing come from settings, the colour from the theme.

use anyhow::{Context, Result, ensure};
use frank_settings::Settings;
use frank_settings::{
    fx::{FxPresetsSettings, FxSettings},
    panel::PanelSettings,
};
use frank_theme::chat_theme::{self, FxColour};
use frank_tui::fx::{Easing, FxConfig, FxEffect, FxEntry, FxPart, FxSurface, UnknownName};

/// The theme colour of `surface`, `None` when the theme leaves it to the terminal.
fn colour(theme: &chat_theme::Look, surface: FxSurface) -> Option<u8> {
    let colour: FxColour = match surface {
        FxSurface::Startup => theme.fx_splash,
        FxSurface::NewMessage => theme.fx_pulse,
        FxSurface::TabSwitch => theme.fx_flash,
        FxSurface::ToolDone => theme.fx_tool_done,
        FxSurface::ToolFailed => theme.fx_tool_failed,
        FxSurface::ToolRunning => theme.fx_tool_running,
        FxSurface::PanelOpen => theme.fx_panel_open,
        FxSurface::PanelClose => theme.fx_panel_close,
        FxSurface::PopupOpen => theme.fx_popup_open,
        FxSurface::AskPicker => theme.fx_ask_picker,
        FxSurface::Error => theme.fx_error,
        FxSurface::Compaction | FxSurface::Compacting => theme.fx_compaction,
        FxSurface::ChildFinished => theme.fx_child_finished,
        FxSurface::FooterActivity => theme.fx_footer_activity,
        FxSurface::TopbarUsage => theme.fx_topbar_usage,
        FxSurface::NewRow => theme.fx_flash,
    };
    colour.index()
}

/// The engine config for the current settings and theme. A surface's preset must name a built-in
/// or an `fxPresets` row; a bad preset, effect, easing or part is an error naming its key.
pub fn fx_config(settings: &Settings, theme: &chat_theme::Look) -> Result<FxConfig> {
    let sources = settings.get::<FxSettings>().entries();
    let presets = settings.get::<FxPresetsSettings>();
    let mut entries = FxConfig::off().entries;
    for surface in FxSurface::ALL {
        let (name, source) = sources[surface.index()];
        let (effect, duration_ms, easing) = presets
            .get(&source.preset)
            .ok_or_else(|| UnknownName(source.preset.clone()))
            .with_context(|| format!("fx.{name}.preset"))?;
        let preset = &source.preset;
        let parsed = effect
            .parse::<FxEffect>()
            .with_context(|| format!("fxPresets.{preset}.effect"))?;
        ensure!(
            !parsed.loops() || matches!(surface, FxSurface::ToolRunning | FxSurface::Compacting),
            "fx.{name}.preset: {preset} plays the looping effect {effect}; only toolRunning and compacting can name a looping effect, because nothing else stops it"
        );
        entries[surface.index()] = FxEntry {
            effect: parsed,
            duration_ms,
            easing: easing
                .parse::<Easing>()
                .with_context(|| format!("fxPresets.{preset}.easing"))?,
            part: source
                .part
                .parse::<FxPart>()
                .with_context(|| format!("fx.{name}.part"))?,
            looping: source.r#loop,
            colour: colour(theme, surface),
        };
    }
    Ok(FxConfig {
        motion: settings.get::<PanelSettings>().motion,
        frame_ms: settings.get::<PanelSettings>().fx_frame_ms,
        entries,
    })
}


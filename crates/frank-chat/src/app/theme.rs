use super::super::cmd_settings;
use super::super::fx_map;
use super::super::look_map;
use super::super::remote::RemoteChat as Chat;
use super::super::state::{Overlay, Pick};
use super::startup::check_look;
use super::wake::Flow;
use anyhow::Result;
use frank_runtime::runtime::setup::Setup;
use frank_settings::{ChatDesign, chat::ChatSettings, fx::FxPresetsSettings, panel::PanelSettings};
use frank_theme::chat_theme;
use frank_tui_chat::chat::Look;
use std::time::Duration;

/// Registers the sidebar's reply renderer with `look`, so streamed Agents-tab replies draw in the
/// chat's current theme. Called at start-up and after every look swap.
pub(crate) fn register_reply_renderer(look: &Look) {
    let reply_look = look.clone();
    frank_sidebar::set_reply_renderer(Box::new(move |text, width| {
        frank_tui_chat::chat::transcript::reply_lines(text, &reply_look, width)
    }));
}

impl super::Ui<'_> {
    /// Looks at the files the look is read from and applies them when one moved. A file that no
    /// longer loads posts one error and keeps the look on screen; the next edit tries again.
    /// Returns whether the screen needs a draw. Only the look, prefs, texts, animation settings and
    /// the task card pin are swapped, so a running turn and its children are untouched.
    pub(in crate::app) fn poll_look(&mut self, chat: &Chat) -> bool {
        self.look_at = tokio::time::Instant::now() + self.prefs.look_poll;
        if !self.look_files.changed() {
            return false;
        }
        if let Err(error) = self.apply_theme(chat.trust_override()) {
            self.state.push_error(format!("{error:#}"));
        }
        true
    }
    /// Loads the settings and applies them, as `apply_setup` does.
    pub(in crate::app) fn apply_theme(&mut self, trust: Option<bool>) -> Result<()> {
        self.apply_setup(&Setup::load(trust)?)
    }
    /// Takes the chat's preferences, look, and animation settings from `setup`, so the chat repaints
    /// in the new look at once: the border and the text table. It runs after a `/settings` pick and
    /// when `poll_look` sees a settings or theme file change. The key bindings are not re-read. The
    /// agents already built keep the look they started with.
    pub(in crate::app) fn apply_setup(&mut self, setup: &Setup) -> Result<()> {
        let panel = setup.loaded.settings.get::<PanelSettings>();
        frank_sidebar::set_agents_chat_split_enabled(panel.agents_chat_split);
        let prefs = self.prefs.with_settings(self.app, &setup.loaded.settings);
        let (look, theme) =
            match look_map::look_resolved(&prefs, &self.app.text_table, self.agent_dir) {
                Ok(painted) => painted,
                Err(error) => {
                    if prefs.theme == self.prefs.theme && !prefs.no_themes {
                        self.mark_held_theme();
                    }
                    return Err(error);
                }
            };
        check_look(&look)?;
        let fx = fx_map::fx_config(&setup.loaded.settings, &theme)?;
        self.prefs = prefs;
        self.look = look;
        register_reply_renderer(&self.look);
        self.state.set_texts(theme);
        self.state
            .set_redesign(self.prefs.design == ChatDesign::Redesign);
        self.state.sidebar.fx_set_config(fx);
        self.fx_presets = setup.loaded.settings.get::<FxPresetsSettings>().clone();
        self.pin_task_card = setup.loaded.settings.get::<ChatSettings>().pin_task_card;
        self.preview_frame = Duration::from_millis(panel.fx_frame_ms.max(1));
        self.preview_motion = panel.motion;
        if self.state.sidebar.set_panel_design(panel.design) {
            self.panel_shown = None;
        }
        // The side panel's Settings rows and its snapshot were read under the old settings and look;
        // drop both so the next tick reads and redraws them with the new store contents.
        self.settings_rows = None;
        self.panel_shown = None;
        self.look_files.absorb();
        Ok(())
    }
    /// Tells the held look which keys its theme file sets now, so the Theme tab names a slot that
    /// stopped loading. The held colours stay.
    fn mark_held_theme(&mut self) {
        let keys = chat_theme::theme_file_keys(&self.prefs.theme, self.agent_dir);
        self.look.theme.file_keys = keys.clone();
        self.look.panel.theme.file_keys = keys.clone();
        let mut texts = self.state.texts().clone();
        texts.file_keys = keys;
        self.state.set_texts(texts);
        self.panel_shown = None;
    }
    /// The `/theme` row the picker highlights, as a preview: the chat repaints in it while the
    /// cursor sits there. Every other picker, and a `/theme` picker with no row, previews nothing.
    pub(in crate::app) fn theme_preview(&self) -> Flow {
        match &self.state.overlay {
            Overlay::Pick {
                kind: Pick::Theme,
                list,
                ..
            } => match list.selected() {
                Some(row) if !row.value.is_empty() => Flow::Preview(row.value.clone()),
                _ => Flow::Continue,
            },
            _ => Flow::Continue,
        }
    }
    /// Repaints the chat in the theme a `/theme` row names. Nothing is written, and the prefs keep
    /// the theme the settings name, so closing the picker restores it without a reload.
    pub(in crate::app) fn preview_theme(&mut self, choice: &str) {
        let name = chat_theme::theme_name(choice, &self.prefs.light_theme, &self.prefs.dark_theme);
        let painted = look_map::look_named(&self.prefs, &self.app.text_table, self.agent_dir, name);
        self.paint_theme(painted);
    }
    /// Repaints the chat in the theme the settings name, undoing a `/theme` preview.
    pub(in crate::app) fn restore_theme(&mut self) {
        let painted = look_map::look_resolved(&self.prefs, &self.app.text_table, self.agent_dir);
        self.paint_theme(painted);
    }
    /// Puts a painted look on the screen. An error is posted and the chat keeps the look it has.
    pub(in crate::app) fn paint_theme(&mut self, painted: Result<(Look, chat_theme::Look)>) {
        match painted.and_then(|(look, theme)| check_look(&look).map(|()| (look, theme))) {
            Ok((look, theme)) => {
                self.look = look;
                register_reply_renderer(&self.look);
                self.state.set_texts(theme);
            }
            Err(error) => self.state.push_error(format!("{error:#}")),
        }
    }
    /// Writes the `theme` setting to the file that sets it (the project file when the project sets
    /// it, else global), posts the notice `/settings` posts for a theme pick, and repaints the chat in it.
    pub(in crate::app) fn choose_theme(&mut self, name: &str, chat: &Chat) {
        let trust = chat.trust_override();
        let who = frank_settings::who_user("config-tab", chat.session_id().as_deref());
        let written = Setup::load(trust).and_then(|setup| {
            let path = setup
                .loaded
                .write_path("theme", &setup.global_file)
                .map_err(anyhow::Error::msg)?;
            frank_settings::write_value_as(path, "theme", name, &who)
        });
        match written {
            Ok(()) => {
                let cycle = cmd_settings::Cycle {
                    id: "theme",
                    value: name.to_owned(),
                };
                self.state.push_notice(cycle.notice());
                if let Err(error) = self.apply_theme(trust) {
                    self.state.push_error(format!("{error:#}"));
                }
            }
            Err(error) => {
                self.restore_theme();
                self.state.push_error(format!("{error:#}"));
            }
        }
    }
    /// Ctrl-L flips between the configured `chat.lightTheme` and `chat.darkTheme` names and saves
    /// the pick as `theme`. Writing the literal `light` or `dark` would name a theme that is not
    /// built in.
    pub(in crate::app) fn toggle_light_dark(&mut self, chat: &Chat) {
        let light = self.prefs.light_theme.clone();
        let dark = self.prefs.dark_theme.clone();
        let current = chat_theme::theme_name(&self.prefs.theme_choice, &light, &dark).to_owned();
        let next = if current == light { dark } else { light };
        self.choose_theme(&next, chat);
    }
    /// The Theme tab's queued key: `t` advances the `theme` setting to the next name in
    /// `theme_names` through `choose_theme`, and `r` re-reads the selected theme file from disk
    /// through `apply_theme`.
    pub(super) fn apply_theme_key(&mut self, chat: &Chat) {
        use frank_panel::tabs::theme::{TabKey, tab_key};
        let Some(key) = frank_sidebar::take_theme_key().and_then(tab_key) else {
            return;
        };
        let trust = chat.trust_override();
        match key {
            TabKey::Next => {
                let names = frank_theme::chat_theme::theme_names(self.agent_dir);
                let next = names
                    .iter()
                    .position(|name| name.as_str() == self.prefs.theme_choice.as_str())
                    .map_or(names.first(), |index| names.get((index + 1) % names.len()));
                if let Some(name) = next {
                    self.choose_theme(name, chat);
                }
            }
            TabKey::Reread => {
                if let Err(error) = self.apply_theme(trust) {
                    self.state.push_error(format!("{error:#}"));
                }
            }
        }
    }
}

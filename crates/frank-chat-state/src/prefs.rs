//! The chat's resolved preferences, built once from three sources: the settings layers (the theme
//! name, the timestamp zone, the footer segments and the list heights), app.toml (the scroll
//! overlap and the footer's number formats) and the keybindings files. The chat loop reads this
//! one struct instead of threading the three through.

use frank_settings::chat::{ChatSettings, TabScope};
use frank_settings::fx;
use frank_settings::tool_tuning::ReadToolSettings;
use frank_settings::tui::TuiSettings;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use frank_config::app::{AppDoc, FooterConfig};
use frank_settings::{
    ChatDesign, Settings,
    chat::{BusyEnter, FooterSegment, Hyperlinks, TimestampZone},
    panel::PanelSettings,
};

use frank_chat_input::keymap::ChatKeys;

pub struct ChatPrefs {
    /// The named theme whose look applies: the `theme` setting, with `auto` resolved by the
    /// terminal's background.
    pub theme: String,
    /// The run's `--no-themes`: the `theme` setting is not read and the built-in look draws.
    pub no_themes: bool,
    /// The `theme` setting as the user set it, a theme name or `auto`.
    pub theme_choice: String,
    /// The theme `auto` draws with on a light terminal, from `chat.lightTheme`.
    pub light_theme: String,
    /// The theme `auto` draws with on a dark terminal, from `chat.darkTheme`.
    pub dark_theme: String,
    /// The clock for chat timestamps, from the `chat.timestampZone` setting.
    pub timestamp_zone: TimestampZone,
    /// The footer's segments in drawing order, from the `chat.footer.segments` setting.
    pub segments: Vec<FooterSegment>,
    /// The redesign footer's segments in drawing order, from the `chat.footer.redesignSegments`
    /// setting. Only the redesign look draws them.
    pub redesign_segments: Vec<FooterSegment>,
    /// Seconds the activity slot shows one running activity before it moves to the next.
    pub activity_rotate_secs: u64,
    /// Whether the top bar draws above the transcript, from `chat.topbar.enabled`.
    pub topbar_enabled: bool,
    /// The top bar's segments in drawing order, from `chat.topbar.segments`.
    pub topbar_segments: Vec<FooterSegment>,
    /// The input box's top-border segments on the left, from `chat.inputBorder.left`.
    pub input_border_left: Vec<FooterSegment>,
    /// The input box's top-border segments on the right, from `chat.inputBorder.right`.
    pub input_border_right: Vec<FooterSegment>,
    /// Columns of a session tab's label drawn before it ends in an ellipsis, from
    /// `chat.topbar.tabLabelWidth`.
    pub topbar_tab_label_width: usize,
    /// Most session tabs the top bar draws, from `chat.topbar.tabCount`.
    pub topbar_tab_count: usize,
    /// Which sessions the top bar's tabs list, from `chat.topbar.tabScope`.
    pub topbar_tab_scope: TabScope,
    /// The prompt template whose send marks the session orchestrated, from `chat.orchestratePrompt`.
    pub orchestrate_prompt: String,
    /// Rows shown in the slash-command list before it scrolls, from `chat.selectMaxVisible`.
    pub select_max_visible: usize,
    /// Rows shown in the `/model` and `/thinking` pickers before they scroll, from
    /// `chat.pickerMaxVisible`.
    pub picker_max_visible: usize,
    /// `chat.inputMaxHeightPercent`.
    pub input_max_height_percent: usize,
    /// The most direct entries a `@dir/` mention lists, from `chat.folderMentionMaxEntries`.
    pub folder_mention_max_entries: usize,
    /// Milliseconds a second press of the quit key confirms a quit, from `chat.quitConfirmMs`.
    pub quit_confirm_ms: u64,
    /// Milliseconds a second press of the interrupt key confirms stopping a reply, from
    /// `chat.cancelConfirmMs`. `0` stops on one press.
    pub cancel_confirm_ms: u64,
    /// The command `/copy` runs with the last reply on its stdin, from `chat.copyCommand`.
    pub copy_command: String,
    /// The editor command the input's external-editor key and a lone-`$` line run, from `chat.externalEditor`. Empty means `$EDITOR`, then `$VISUAL`, then `vi`.
    pub external_editor: String,
    /// The program `/tab` and the session picker's new-tab key start, from `chat.newTabCommand`. Empty opens nothing.
    pub new_tab_command: Vec<String>,
    /// Whether letting go of a drag selection copies it, from `chat.copyOnSelect`.
    pub copy_on_select: bool,
    /// Milliseconds the status row shows the selection-copied notice, from `chat.copyNoticeMs`.
    pub copy_notice_ms: u64,
    /// How long a usage reading stands before the top bar re-reads the metrics index, from
    /// `chat.usageRefreshSecs`.
    pub usage_refresh: Duration,
    /// Milliseconds the status row shows a child-view message while a child is open, from
    /// `chat.childNoticeMs`; `0` shows none.
    pub child_notice_ms: u64,
    /// Whether thinking blocks are hidden, from `chat.hideThinkingBlock`. `ctrl+t` flips it.
    pub hide_thinking_block: bool,
    /// Whether thinking blocks start expanded, from chat.expandThinking. app.thinking.expand flips the live state, not this.
    pub expand_thinking: bool,
    /// Whether a pasted image draws its thumbnail in the transcript, from `chat.pastedImages`.
    pub pasted_images: bool,
    /// Most columns a pasted image's thumbnail takes, from `chat.pastedImageMaxCols`.
    pub pasted_image_max_cols: u16,
    /// Most text rows a pasted image's thumbnail takes, from `chat.pastedImageMaxRows`.
    pub pasted_image_max_rows: u16,
    /// Whether a skill read draws a Skill card, from `chat.skillCards`.
    pub skill_cards: bool,
    /// Whether a fenced mermaid block is drawn as a diagram, from `chat.diagrams`.
    pub diagrams: bool,
    /// Whether the chat draws the Rules card, from `panel.rulesCard`. Off, the card is kept for the side panel's Rules tab and not drawn.
    pub rules_card: bool,
    /// Whether the Rules card draws a decision line per decision-model call and per regex or code check, from `chat.showDecisions`.
    pub show_decisions: bool,
    /// Rows the chat transcript keeps, from `chat.transcriptKeepRows`.
    pub transcript_keep_rows: usize,
    /// Whether the idle hint row draws, from `chat.keyHints`.
    pub key_hints: bool,
    /// Whether an empty chat draws the startup wordmark, from `chat.startupWordmark`.
    pub startup_wordmark: bool,
    /// The lettering the startup wordmark is drawn in, from `fx.startup.wordmark`.
    pub startup_lettering: frank_tui::wordmark::Lettering,
    /// Whether a refresh that resumes the chat on a new build prints that build's changelog after the
    /// resumed notice, from `chat.resumedChangelog`.
    pub resumed_changelog: bool,
    /// `panel.motion` is off: the chat's spinners hold frame 0 and no animation tick arms.
    pub static_spinner: bool,
    /// `panel.focusMark`: the focused pane draws its border in `focusAccent`, the others in `panelBorder`.
    pub focus_mark: bool,
    /// How often a pending `/restart` looks at the running jobs, from `chat.restartPollMs`; never zero.
    pub restart_poll: Duration,
    /// How often an idle chat stats the settings and theme files, from `chat.lookPollMs`; never zero.
    pub look_poll: Duration,
    /// How often an idle chat looks for agent mail, from `chat.hubPollMs`; never zero.
    pub hub_poll: Duration,
    /// The clock period with `panel.motion` off, from `chat.staticTickMs`; never zero.
    pub static_tick: Duration,
    /// What the send key queues while a reply runs, from `chat.busyEnter`.
    pub busy_enter: BusyEnter,
    /// Whether link text is an OSC 8 hyperlink with its URL hidden: `chat.hyperlinks`, with `auto`
    /// resolved from the terminal's environment.
    pub hyperlinks: bool,
    /// Which chat design draws, from `chat.design`: `classic` is the old look, `redesign` the new one.
    pub design: ChatDesign,
    /// Least screen width in columns at which the redesign draws its sidebar column, from `chat.sidebarMinCols`.
    pub sidebar_min_cols: u16,
    /// Width in columns of the redesign's sidebar column, divider included, from `chat.sidebarCols`.
    pub sidebar_cols: u16,
    /// The most width the native surface's cards and composer take, a Tern width: `chat.nativeSurfaceWidth`.
    pub native_surface_width: String,
    /// Whether the input takes vim keys, from `tui.vimMode`.
    pub vim_mode: bool,
    /// The `read` limits, which also bound an image pasted with Ctrl+V.
    pub read: ReadToolSettings,
    /// The `[tools]` output limits; a file `@`-mentioned in a chat message is cut to them, as `read` cuts it.
    pub tools: frank_fmt::truncate::ToolLimits,
    /// Rows a page scroll keeps from the previous page, from app.toml `[chat]`.
    pub scroll_page_overlap_rows: usize,
    pub input_history_limit: usize,
    /// Prompts the history file keeps, from `chat.inputHistoryFileLimit`; `0` is off.
    pub input_history_file_limit: usize,
    /// The longest prompt the history file stores, from `chat.inputHistoryEntryMaxBytes`.
    pub input_history_entry_max_bytes: usize,
    /// The footer's number formats, from app.toml `[chat.footer]`.
    pub footer: FooterConfig,
    /// The chat's key bindings, from the embedded keybindings file and the agent directory's.
    pub keys: ChatKeys,
}

impl ChatPrefs {
    /// Builds the prefs from the app config, the loaded settings, the agent directory and the run's
    /// `--no-themes` flag, which the `theme` setting yields to. The warnings name each keybindings
    /// entry the load ignored.
    pub fn resolve(
        app: &AppDoc,
        settings: &Settings,
        agent_dir: &Path,
        no_themes: bool,
    ) -> Result<(Self, Vec<String>)> {
        let (keys, warnings) = ChatKeys::resolve(agent_dir)?;
        Ok((
            Self::from_settings(app, settings, keys, no_themes),
            warnings,
        ))
    }

    /// These preferences with the values the settings layers name now, keeping the resolved key
    /// bindings and the run's `--no-themes`: a settings change never re-reads the keybindings file.
    pub fn with_settings(&self, app: &AppDoc, settings: &Settings) -> Self {
        Self::from_settings(app, settings, self.keys.clone(), self.no_themes)
    }

    fn from_settings(app: &AppDoc, settings: &Settings, keys: ChatKeys, no_themes: bool) -> Self {
        Self {
            theme: settings.theme_name().to_owned(),
            no_themes,
            theme_choice: settings.theme.clone(),
            light_theme: settings.get::<ChatSettings>().light_theme.clone(),
            dark_theme: settings.get::<ChatSettings>().dark_theme.clone(),
            timestamp_zone: settings.get::<ChatSettings>().timestamp_zone,
            segments: settings.get::<ChatSettings>().footer.segments.clone(),
            redesign_segments: settings
                .get::<ChatSettings>()
                .footer
                .redesign_segments
                .clone(),
            activity_rotate_secs: settings.get::<ChatSettings>().footer.activity_rotate_secs,
            topbar_enabled: settings.get::<ChatSettings>().topbar.enabled,
            topbar_segments: settings.get::<ChatSettings>().topbar.segments.clone(),
            input_border_left: settings.get::<ChatSettings>().input_border.left.clone(),
            input_border_right: settings.get::<ChatSettings>().input_border.right.clone(),
            topbar_tab_label_width: settings.get::<ChatSettings>().topbar.tab_label_width,
            topbar_tab_count: settings.get::<ChatSettings>().topbar.tab_count,
            topbar_tab_scope: settings.get::<ChatSettings>().topbar.tab_scope,
            orchestrate_prompt: settings.get::<ChatSettings>().orchestrate_prompt.clone(),
            select_max_visible: settings.get::<ChatSettings>().select_max_visible,
            picker_max_visible: settings.get::<ChatSettings>().picker_max_visible,
            input_max_height_percent: settings.get::<ChatSettings>().input_max_height_percent,
            folder_mention_max_entries: settings.get::<ChatSettings>().folder_mention_max_entries,
            quit_confirm_ms: settings.get::<ChatSettings>().quit_confirm_ms,
            cancel_confirm_ms: settings.get::<ChatSettings>().cancel_confirm_ms,
            copy_command: settings.get::<ChatSettings>().copy_command.clone(),
            external_editor: settings.get::<ChatSettings>().external_editor.clone(),
            new_tab_command: settings.get::<ChatSettings>().new_tab_command.clone(),
            copy_on_select: settings.get::<ChatSettings>().copy_on_select,
            copy_notice_ms: settings.get::<ChatSettings>().copy_notice_ms,
            usage_refresh: Duration::from_secs(
                settings.get::<ChatSettings>().usage_refresh_secs.get(),
            ),
            child_notice_ms: settings.get::<ChatSettings>().child_notice_ms,
            hyperlinks: hyperlinks_enabled(settings.get::<ChatSettings>().hyperlinks),
            design: settings.get::<ChatSettings>().design,
            sidebar_min_cols: settings.get::<ChatSettings>().sidebar_min_cols,
            sidebar_cols: settings.get::<ChatSettings>().sidebar_cols,
            native_surface_width: settings.get::<ChatSettings>().native_surface_width.clone(),
            key_hints: settings.get::<ChatSettings>().key_hints,
            startup_wordmark: settings.get::<ChatSettings>().startup_wordmark,
            // The settings load has refused any other name.
            startup_lettering: fx::value(settings, "fx.startup.wordmark")
                .and_then(|name| name.parse().ok())
                .unwrap_or_default(),
            resumed_changelog: settings.get::<ChatSettings>().resumed_changelog,
            hide_thinking_block: settings.get::<ChatSettings>().hide_thinking_block,
            expand_thinking: settings.get::<ChatSettings>().expand_thinking,
            pasted_images: settings.get::<ChatSettings>().pasted_images,
            pasted_image_max_cols: settings.get::<ChatSettings>().pasted_image_max_cols,
            pasted_image_max_rows: settings.get::<ChatSettings>().pasted_image_max_rows,
            skill_cards: settings.get::<ChatSettings>().skill_cards,
            diagrams: settings.get::<ChatSettings>().diagrams,
            rules_card: settings.get::<PanelSettings>().rules_card,
            show_decisions: settings.get::<ChatSettings>().show_decisions,
            static_spinner: !settings.get::<PanelSettings>().motion,
            focus_mark: settings.get::<PanelSettings>().focus_mark,
            restart_poll: Duration::from_millis(
                settings.get::<ChatSettings>().restart_poll_ms.max(1),
            ),
            look_poll: Duration::from_millis(settings.get::<ChatSettings>().look_poll_ms.max(1)),
            hub_poll: Duration::from_millis(settings.get::<ChatSettings>().hub_poll_ms.max(1)),
            static_tick: Duration::from_millis(
                settings.get::<ChatSettings>().static_tick_ms.max(1),
            ),
            transcript_keep_rows: settings.get::<ChatSettings>().transcript_keep_rows,
            busy_enter: settings.get::<ChatSettings>().busy_enter,
            vim_mode: settings.get::<TuiSettings>().vim_mode,
            read: settings.get::<ReadToolSettings>().clone(),
            tools: app.tools,
            scroll_page_overlap_rows: app.chat.scroll_page_overlap_rows,
            input_history_limit: app.chat.input_history_limit,
            input_history_file_limit: settings.get::<ChatSettings>().input_history_file_limit,
            input_history_entry_max_bytes: settings
                .get::<ChatSettings>()
                .input_history_entry_max_bytes,
            footer: app.chat.footer.clone(),
            keys,
        }
    }
}

/// Resolves `chat.hyperlinks`. `auto` follows pi-mono `packages/tui/src/terminal-image.ts`
/// `detectCapabilities`: tmux when its client lists `hyperlinks`, `screen` never, then the
/// terminals known to draw OSC 8 by their environment markers.
fn hyperlinks_enabled(setting: Hyperlinks) -> bool {
    match setting {
        Hyperlinks::On => true,
        Hyperlinks::Off => false,
        Hyperlinks::Auto => terminal_draws_hyperlinks(
            |name| std::env::var(name).ok().filter(|value| !value.is_empty()),
            tmux_forwards_hyperlinks,
        ),
    }
}

fn terminal_draws_hyperlinks(
    env: impl Fn(&str) -> Option<String>,
    tmux_forwards: impl FnOnce() -> bool,
) -> bool {
    let lower = |name: &str| env(name).unwrap_or_default().to_lowercase();
    let (program, term, emulator) = (
        lower("TERM_PROGRAM"),
        lower("TERM"),
        lower("TERMINAL_EMULATOR"),
    );
    if env("TMUX").is_some() || term.starts_with("tmux") {
        return tmux_forwards();
    }
    if term.starts_with("screen") || emulator == "jetbrains-jediterm" {
        return false;
    }
    let marked = [
        "KITTY_WINDOW_ID",
        "GHOSTTY_RESOURCES_DIR",
        "WEZTERM_PANE",
        "WARP_SESSION_ID",
        "WARP_TERMINAL_SESSION_UUID",
        "ITERM_SESSION_ID",
        "WT_SESSION",
    ]
    .iter()
    .any(|name| env(name).is_some());
    marked
        || term.contains("ghostty")
        || [
            "kitty",
            "ghostty",
            "wezterm",
            "warpterminal",
            "iterm.app",
            "vscode",
            "alacritty",
        ]
        .contains(&program.as_str())
}

fn tmux_forwards_hyperlinks() -> bool {
    std::process::Command::new("tmux")
        .args(["display-message", "-p", "#{client_termfeatures}"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .is_some_and(|out| {
            String::from_utf8_lossy(&out.stdout)
                .split(',')
                .any(|feature| feature.trim() == "hyperlinks")
        })
}

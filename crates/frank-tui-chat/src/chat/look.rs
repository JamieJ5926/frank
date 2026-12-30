//! The chat look: every colour, glyph, label and limit the chat screen draws. The values come from
//! the theme files: the embedded `assets/themes/default.toml` merged with the named theme, loaded
//! into frank-types' `ChatLook` by frank-theme. The `[chat]` table in app.toml holds no look values.
//! This type has no defaults. The footer is the exception: its segments and number formats come from
//! app.toml, its unit and model templates from the `[tui.footer]` text table, and its segment
//! label templates from the theme (see `FooterLook`).

use frank_chat_look::ChatLook;
use ratatui::style::Modifier;

pub use frank_chat_look::TopbarStyle;

use super::footer::Segment;
use super::model::BusyPhase;

/// One busy phase's spinner as the status row draws it: its frames, the time one frame lasts and
/// its colour.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BusySpinner {
    pub frames: Vec<String>,
    pub interval_ms: u64,
    pub colour: u8,
}

/// The status row's spinner for each busy phase.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BusySpinners {
    pub thinking: BusySpinner,
    pub replying: BusySpinner,
    pub tool: BusySpinner,
    pub retry: BusySpinner,
    pub compacting: BusySpinner,
    pub reattaching: BusySpinner,
}

impl BusySpinners {
    /// The spinner a busy phase draws with. The only place a phase picks its spinner.
    pub fn for_phase(&self, phase: BusyPhase) -> &BusySpinner {
        match phase {
            BusyPhase::Thinking => &self.thinking,
            BusyPhase::Replying => &self.replying,
            BusyPhase::Tool => &self.tool,
            BusyPhase::Retry => &self.retry,
            BusyPhase::Compacting => &self.compacting,
            BusyPhase::Reattaching => &self.reattaching,
        }
    }
}

/// Colours are 256-colour palette indices (`Color::Indexed`). Glyphs and labels are drawn as given.
/// The theme's values are in `theme`; the fields here are the ones the painter derives or holds itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Look {
    /// Every value the theme files set, flat, as frank-types' `ChatLook` holds them.
    pub theme: ChatLook,
    /// Modifiers on the answer editor's cursor cell.
    pub ask_edit_cursor_style: Modifier,
    /// The help line under the ask picker's answer editor.
    pub ask_editor_help: String,
    /// The help line under the ask picker's options.
    pub ask_help: String,
    /// The help line under the options of an ask with a preview card: the approve and deny keys, then `ask_help`.
    pub ask_preview_help: String,
    /// `ask_preview_help` with the theme's `askHelpTwice`, drawn while the interrupt key would stop a running reply.
    pub ask_preview_help_twice: String,
    /// `ask_preview_help` while a draft holds the input box: no hint for a printable approve or deny key.
    pub ask_preview_draft_help: String,
    /// `ask_preview_draft_help` with the theme's `askHelpTwice`.
    pub ask_preview_draft_help_twice: String,
    /// Modifiers on the input box while the ask picker owns the keys.
    pub ask_input_style: Modifier,
    pub bold_style: Modifier,
    /// Each busy phase's spinner, its own keys falling back to the shared spinner keys.
    pub busy_spinners: BusySpinners,
    pub expand_key_label: String,
    /// The key that expands thinking blocks alone (`app.thinking.expand`).
    pub thinking_expand_key_label: String,
    /// The footer look: its segments and number formats, and its templates from the text table.
    pub footer: FooterLook,
    /// The lowest heading level that draws its `#` marks; levels above it show bold words only.
    pub heading_marks_from: u8,
    pub heading_marks_style: Modifier,
    pub heading1_style: Modifier,
    pub heading2_style: Modifier,
    pub heading3_style: Modifier,
    /// Whether a thinking block is drawn in the transcript; the `chat.hideThinkingBlock` setting and the `app.thinking.toggle` key set it.
    pub hide_thinking: bool,
    /// Whether a model's read of a skill (`skill://name`) draws a `Skill` card title; the `chat.skillCards` setting sets it.
    pub skill_cards: bool,
    /// Whether a fenced mermaid block is drawn by frank_tui::mermaid; the `chat.diagrams` setting sets it, and it is off by default.
    pub diagrams: bool,
    /// Whether the chat draws the Rules card; the `panel.rulesCard` setting sets it.
    pub rules_card: bool,
    /// Whether the Rules card draws a decision line per decision-model call and per regex or code
    /// check; the `chat.showDecisions` setting sets it, and it is on by default.
    pub show_decisions: bool,
    /// Whether link text is an OSC 8 hyperlink with its URL hidden; from `chat.hyperlinks`.
    pub hyperlinks: bool,
    /// Whether the chat draws the redesign; from `chat.design` (`redesign`).
    pub redesign: bool,
    /// Whether the interrupt key takes two presses to stop a reply; from `chat.cancelConfirmMs` (above 0).
    pub interrupt_twice: bool,
    /// Least screen width in columns at which the redesign draws its sidebar column; from `chat.sidebarMinCols`.
    pub sidebar_min_cols: u16,
    /// Width in columns of the redesign's sidebar column, divider included; from `chat.sidebarCols`.
    pub sidebar_cols: u16,
    /// The width the native surface's transcript cards and composer take at most, a Tern width, from `chat.nativeSurfaceWidth`; read only while the native surface is on.
    pub native_surface_width: String,
    /// The setting key being edited inline. The picker sets it on the frame it draws; `None` otherwise.
    pub input_edit_key: Option<String>,
    /// The input box's top-border segments on the left, from `chat.inputBorder.left`.
    pub input_border_left: Vec<Segment>,
    /// The input box's top-border segments on the right, from `chat.inputBorder.right`.
    pub input_border_right: Vec<Segment>,
    /// Percent of the chat's height the input box may take before its rows scroll.
    pub input_max_height_percent: usize,
    /// The input box prompt's colour; `None` paints the terminal's own foreground.
    pub input_prompt_colour: Option<u8>,
    pub italic_style: Modifier,
    pub link_style: Modifier,
    pub link_url_style: Modifier,
    pub name_style: Modifier,
    /// Modifiers on the pending rows under the input.
    pub pending_style: Modifier,
    /// The side panel look: its painter-only fields. Its theme values are read through `theme`.
    pub panel: PanelLook,
    /// Rows shown in the `/model` and `/thinking` pickers before they scroll.
    pub picker_max_visible: usize,
    /// Rows shown in the slash-command list before it scrolls.
    pub select_max_visible: usize,
    pub spinner_frames: Vec<String>,
    /// The lettering the startup wordmark is drawn in, from `fx.startup.wordmark`.
    pub startup_lettering: frank_tui::wordmark::Lettering,
    /// `panel.motion` is off: every spinner holds its frame 0 and the chat arms no animation tick.
    /// `false` by default, so a look built without it animates.
    pub static_spinner: bool,
    /// `panel.focusMark` is on: the pane holding the keys draws its border in `focusAccent`, the others in `panelBorder`.
    /// `false` by default, so a look built without it keeps the composer's `inputBorder`.
    pub focus_mark: bool,
    pub strike_style: Modifier,
    pub table_header_style: Modifier,
    /// The top bar look: its segments and its switch. Its theme values are read through `theme`.
    pub topbar: TopbarLook,
    /// Rows the transcript keeps, from the `chat.transcriptKeepRows` setting.
    pub transcript_keep_rows: usize,
    /// The fill behind a user message's rows; `None` paints the terminal's own background.
    pub user_bg: Option<u8>,
    /// Modifiers on the vim mode label in the input title.
    pub vim_mode_style: Modifier,
}

/// The footer look. Segments and number formats come from app.toml, unit and model templates from
/// the `[tui.footer]` text table, and colours, glyphs and segment label templates from the theme
/// files, read through `Look::theme.footer` and `Look::theme`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FooterLook {
    /// The segments to draw, in order. frank-chat-state copies them from `[chat.footer] segments` in app.toml.
    pub segments: Vec<Segment>,
    /// Columns a session tab's label shows before its ellipsis, from `chat.topbar.tabLabelWidth`.
    pub tab_label_width: usize,
    pub spinner_frames: Vec<String>,
    /// The activity slot's glyph frames: the footer's `spinner_frames` unless the theme sets its own.
    pub activity_spinner_frames: Vec<String>,
    /// The profile segment's template; `{name}` is the active profile.
    pub profile_format: String,
    /// The child segment's template; `{label}`, `{lane}`, `{seat}`, `{parent}` and `{back}` are filled in. `{lane}` and `{seat}` are `-` when unknown.
    pub child_format: String,
    /// The daemon segment's running-session template; `{n}` is the session count.
    pub daemon_running_format: String,
    /// The delegation segment's template: `{level}` and `{source}` are filled in.
    pub delegation_format: String,
    /// The orchestrate segment's text once `/orchestrate` was sent, and before it.
    pub orchestrate_on: String,
    pub orchestrate_off: String,
    /// The pool segment's template: `{running}` is the running count in short form (`1L 33U 37W`),
    /// `{waiting}` the waiting count and `{verdict}` the verdict text.
    pub pool_format: String,
    /// The pool segment's template when the running total is 1; `{running}`, `{waiting}` and
    /// `{verdict}` are filled in as for `pool_format`. `look_map` fills it from `poolFormatOne`, or
    /// from `pool_format` when the text file omits that key.
    pub pool_format_one: String,
    /// The pool verdict's text when the pool is go.
    pub pool_go: String,
    /// The pool verdict's text when the pool is held; `{reason}` is the reason.
    pub pool_hold_format: String,
    /// The pool verdict's text when none is known yet.
    pub pool_unknown: String,
    /// The activity segment's template: `{spinner}`, `{label}`, `{count}`, `{remote}` and
    /// `{elapsed}` are filled per activity.
    pub activity_format: String,
    /// Drawn after the label when more than one slot of the kind runs. `{n}` is the count.
    pub activity_count_format: String,
    /// Drawn after the count when some of the kind's slots run on the build machine. `{n}` is
    /// the remote count.
    pub activity_remote_format: String,
    pub activity_update_label: String,
    pub activity_gate_label: String,
    pub activity_build_label: String,
    pub activity_jobs_label: String,
    /// Decimal places of the context percentage.
    pub context_percent_decimals: usize,
    /// Token counts below this print whole.
    pub tokens_plain_below: u64,
    /// Token counts below this print in thousands with `tokens_decimal_places` places.
    pub tokens_kilo_decimal_below: u64,
    /// Token counts below this print as whole thousands.
    pub tokens_kilo_whole_below: u64,
    /// Token counts below this print in millions with `tokens_decimal_places` places.
    pub tokens_mega_decimal_below: u64,
    /// Decimal places of a token count in thousands or millions.
    pub tokens_decimal_places: usize,
    /// A cost below this many cents uses `cost_small_decimals`.
    pub cost_small_below_cents: u64,
    /// Decimal places of a cost below `cost_small_below_cents` cents.
    pub cost_small_decimals: usize,
    /// Decimal places of a cost from `cost_small_below_cents` cents up.
    pub cost_decimals: usize,
    /// Decimal places of a duration in seconds.
    pub seconds_decimals: usize,
    /// Decimal places of a token rate.
    pub rate_decimals: usize,
    /// The model segment with a reasoning level. `{model}` and `{level}` are filled in.
    pub model_level_format: String,
    /// Elapsed time under a minute. `{value}` is the seconds.
    pub elapsed_seconds_format: String,
    /// Elapsed time under an hour. `{value}` is the minutes.
    pub elapsed_minutes_format: String,
    /// Elapsed time from an hour up. `{value}` is the hours.
    pub elapsed_hours_format: String,
    /// The context segment. `{bar}`, `{used}`, `{limit}`, `{percent}` and `{over}` are filled in.
    /// `{over}` is `context_over_mark` when the used tokens pass the window, else empty. Past the
    /// window `{percent}` is 100.
    pub context_format: String,
    /// Read only under the redesign look. `{used}`, `{limit}`, `{percent}` and `{over}` are filled in.
    pub context_redesign_format: String,
    /// The mark filled into `{over}` when the used tokens pass the window.
    pub context_over_mark: String,
    /// The suffix of a thousands token count, such as `k`.
    pub kilo_suffix: String,
    /// The suffix of a millions token count, such as `M`.
    pub mega_suffix: String,
    /// Drawn before the cost.
    pub cost_prefix: String,
    /// A duration under a second. `{value}` is the milliseconds.
    pub millis_format: String,
    /// A duration from a second up. `{value}` is the seconds.
    pub seconds_format: String,
    /// Drawn as the plan segment while plan mode is on, from the `[tui.plan] label` text row.
    pub plan_label: String,
}

/// The top bar look: its segments, and whether it draws. Its style, colours and caps are read
/// through `Look::theme.topbar`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TopbarLook {
    /// Whether the bar draws. `false` draws nothing and reserves no row.
    pub enabled: bool,
    /// The list it draws, in order, through `footer::segment_text`.
    pub segments: Vec<Segment>,
}

/// One piece of a panel row's `rowFormat`: text, or the `{label}` or `{value}` slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowPiece {
    Text(String),
    Label,
    Value,
}

/// The theme's `rowFormat` split into text and the `{label}` and `{value}` slots. Another `{..}`
/// slot stays as text.
pub fn parse_row_format(format: &str) -> Vec<RowPiece> {
    let mut pieces = Vec::new();
    let mut rest = format;
    while let Some(open) = rest.find('{') {
        let Some(len) = rest[open..].find('}') else {
            break;
        };
        if open > 0 {
            pieces.push(RowPiece::Text(rest[..open].to_owned()));
        }
        let slot = &rest[open..open + len + 1];
        pieces.push(match slot {
            "{label}" => RowPiece::Label,
            "{value}" => RowPiece::Value,
            other => RowPiece::Text(other.to_owned()),
        });
        rest = &rest[open + len + 1..];
    }
    if !rest.is_empty() {
        pieces.push(RowPiece::Text(rest.to_owned()));
    }
    pieces
}

/// The transcript behind the popup card. `Dim` adds DIM to every cell outside the card.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PanelBackdrop {
    Dim,
    #[default]
    None,
}

/// The side panel look. Colours are 256-colour palette indices. Titles, labels and glyphs are
/// drawn as given. The theme files supply every value, read through `theme`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PanelLook {
    /// The theme's values, flat. frank-chat-state sets it from the resolved theme.
    pub theme: ChatLook,
    /// Modifiers on the selected tab title.
    pub tab_selected_style: Modifier,
    /// Modifiers on the settings detail's key id.
    pub settings_id_style: Modifier,
    /// Modifiers on the column headings of the models tab and the role table.
    pub column_header_style: Modifier,
    /// Modifiers on the cursor's row in the role table.
    pub selected_row_style: Modifier,
    /// What the popup leaves of the transcript behind its card.
    pub backdrop: PanelBackdrop,
    /// A body row. `{label}` and `{value}` are filled in. The slots are parsed once when the look
    /// loads, so a draw does not parse the format again.
    pub row_format: Vec<RowPiece>,
}

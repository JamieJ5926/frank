//! Builds the painter's `Look` from the resolved theme. The theme rides along whole as `Look.theme`
//! (and `PanelLook.theme`), so a painter reads a theme value from there; only the painter-only
//! fields are set here. The values live in the theme files (the embedded `assets/themes/default.toml`
//! and the named theme). The footer's segments and the list heights come from the settings layers,
//! via `ChatPrefs`; its number formats come from app.toml, and its templates from the text table,
//! so they are copied from those.

use std::path::Path;

use anyhow::Result;
use frank_config::app::FooterConfig;
use frank_settings::ChatDesign;
use frank_settings::chat::FooterSegment;
use frank_config::text::{FooterText, PlanText, TextTable};
use frank_fmt::token_format::TokenFormat;
use frank_theme::chat_theme::{self, TextWord};
use frank_tui::{TreeColours, TreeStyle};
use frank_tui_chat::approval_row::drop_unbound;
use frank_tui_chat::chat::look::{BusySpinner, BusySpinners, PanelBackdrop, TopbarLook};
use frank_tui_chat::chat::{FooterLook, Look, PanelLook, Segment, parse_row_format};
use ratatui::style::Modifier;

use frank_chat_input::keymap::Action;
use super::prefs::ChatPrefs;

/// Each status-row phase's spinner: its own keys, each falling back to the shared spinner keys.
fn busy_spinners(theme: &chat_theme::Look) -> BusySpinners {
    let spinner =
        |frames: Option<&Vec<String>>, interval_ms: Option<u64>, colour: Option<u8>| BusySpinner {
            frames: frames.unwrap_or(&theme.spinner_frames.0).clone(),
            interval_ms: interval_ms.unwrap_or(theme.spinner_interval_ms),
            colour: colour.unwrap_or(theme.busy_spinner_colour),
        };
    BusySpinners {
        thinking: spinner(
            theme.thinking_spinner_frames.as_ref().map(|f| &f.0),
            theme.thinking_spinner_interval_ms,
            theme.thinking_spinner_colour,
        ),
        replying: spinner(
            theme.replying_spinner_frames.as_ref().map(|f| &f.0),
            theme.replying_spinner_interval_ms,
            theme.replying_spinner_colour,
        ),
        tool: spinner(
            theme.tool_spinner_frames.as_ref().map(|f| &f.0),
            theme.tool_spinner_interval_ms,
            theme.tool_spinner_colour,
        ),
        retry: spinner(
            theme.retry_spinner_frames.as_ref().map(|f| &f.0),
            theme.retry_spinner_interval_ms,
            theme.retry_spinner_colour,
        ),
        compacting: spinner(
            theme.compacting_spinner_frames.as_ref().map(|f| &f.0),
            theme.compacting_spinner_interval_ms,
            theme.compacting_spinner_colour,
        ),
        reattaching: spinner(
            theme.reattaching_spinner_frames.as_ref().map(|f| &f.0),
            theme.reattaching_spinner_interval_ms,
            theme.reattaching_spinner_colour,
        ),
    }
}

/// Folds a theme's style words into the one modifier a span takes.
fn modifiers(words: &[TextWord]) -> Modifier {
    words.iter().fold(Modifier::empty(), |modifier, word| {
        modifier
            | match word {
                TextWord::Bold => Modifier::BOLD,
                TextWord::Dim => Modifier::DIM,
                TextWord::Italic => Modifier::ITALIC,
                TextWord::Underline => Modifier::UNDERLINED,
                TextWord::Reversed => Modifier::REVERSED,
                TextWord::Strikethrough => Modifier::CROSSED_OUT,
            }
    })
}

/// The footer's token bands as `format_tokens` reads them: the thresholds from app.toml and the
/// suffixes from the text table, which `footer_look` already carries.
pub fn footer_token_format(look: &FooterLook) -> TokenFormat<'_> {
    TokenFormat {
        plain_below: look.tokens_plain_below,
        kilo_decimal_below: look.tokens_kilo_decimal_below,
        kilo_whole_below: look.tokens_kilo_whole_below,
        mega_decimal_below: look.tokens_mega_decimal_below,
        giga: None,
        decimal_places: look.tokens_decimal_places,
        kilo_suffix: &look.kilo_suffix,
        mega_suffix: &look.mega_suffix,
    }
}

/// The count where the panel's millions band ends and its billions band starts. It is the panel's own
/// column rule, not a setting: the six-cell token column has always drawn one decimal of millions
/// below a billion (`226.3M`) and one decimal of billions from there (`1.5B`).
const PANEL_BILLION_BELOW: u64 = 1_000_000_000;

/// The billions suffix the panel's column draws.
const PANEL_BILLION_SUFFIX: &str = "B";

/// The panel's token bands: the footer's thresholds and suffixes, with no whole-million step, so a
/// total keeps one decimal of millions up to a billion and one decimal of billions from there.
pub fn panel_token_format(look: &FooterLook) -> TokenFormat<'_> {
    TokenFormat {
        mega_decimal_below: PANEL_BILLION_BELOW,
        giga: Some((PANEL_BILLION_BELOW, PANEL_BILLION_SUFFIX)),
        ..footer_token_format(look)
    }
}

/// `template` with `{send}` and `{interrupt}` replaced by the keys bound to those actions, so the
/// ask picker's help line follows a rebind. The part naming an unbound key is left out.
fn key_template(template: &str, prefs: &ChatPrefs) -> String {
    let send = prefs.keys.label(Action::Send);
    let interrupt = prefs.keys.label(Action::Interrupt);
    drop_unbound(template, &[("send", &send), ("interrupt", &interrupt)])
        .replace("{send}", &send)
        .replace("{interrupt}", &interrupt)
}

/// The help line over a preview card's options: the approve and deny keys, then `ask_help`, the
/// theme's `askHelp` or `askHelpTwice`. An unbound action names nothing. While `draft` holds the
/// chat box, a printable key types into it, so a one-character key names nothing either; a chord
/// still answers and keeps its hint.
fn preview_help(
    theme: &chat_theme::Look,
    ask_help: &str,
    prefs: &ChatPrefs,
    draft: bool,
) -> String {
    let mut help = String::new();
    for (template, action) in [
        (&theme.ask_approve_help, Action::ApprovalApprove),
        (&theme.ask_deny_help, Action::ApprovalDeny),
    ] {
        let key = prefs.keys.label(action);
        let typed = draft && key.chars().count() == 1;
        if !key.is_empty() && !typed {
            help.push_str(&template.replace("{key}", &key));
        }
    }
    help.push_str(&key_template(ask_help, prefs));
    help
}

fn look(theme: &chat_theme::Look, prefs: &ChatPrefs, text: &TextTable) -> Look {
    Look {
        theme: theme.clone(),
        ask_help: key_template(&theme.ask_help, prefs),
        ask_preview_help: preview_help(theme, &theme.ask_help, prefs, false),
        ask_preview_help_twice: preview_help(theme, &theme.ask_help_twice, prefs, false),
        ask_preview_draft_help: preview_help(theme, &theme.ask_help, prefs, true),
        ask_preview_draft_help_twice: preview_help(theme, &theme.ask_help_twice, prefs, true),
        ask_editor_help: key_template(&theme.ask_editor_help, prefs),
        input_prompt_colour: theme.input_prompt_colour.index(),
        user_bg: theme.user_bg.index(),
        spinner_frames: theme.spinner_frames.0.clone(),
        pending_style: modifiers(&theme.pending_style),
        ask_input_style: modifiers(&theme.ask_input_style),
        ask_edit_cursor_style: modifiers(&theme.ask_edit_cursor_style),
        vim_mode_style: modifiers(&theme.vim_mode_style),
        name_style: modifiers(&theme.name_style),
        heading_marks_style: modifiers(&theme.heading_marks_style),
        table_header_style: modifiers(&theme.table_header_style),
        link_style: modifiers(&theme.link_style),
        link_url_style: modifiers(&theme.link_url_style),
        bold_style: modifiers(&theme.bold_style),
        italic_style: modifiers(&theme.italic_style),
        heading1_style: modifiers(&theme.heading1_style),
        heading2_style: modifiers(&theme.heading2_style),
        heading3_style: modifiers(&theme.heading3_style),
        strike_style: modifiers(&theme.strike_style),
        heading_marks_from: theme.heading_marks_from.max(1),
        hyperlinks: prefs.hyperlinks,
        redesign: prefs.design == ChatDesign::Redesign,
        interrupt_twice: prefs.cancel_confirm_ms > 0,
        // From `chat.sidebarMinCols` and `chat.sidebarCols`: the redesign sidebar column's least screen width and width.
        sidebar_min_cols: prefs.sidebar_min_cols,
        sidebar_cols: prefs.sidebar_cols,
        native_surface_width: prefs.native_surface_width.clone(),
        static_spinner: prefs.static_spinner,
        focus_mark: prefs.focus_mark,
        busy_spinners: busy_spinners(theme),
        input_edit_key: None,
        hide_thinking: prefs.hide_thinking_block,
        startup_lettering: prefs.startup_lettering,
        skill_cards: prefs.skill_cards,
        diagrams: prefs.diagrams,
        rules_card: prefs.rules_card,
        show_decisions: prefs.show_decisions,
        transcript_keep_rows: prefs.transcript_keep_rows,
        expand_key_label: prefs.keys.label(Action::Expand),
        thinking_expand_key_label: prefs.keys.label(Action::ThinkingExpand),
        select_max_visible: prefs.select_max_visible.clamp(3, 20),
        picker_max_visible: prefs.picker_max_visible.clamp(3, 20),
        input_border_left: prefs
            .input_border_left
            .iter()
            .copied()
            .map(footer_segment)
            .collect(),
        input_border_right: prefs
            .input_border_right
            .iter()
            .copied()
            .map(footer_segment)
            .collect(),
        input_max_height_percent: prefs.input_max_height_percent.clamp(10, 100),
        footer: footer_look(
            theme,
            &prefs.footer,
            if prefs.design == ChatDesign::Redesign {
                &prefs.redesign_segments
            } else {
                &prefs.segments
            },
            prefs.topbar_tab_label_width,
            &text.tui.footer,
            &text.tui.plan,
        ),
        topbar: topbar_look(prefs),
        panel: panel_look(theme),
    }
}

/// The tree list's look, copied from the theme's `tree*` keys. Every field is set here, so the
/// compiler catches a missing one.
pub fn tree_style(texts: &chat_theme::Look) -> TreeStyle {
    TreeStyle {
        branch: texts.tree_branch.clone(),
        last: texts.tree_last.clone(),
        vertical: texts.tree_vertical.clone(),
        blank: texts.tree_blank.clone(),
        connector_fill: texts.tree_connector_fill.clone(),
        active_marker: texts.tree_active_marker.clone(),
        selected_prefix: texts.tree_selected_prefix.clone(),
        unselected_prefix: texts.tree_unselected_prefix.clone(),
        fold_closed: texts.tree_fold_closed.clone(),
        fold_open: texts.tree_fold_open.clone(),
        folded_root_gap: texts.tree_folded_root_gap.clone(),
        empty_text: texts.tree_empty_text.clone(),
        height_percent: texts.tree_height_percent,
        min_rows: texts.tree_min_visible_rows,
        title: texts.tree_header_title.clone(),
        help_template: texts.tree_help_template.clone(),
        search_template: texts.tree_search_template.clone(),
        rule: texts.tree_rule.clone(),
        first_line_only: texts.tree_first_line_only,
        user_prefix: texts.tree_user_prefix.clone(),
        assistant_prefix: texts.tree_assistant_prefix.clone(),
        no_content_text: texts.tree_no_content_text.clone(),
        unnamed_tool: texts.tree_unnamed_tool.clone(),
        tool_template: texts.tree_tool_template.clone(),
        tool_read_template: texts.tree_tool_read_template.clone(),
        tool_write_template: texts.tree_tool_write_template.clone(),
        tool_edit_template: texts.tree_tool_edit_template.clone(),
        tool_bash_template: texts.tree_tool_bash_template.clone(),
        tool_grep_template: texts.tree_tool_grep_template.clone(),
        tool_find_template: texts.tree_tool_find_template.clone(),
        tool_ls_template: texts.tree_tool_ls_template.clone(),
        tool_custom_template: texts.tree_tool_custom_template.clone(),
        default_path: texts.tree_default_path.clone(),
        read_start_separator: texts.tree_read_start_separator.clone(),
        read_end_separator: texts.tree_read_end_separator.clone(),
        home_glyph: texts.tree_home_glyph.clone(),
        more_marker: texts.tree_more_marker.clone(),
        bash_command_limit: texts.tree_bash_command_limit,
        custom_args_limit: texts.tree_custom_args_limit,
        content_limit: texts.tree_content_limit,
        error_limit: texts.tree_error_limit,
        aborted_text: texts.tree_aborted_text.clone(),
        compaction_template: texts.tree_compaction_template.clone(),
        handoff_template: texts.tree_handoff_template.clone(),
        branch_summary_template: texts.tree_branch_summary_template.clone(),
        custom_message_template: texts.tree_custom_message_template.clone(),
        bash_template: texts.tree_bash_template.clone(),
        model_template: texts.tree_model_template.clone(),
        thinking_template: texts.tree_thinking_template.clone(),
        custom_template: texts.tree_custom_template.clone(),
        context_omit_template: texts.tree_context_omit_template.clone(),
        context_replace_template: texts.tree_context_replace_template.clone(),
        label_entry_template: texts.tree_label_entry_template.clone(),
        cleared_label: texts.tree_cleared_label.clone(),
        title_template: texts.tree_title_template.clone(),
        empty_title: texts.tree_empty_title.clone(),
        empty_title_italic: texts.tree_empty_title_italic,
        other_template: texts.tree_other_template.clone(),
        label_template: texts.tree_label_template.clone(),
        counter_template: texts.tree_counter_template.clone(),
        status_default: texts.tree_status_default.clone(),
        status_no_tools: texts.tree_status_no_tools.clone(),
        status_user: texts.tree_status_user.clone(),
        status_labeled: texts.tree_status_labeled.clone(),
        status_all: texts.tree_status_all.clone(),
        colours: TreeColours {
            accent: Some(texts.tree_accent),
            success: Some(texts.tree_success),
            muted: Some(texts.tree_muted),
            dim: Some(texts.tree_dim),
            warning: Some(texts.tree_warning),
            error: Some(texts.tree_error),
            custom_message_label: Some(texts.tree_custom_message_label),
            border_accent: Some(texts.tree_border_accent),
            selected_bg: Some(texts.tree_selected_bg),
            selected_bold: texts.tree_selected_bold,
        },
    }
}

/// The painter's look: the named theme applied over the embedded default. The footer's segments
/// and the list heights come from the settings layers (via `prefs`), its number formats from
/// app.toml, and its templates from `text` (see `chat_theme::resolve_chat`). The theme comes back
/// too: the task card draws with the same look the chat does. The run's `--no-themes` draws the
/// built-in look.
pub fn look_resolved(
    prefs: &ChatPrefs,
    text: &TextTable,
    agent_dir: &Path,
) -> Result<(Look, chat_theme::Look)> {
    let theme = chat_theme::resolve_run_chat(&prefs.theme, prefs.no_themes, agent_dir)?;
    Ok(themed(prefs, text, theme))
}

/// `look_resolved` at chat startup: a broken user theme file falls back to the built-in look and
/// prints one stderr line. The run's `--no-themes` draws the built-in look. A live reload stays on
/// `look_resolved`, which keeps the held look.
pub fn look_at_startup(
    prefs: &ChatPrefs,
    text: &TextTable,
    agent_dir: &Path,
) -> Result<(Look, chat_theme::Look)> {
    let theme = chat_theme::resolve_run_chat_lenient(&prefs.theme, prefs.no_themes, agent_dir)?;
    Ok(themed(prefs, text, theme))
}

/// `look_resolved` for the theme `name` instead of the one the settings chose: the `/theme` picker
/// draws each row with this before the setting changes.
pub fn look_named(
    prefs: &ChatPrefs,
    text: &TextTable,
    agent_dir: &Path,
    name: &str,
) -> Result<(Look, chat_theme::Look)> {
    let theme = chat_theme::resolve_chat(name, agent_dir)?;
    Ok(themed(prefs, text, theme))
}

/// The ask help lines are filled in before the theme is cloned into the look, so `look.theme` and
/// the returned theme carry the same substituted text, except the returned `ask_help` while
/// `chat.cancelConfirmMs` is above 0: the pending ask card draws it, and it names no cancel key.
fn themed(
    prefs: &ChatPrefs,
    text: &TextTable,
    mut theme: chat_theme::Look,
) -> (Look, chat_theme::Look) {
    // With `chat.cancelConfirmMs` above 0 the interrupt key takes two presses to stop a reply, so the busy
    // and retry rows say so. The ask picker opens on an idle chat too, so it picks its text as it draws.
    if prefs.cancel_confirm_ms > 0 {
        theme.busy_hint = theme.busy_hint_twice.clone();
        theme.retry_status = theme.retry_status_twice.clone();
    } else {
        theme.ask_help_twice = theme.ask_help.clone();
    }
    // The pending ask card keeps the text it was built with, but the interrupt key takes two presses while a
    // reply runs and one once it ends. No count stays right, so the card names no cancel key; the picker does.
    let card_help = (prefs.cancel_confirm_ms > 0).then(|| {
        let send = prefs.keys.label(Action::Send);
        drop_unbound(&theme.ask_help, &[("send", &send), ("interrupt", "")])
            .replace("{send}", &send)
    });
    theme.ask_help = key_template(&theme.ask_help, prefs);
    theme.ask_help_twice = key_template(&theme.ask_help_twice, prefs);
    theme.ask_editor_help = key_template(&theme.ask_editor_help, prefs);
    let look = look(&theme, prefs, text);
    if let Some(card_help) = card_help {
        theme.ask_help = card_help;
    }
    (look, theme)
}

fn footer_look(
    theme: &chat_theme::Look,
    config: &FooterConfig,
    segments: &[FooterSegment],
    tab_label_width: usize,
    text: &FooterText,
    plan: &PlanText,
) -> FooterLook {
    let footer = &theme.footer;
    FooterLook {
        segments: segments.iter().copied().map(footer_segment).collect(),
        tab_label_width,
        spinner_frames: footer.spinner_frames.0.clone(),
        activity_spinner_frames: footer
            .activity_spinner_frames
            .as_ref()
            .unwrap_or(&footer.spinner_frames)
            .0
            .clone(),
        profile_format: text.profile_format.clone(),
        child_format: text.child_format.clone(),
        daemon_running_format: text.daemon_running_format.clone(),
        delegation_format: text.delegation_format.clone(),
        orchestrate_on: text.orchestrate_on.clone(),
        orchestrate_off: text.orchestrate_off.clone(),
        pool_format: text.pool_format.clone(),
        pool_format_one: text
            .pool_format_one
            .clone()
            .unwrap_or_else(|| text.pool_format.clone()),
        pool_go: text.pool_go.clone(),
        pool_hold_format: text.pool_hold_format.clone(),
        pool_unknown: text.pool_unknown.clone(),
        activity_format: text.activity_format.clone(),
        activity_count_format: text.activity_count_format.clone(),
        activity_remote_format: text.activity_remote_format.clone(),
        activity_update_label: text.activity_update_label.clone(),
        activity_gate_label: text.activity_gate_label.clone(),
        activity_build_label: text.activity_build_label.clone(),
        activity_jobs_label: text.activity_jobs_label.clone(),
        context_percent_decimals: config.context_percent_decimals,
        tokens_plain_below: config.tokens_plain_below,
        tokens_kilo_decimal_below: config.tokens_kilo_decimal_below,
        tokens_kilo_whole_below: config.tokens_kilo_whole_below,
        tokens_mega_decimal_below: config.tokens_mega_decimal_below,
        tokens_decimal_places: config.tokens_decimal_places,
        seconds_decimals: config.seconds_decimals,
        rate_decimals: config.rate_decimals,
        model_level_format: text.model_level_format.clone(),
        elapsed_seconds_format: text.elapsed_seconds_format.clone(),
        elapsed_minutes_format: text.elapsed_minutes_format.clone(),
        elapsed_hours_format: text.elapsed_hours_format.clone(),
        context_format: text.context_format.clone(),
        context_redesign_format: text.context_redesign_format.clone(),
        context_over_mark: text.context_over_mark.clone(),
        kilo_suffix: text.kilo_suffix.clone(),
        mega_suffix: text.mega_suffix.clone(),
        millis_format: text.millis_format.clone(),
        seconds_format: text.seconds_format.clone(),
        plan_label: plan.label.clone(),
        ..cost_look(config, text)
    }
}

/// The footer look with only the cost rule set: the decimals and the prefix `usd_text` draws a
/// charge with, from `[chat.footer]` and the footer text. It needs no theme and no keybindings.
pub fn cost_look(config: &FooterConfig, text: &FooterText) -> FooterLook {
    FooterLook {
        cost_small_below_cents: config.cost_small_below_cents,
        cost_small_decimals: config.cost_small_decimals,
        cost_decimals: config.cost_decimals,
        cost_prefix: text.cost_prefix.clone(),
        ..FooterLook::default()
    }
}

/// The top bar's look: its switches and segments from the settings layers (via `prefs`). Its style,
/// colours and caps are read from `look.theme.topbar`.
fn topbar_look(prefs: &ChatPrefs) -> TopbarLook {
    TopbarLook {
        enabled: prefs.topbar_enabled,
        segments: prefs
            .topbar_segments
            .iter()
            .copied()
            .map(footer_segment)
            .collect(),
    }
}

fn footer_segment(segment: FooterSegment) -> Segment {
    match segment {
        FooterSegment::Spinner => Segment::Spinner,
        FooterSegment::Daemon => Segment::Daemon,
        FooterSegment::Elapsed => Segment::Elapsed,
        FooterSegment::Model => Segment::Model,
        FooterSegment::Profile => Segment::Profile,
        FooterSegment::Child => Segment::Child,
        FooterSegment::Vim => Segment::Vim,
        FooterSegment::Plan => Segment::Plan,
        FooterSegment::Loop => Segment::Loop,
        FooterSegment::Goal => Segment::Goal,
        FooterSegment::Activity => Segment::Activity,
        FooterSegment::Context => Segment::Context,
        FooterSegment::Cost => Segment::Cost,
        FooterSegment::Ttft => Segment::Ttft,
        FooterSegment::PrefillRate => Segment::PrefillRate,
        FooterSegment::DecodeRate => Segment::DecodeRate,
        FooterSegment::TotalRate => Segment::TotalRate,
        FooterSegment::Git => Segment::Git,
        FooterSegment::Session => Segment::Session,
        FooterSegment::Tokens => Segment::Tokens,
        FooterSegment::Usage => Segment::Usage,
        FooterSegment::Lanes => Segment::Lanes,
        FooterSegment::Landing => Segment::Landing,
        FooterSegment::Build => Segment::Build,
        FooterSegment::Clock => Segment::Clock,
        FooterSegment::Delegation => Segment::Delegation,
        FooterSegment::Orchestrate => Segment::Orchestrate,
        FooterSegment::Pool => Segment::Pool,
        FooterSegment::Tabs => Segment::Tabs,
    }
}

/// The `panelBackdropStyle` key as the popup painter reads it. Any value other than `none` dims.
fn panel_backdrop(style: &str) -> PanelBackdrop {
    match style {
        "none" => PanelBackdrop::None,
        _ => PanelBackdrop::Dim,
    }
}

/// The side panel's look: the theme rides along whole as `theme`, and only the painter-only fields
/// (style conversions, the backdrop and the row format parsed from theme strings) are set here.
fn panel_look(theme: &chat_theme::Look) -> PanelLook {
    PanelLook {
        theme: theme.clone(),
        tab_selected_style: modifiers(&theme.panel_tab_selected_style),
        settings_id_style: modifiers(&theme.settings_id_style),
        column_header_style: modifiers(&theme.column_header_style),
        selected_row_style: modifiers(&theme.selected_row_style),
        backdrop: panel_backdrop(&theme.panel_backdrop_style),
        row_format: parse_row_format(&theme.panel_row_format),
    }
}


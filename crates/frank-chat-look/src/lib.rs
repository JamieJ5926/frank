//! The chat look's theme vocabulary: one flat struct with a field for every theme key. A key is its
//! field's name in camelCase, and serde reads the merged theme table into this struct. `frank-theme`
//! does the layering; the painter reads the result.
//!
//! ## Colour values
//!
//! Most colour keys are 256-colour palette indices: a number from 0 to 255. The panel colour keys
//! (below) take a [`ThemeColour`], which also accepts `"default"` for the terminal's own colour and
//! `"#rrggbb"` for a 24-bit colour. A `#rgb` short form, a name, or a number in a string is refused,
//! and so is a number past 255, each with the key's name in the load error.
//!
//! ## Panel colour keys
//!
//! A colour a panel draws comes from one of these keys. Each key is optional in a theme file: a
//! theme file is layered over the default theme, so an omitted key takes the default theme's
//! value. The built-in themes each set all of them.
//!
//! | key | default theme value | colours |
//! | --- | --- | --- |
//! | modelFrank | #ff8700 | the Frank unit role's model |
//! | modelPlanner | #d7afff | the planner role's model |
//! | modelExplorer | #5fd7ff | the explorer role's model |
//! | modelImplementer | #5fd787 | the implementer role's model |
//! | modelReviewer | #ff5f5f | the reviewer role's model |
//! | usageInput | #00cdcd | the input segment of the usage graph |
//! | usageKin | #5fafff | the kin segment of the usage graph |
//! | usageKout | #ffaf00 | the kout segment of the usage graph |
//! | usageKcr | #af87ff | the cache-read segment of the usage graph |
//! | usageKcw | #ff87af | the cache-write segment of the usage graph |
//! | statusRun | #ffd700 | a running item |
//! | statusGate | #d787ff | an item waiting at a gate |
//! | statusWait | #5fafff | an item waiting for its turn |
//! | statusStall | #ff8700 | a stalled item |
//! | statusDone | #5fd75f | a finished item |
//! | statusFail | #ff5f5f | a failed item |
//! | meterOk | #87d787 | a meter whose reading is fine |
//! | meterWarm | #ffd75f | a meter whose reading is high |
//! | meterHot | #ff5f5f | a meter whose reading is at its limit |
//! | meterCool | #5fafff | a meter for a low reading |
//! | meterRemainder | #3c3c40 | the empty part of a meter |
//! | boxBorder | #585858 | the border of a panel box |
//! | boxDivider | #808080 | the divider line inside a panel box |
//! | popupSurface | #262626 | the background of a popup |

use serde::Deserialize;
use serde::Deserializer;
use serde::de::{IgnoredAny, MapAccess, Visitor};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

mod defaults;
mod fx_colour;
pub use fx_colour::FxColour;

/// Declares `ChatLook`: one row per theme key, with the field, the key in camelCase, the type and the
/// doc. The keys are named only here. The struct, its `Deserialize` and `reads_key` all come from
/// these rows.
///
/// The derived visitor kept one `Option` per field live across the whole key loop: about 750 values
/// in one function, which LLVM's register allocator took about 21 minutes to compile in release.
/// Here each key writes straight into the one `look`, so only a few values are live at a time.
macro_rules! chat_look {
    (
        $(#[$sdoc:meta])*
        pub struct ChatLook {
            $( $(#[$doc:meta])* pub $field:ident : $ty:ty = $key:literal, )*
        }
    ) => {
        #[derive(Debug, Default)]
        $(#[$sdoc])*
        pub struct ChatLook {
            $( $(#[$doc])* pub $field: $ty, )*
            /// Every top-level key the user theme file sets; false when its value does not read.
            /// `None` without a user file. It is no theme key, so `Deserialize` leaves it alone.
            pub file_keys: Option<Arc<BTreeMap<String, bool>>>,
        }

        impl ChatLook {
            /// Whether `value` reads as the type of the field with theme key `key`. A key with no
            /// field reads.
            pub fn reads_key<'de, D: Deserializer<'de>>(key: &str, value: D) -> bool {
                match key {
                    $( $key => <$ty>::deserialize(value).is_ok(), )*
                    _ => true,
                }
            }

            /// What the user theme file gets wrong about `key`: `unset` when it leaves the key out,
            /// `bad value` when its value does not read. `None` without a user file.
            pub fn slot_fault(&self, key: &str) -> Option<&'static str> {
                match self.file_keys.as_ref()?.get(key) {
                    None => Some("unset"),
                    Some(false) => Some("bad value"),
                    Some(true) => None,
                }
            }
        }

        impl Clone for ChatLook {
            fn clone(&self) -> Self {
                ChatLook {
                    $( $field: self.$field.clone(), )*
                    file_keys: self.file_keys.clone(),
                }
            }
        }

        impl PartialEq for ChatLook {
            fn eq(&self, other: &Self) -> bool {
                $( self.$field == other.$field && )*
                self.file_keys == other.file_keys
            }
        }

        impl Eq for ChatLook {}

        /// Every theme key a chat look reads, in declaration order.
        pub const LOOK_KEYS: &[&str] = &[$($key),*];

        impl<'de> Deserialize<'de> for ChatLook {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                d.deserialize_map(LookVisitor)
            }
        }

        struct LookVisitor;

        impl<'de> Visitor<'de> for LookVisitor {
            type Value = ChatLook;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a chat look")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ChatLook, A::Error> {
                let mut look = ChatLook::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        $( $key => look.$field = map.next_value()?, )*
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(look)
            }
        }
    };
}

chat_look! {
/// The chat look: every value the painter draws with, from a theme file. The default theme sets
/// every field, so the resolved look is always complete. The footer's look sits under `footer`, the
/// top bar's under `topbar`, and each busy phase's spinner keys are flat, `<phase>Spinner…`.
pub struct ChatLook {
    pub user_label: u8 = "userLabel",
    pub assistant_label: u8 = "assistantLabel",
    pub thinking: u8 = "thinking",
    pub body: u8 = "body",
    /// The fill behind a user message's rows. `"default"` paints the terminal's own background.
    pub user_bg: FxColour = "userBg",
    pub inline_code: u8 = "inlineCode",
    pub inline_code_bg: u8 = "inlineCodeBg",
    pub code_bg: u8 = "codeBg",
    pub heading_colour: u8 = "headingColour",
    pub link_colour: u8 = "linkColour",
    pub timestamp: u8 = "timestamp",
    pub vim_mode_style: Vec<TextWord> = "vimModeStyle",
    pub column_header_style: Vec<TextWord> = "columnHeaderStyle",
    pub selected_row_style: Vec<TextWord> = "selectedRowStyle",
    pub name_style: Vec<TextWord> = "nameStyle",
    pub heading_marks_style: Vec<TextWord> = "headingMarksStyle",
    pub table_header_style: Vec<TextWord> = "tableHeaderStyle",
    pub link_style: Vec<TextWord> = "linkStyle",
    pub link_url_style: Vec<TextWord> = "linkUrlStyle",
    pub bold_style: Vec<TextWord> = "boldStyle",
    pub italic_style: Vec<TextWord> = "italicStyle",
    pub rail: String = "rail",
    pub stream_cursor: String = "streamCursor",
    pub ok_glyph: String = "okGlyph",
    pub fail_glyph: String = "failGlyph",
    pub bullet: String = "bullet",
    pub rule_glyph: String = "ruleGlyph",
    pub turn_glyph: String = "turnGlyph",
    /// Blank rows between two transcript blocks. 0 draws them tight.
    pub transcript_gap: usize = "transcriptGap",
    pub code_top_edge: String = "codeTopEdge",
    pub code_gutter: String = "codeGutter",
    /// The transcript scrollbar's thumb glyph and its track glyph.
    pub scrollbar_thumb: String = "scrollbarThumb",
    pub scrollbar_track: String = "scrollbarTrack",
    /// The background and text colour of the transcript text a drag has selected.
    pub selection_bg: u8 = "selectionBg",
    pub selection_fg: u8 = "selectionFg",
    pub code_bottom_edge: String = "codeBottomEdge",
    pub code_continuation: String = "codeContinuation",
    pub table_column_separator: String = "tableColumnSeparator",
    pub thinking_toggle: String = "thinkingToggle",
    pub thinking_glyph: String = "thinkingGlyph",
    pub spinner_frames: Frames = "spinnerFrames",
    pub spinner_interval_ms: u64 = "spinnerIntervalMs",
    pub user_name: String = "userName",
    pub assistant_name: String = "assistantName",
    pub thinking_name: String = "thinkingName",
    pub thinking_collapsed_label: String = "thinkingCollapsedLabel",
    /// The cue on the last text row while the transcript is scrolled away from the end.
    pub jump_to_latest_label: String = "jumpToLatestLabel",
    pub busy_label: String = "busyLabel",
    /// Drawn as the last row of a reply that Escape cut short.
    pub interrupted_notice: String = "interruptedNotice",
    /// The `/thinking` status line. `{level}` is the level name.
    pub thinking_status: String = "thinkingStatus",
    /// The `/thinking` refusal for an unknown level. `{term}` is what was typed and `{levels}` the available levels.
    pub thinking_unknown: String = "thinkingUnknown",
    /// Drawn when `/thinking` is used on a model that does not reason.
    pub thinking_unsupported: String = "thinkingUnsupported",
    /// Drawn in the model picker when no model matches the search.
    pub no_matching_models: String = "noMatchingModels",
    /// Drawn in the thinking-level picker when no level matches the search.
    pub no_matching_levels: String = "noMatchingLevels",
    /// Drawn in the session picker when the typed query matches no session.
    pub no_matching_sessions: String = "noMatchingSessions",
    /// Drawn in the theme picker when no theme matches the search.
    pub no_matching_themes: String = "noMatchingThemes",
    /// The description the theme picker's `auto` row carries.
    pub theme_auto_description: String = "themeAutoDescription",
    /// What the theme picker draws beside each theme: one `name: description` entry per theme. A
    /// theme with no entry has no description.
    pub theme_descriptions: Vec<String> = "themeDescriptions",
    /// The hint row under every list picker that has no hint row of its own: its keys.
    pub pick_hint: String = "pickHint",
    /// The hint row under the session rename input: what Enter and Esc do.
    pub session_rename_hint: String = "sessionRenameHint",
    /// The hint row under the session delete confirm. `{name}` is the session's name.
    pub session_delete_hint: String = "sessionDeleteHint",
    /// Drawn in place of the delete confirm when the session is open in this chat.
    pub session_delete_current: String = "sessionDeleteCurrent",
    pub session_catching_up: String = "sessionCatchingUp",
    /// The picker's notice when session files could not be indexed. `{count}` is their number.
    pub session_unindexed: String = "sessionUnindexed",
    /// One preview line. `{role}` is the message's role and `{text}` its text.
    pub session_preview_row: String = "sessionPreviewRow",
    /// Between the preview lines of one session.
    pub session_preview_join: String = "sessionPreviewJoin",
    /// The preview's row when the session has no messages to show.
    pub session_preview_empty: String = "sessionPreviewEmpty",
    /// The hint row under the model picker: its title, then its keys, ctrl+p among them.
    pub model_pick_hint: String = "modelPickHint",
    /// The hint row under the theme picker: its title, then what Enter, Esc and the cursor do.
    pub theme_pick_hint: String = "themePickHint",
    /// The hint row under the profile picker: its title, then its keys.
    pub profile_pick_hint: String = "profilePickHint",
    /// Drawn in the profile picker when no profile matches the search.
    pub no_matching_profiles: String = "noMatchingProfiles",
    /// Drawn in the `/daemon stop` confirm picker when no row matches the search.
    pub no_matching_daemon_choices: String = "noMatchingDaemonChoices",
    /// Drawn in the settings picker when no setting matches the search.
    pub no_matching_settings: String = "noMatchingSettings",
    /// The notice after thinking blocks are shown.
    pub thinking_blocks_shown: String = "thinkingBlocksShown",
    /// The notice after thinking blocks are hidden.
    pub thinking_blocks_hidden: String = "thinkingBlocksHidden",
    /// Drawn when a report is asked for while another report still runs.
    pub info_busy_notice: String = "infoBusyNotice",
    /// Drawn when a report task stops. `{error}` is the error.
    pub report_task_failed_reason: String = "reportTaskFailedReason",
    /// Drawn by dequeue when no message is queued.
    pub dequeue_none_notice: String = "dequeueNoneNotice",
    /// Drawn by dequeue when one queued message is restored to the editor.
    pub dequeue_one_notice: String = "dequeueOneNotice",
    /// Drawn by dequeue when several queued messages are restored. `{count}` is how many.
    pub dequeue_many_notice: String = "dequeueManyNotice",
    /// Appended to an error row that repeats. `{count}` is the repeat count.
    pub error_repeat: String = "errorRepeat",
    pub notice: u8 = "notice",
    /// A `/fork` picker row's description. `{n}` is the 1-based message number, `{total}` the count.
    pub fork_message_meta: String = "forkMessageMeta",
    /// The row a handoff summary replays as in a resumed history.
    pub handoff_notice: String = "handoffNotice",
    /// The row a `/tree` branch summary replays as.
    pub branch_summary_notice: String = "branchSummaryNotice",
    /// The hint templates the idle row above the input draws. `{app.…}` placeholders are keybinding
    /// ids and are replaced by the action's resolved key; a template naming an unbound action is
    /// left out. An empty list draws no row.
    pub key_hints: Vec<String> = "keyHints",
    /// Drawn between the hints in the idle hint row.
    pub key_hint_separator: String = "keyHintSeparator",
    /// The row an expanded skill block replays as. `{name}` is the skill's name.
    pub skill_notice: String = "skillNotice",
    /// The approval row's title colour: the number, `approval:` and the tool name.
    pub approval_title_colour: u8 = "approvalTitleColour",
    /// The approval row's key hint colour.
    pub approval_key_colour: u8 = "approvalKeyColour",
    /// Most rows of arguments the approval row shows before it ends in `approval_more`.
    pub approval_max_rows: usize = "approvalMaxRows",
    /// The approval row's first line. `{number}` is the call's position, `{asker}` names the job
    /// asking (`helper <name>` or `this chat`), `{tool}` the tool name and `{queued}` is
    /// `approval_queued` while other calls wait and empty otherwise.
    pub approval_title: String = "approvalTitle",
    /// Appended to the title while other calls wait. `{count}` is how many.
    pub approval_queued: String = "approvalQueued",
    /// The approval row's key hint. `{approve}`, `{deny}` and `{interrupt}` are the labels of the
    /// approve key, the deny key and the interrupt key, which also denies.
    pub approval_hint: String = "approvalHint",
    /// The key hint while the input box holds a draft, when letters type instead of answering.
    /// `{approve}`, `{deny}` and `{interrupt}` are as in `approval_hint`.
    pub approval_draft_hint: String = "approvalDraftHint",
    /// What a `write` call shows instead of its content. `{path}` and `{bytes}`.
    pub approval_write_summary: String = "approvalWriteSummary",
    /// The last approval row when the arguments run past `approval_max_rows`. `{count}` is how many
    /// rows were left out.
    pub approval_more: String = "approvalMore",
    /// The same count with the expand key, on the approval card when the line has room. `{count}`
    /// and `{expand}`.
    pub approval_more_key: String = "approvalMoreKey",
    /// The transcript line after an approval is answered yes. `{number}` and `{tool}`.
    pub approval_approved_notice: String = "approvalApprovedNotice",
    /// The transcript line after an approval is answered no. `{number}` and `{tool}`.
    pub approval_denied_notice: String = "approvalDeniedNotice",
    pub quote_colour: u8 = "quoteColour",
    pub quote_bar: String = "quoteBar",
    pub user_bar: String = "userQuoteBar",
    pub heading1_style: Vec<TextWord> = "heading1Style",
    pub heading2_style: Vec<TextWord> = "heading2Style",
    pub heading3_style: Vec<TextWord> = "heading3Style",
    pub strike_style: Vec<TextWord> = "strikeStyle",
    pub heading_blank_after: bool = "headingBlankAfter",
    pub heading_marks_from: u8 = "headingMarksFrom",
    pub quote_blank_after: bool = "quoteBlankAfter",
    pub list_margin: usize = "listMargin",
    pub list_indent: usize = "listIndent",
    pub list_task_open: String = "listTaskOpen",
    pub list_task_done: String = "listTaskDone",
    pub cancelled_glyph: String = "cancelledGlyph",
    /// The busy row's colour, while a reply runs.
    pub busy_colour: u8 = "busyColour",
    /// The busy row's spinner colour.
    pub busy_spinner_colour: u8 = "busySpinnerColour",
    /// The scrollbar thumb's colour.
    pub scrollbar_thumb_colour: u8 = "scrollbarThumbColour",
    /// The scrollbar track's colour.
    pub scrollbar_track_colour: u8 = "scrollbarTrackColour",
    /// The colour of the jump-to-latest cue.
    pub jump_to_latest_colour: u8 = "jumpToLatestColour",
    /// Percent of the way a selected cell's own background moves to `selection_bg`.
    pub selection_blend: u8 = "selectionBlend",
    /// Percent of the way a selected cell's own text colour moves to `selection_fg`.
    pub selection_fg_blend: u8 = "selectionFgBlend",
    pub busy_reply_label: String = "busyReplyLabel",
    pub busy_tool_label: String = "busyToolLabel",
    pub busy_retry_label: String = "busyRetryLabel",
    /// The status row's label while a compaction's summary is being made.
    pub busy_compact_label: String = "busyCompactLabel",
    /// The status row's label while the chat reattaches to the daemon.
    pub busy_reattach_label: String = "busyReattachLabel",
    pub busy_hint: String = "busyHint",
    /// The busy row's hint while `chat.cancelConfirmMs` is above 0, the two-press window. `{key}` is the interrupt key.
    pub busy_hint_twice: String = "busyHintTwice",
    pub reserve_status_row: bool = "reserveStatusRow",
    /// What follows the rail on every message row, the label row included.
    pub gutter_pad: String = "gutterPad",
    /// The frame drawn before the first cell of every table row.
    pub table_edge_left: String = "tableEdgeLeft",
    pub table_border: u8 = "tableBorder",
    /// Colour of a `---` rule row.
    pub rule_colour: u8 = "ruleColour",
    /// Widest a `---` rule row draws, in cells, after the gutter.
    pub rule_max_width: usize = "ruleMaxWidth",
    /// Colour of the `interruptedNotice` row.
    pub interrupted_colour: u8 = "interruptedColour",
    /// Colour of an error row: its rail, prefix and text.
    pub error_colour: u8 = "errorColour",
    /// Leads an error's first row; later rows hang under the text after it. Empty draws bare text.
    pub error_prefix: String = "errorPrefix",
    /// Ends a row the painter cuts to fit.
    pub ellipsis: String = "ellipsis",
    /// The row a hidden thinking block leaves behind. Empty leaves nothing.
    pub thinking_hidden_label: String = "thinkingHiddenLabel",
    /// Folded thinking block that was timed. `{seconds}` is the thinking time, `{key}` the expand key.
    pub thinking_timed_label: String = "thinkingTimedLabel",
    /// Drawn before a notice's first row. Later rows of the notice are indented by its width, so a
    /// wrapped line hangs under the text. Empty draws notices as bare text.
    pub notice_lead: String = "noticeLead",
    /// Header text of a hub mail card. `{from}` is the sender.
    pub hub_card: String = "hubCard",
    /// Hub mail card's row after the body rows it shows. `{count}` is the hidden row count and `{key}` the expand key. An empty text draws no row.
    pub hub_card_more: String = "hubCardMore",
    /// `hub_card_more` for exactly one hidden row. An empty text draws no row.
    pub hub_card_more_one: String = "hubCardMoreOne",
    /// Hub mail card's last row, naming how to answer. An empty text draws no row.
    pub hub_card_reply: String = "hubCardReply",
    /// What `/msg` and `/reply` print for a delivered message. `{to}` is the recipient.
    pub hub_sent: String = "hubSent",
    /// What `/msg` and `/reply` print for a message the hub accepted but did not deliver. `{to}` is the recipient.
    pub hub_undelivered: String = "hubUndelivered",
    /// The same with a reason. `{to}` is the recipient and `{reason}` is the hub's reason.
    pub hub_undelivered_reason: String = "hubUndeliveredReason",
    pub hub_msg_usage: String = "hubMsgUsage",
    pub hub_reply_usage: String = "hubReplyUsage",
    /// `/reply` before any agent has messaged the root.
    pub hub_reply_nobody: String = "hubReplyNobody",
    /// `/msg`, `/reply` and `/agents` when the build has no hub.
    pub hub_off: String = "hubOff",
    /// Wrapped body rows an agent message card draws while folded, counting the first. A longer body gets a one-line headline above it, which this does not count, and ends in `hubCardMore`; the expand key shows every row.
    pub hub_card_lines: usize = "hubCardLines",
    /// Colour of a settled child result card's rail and header.
    pub agent_label: u8 = "agentLabel",
    /// Colour of a hub mail card's rail and body.
    pub agent_mail: u8 = "agentMail",
    /// Glyph an agent message card's header leads with.
    pub agent_glyph: String = "agentGlyph",
    pub media_glyph: String = "mediaGlyph",
    /// Rail glyph that starts every row of an agent message card, so a card does not read as an assistant reply, whose rail is `rail`.
    pub agent_rail: String = "agentRail",
    /// Words that open a body and make it the card's verdict badge. The word is cut from the body.
    pub agent_verdicts: Vec<String> = "agentVerdicts",
    /// The verdict words that draw in the failure colour. Each is also in `agent_verdicts`.
    pub agent_verdicts_failed: Vec<String> = "agentVerdictsFailed",
    /// Row under an expanded card that would fold; `{key}` is the expand binding's key.
    pub collapse_hint: String = "collapseHint",
    /// The six glyphs a tool card frame is drawn with.
    pub frame_top_left: String = "frameTopLeft",
    pub frame_top_right: String = "frameTopRight",
    pub frame_bottom_left: String = "frameBottomLeft",
    pub frame_bottom_right: String = "frameBottomRight",
    pub frame_horizontal: String = "frameHorizontal",
    pub frame_vertical: String = "frameVertical",
    pub tool_kind: u8 = "toolKind",
    pub tool_arg: u8 = "toolArg",
    pub tool_body: u8 = "toolBody",
    pub tool_more: u8 = "toolMore",
    pub tool_ok: u8 = "toolOk",
    pub tool_fail: u8 = "toolFail",
    pub tool_pending: u8 = "toolPending",
    pub diff_add: u8 = "diffAdd",
    pub diff_remove: u8 = "diffRemove",
    pub diff_context: u8 = "diffContext",
    pub tool_cancelled: u8 = "toolCancelled",
    /// Row backgrounds of an added and a removed diff line, so a diff reads without its text colour.
    pub diff_add_bg: u8 = "diffAddBg",
    pub diff_remove_bg: u8 = "diffRemoveBg",
    /// The body of a card the user cancelled.
    pub tool_cancelled_text: String = "toolCancelledText",
    pub todo_pending_colour: u8 = "todoPendingColour",
    pub todo_in_progress_colour: u8 = "todoInProgressColour",
    pub todo_done_colour: u8 = "todoDoneColour",
    pub todo_abandoned_colour: u8 = "todoAbandonedColour",
    pub todo_blocked_colour: u8 = "todoBlockedColour",
    /// The stop-time todo reminder card's border and mark colour, its mark and its title.
    pub todo_reminder_colour: u8 = "todoReminderColour",
    pub todo_reminder_glyph: String = "todoReminderGlyph",
    pub todo_reminder_title: String = "todoReminderTitle",
    /// Drawn before a `todo` phase heading.
    pub todo_heading_prefix: String = "todoHeadingPrefix",
    /// Drawn after a blocked `todo` task's text. `{reason}` is the blocker.
    pub todo_blocked_suffix: String = "todoBlockedSuffix",
    pub todo_pending_marker: String = "todoPendingMarker",
    pub todo_in_progress_marker: String = "todoInProgressMarker",
    pub todo_done_marker: String = "todoDoneMarker",
    pub todo_abandoned_marker: String = "todoAbandonedMarker",
    pub todo_blocked_marker: String = "todoBlockedMarker",
    pub ask_cursor: String = "askCursor",
    pub ask_help: String = "askHelp",
    /// The ask picker's help line while `chat.cancelConfirmMs` is above 0. The same fills as `ask_help`.
    pub ask_help_twice: String = "askHelpTwice",
    /// Drawn before `askHelp` on an ask with a preview card, one per bound key: `{key}` is the approve or the deny key.
    pub ask_approve_help: String = "askApproveHelp",
    pub ask_deny_help: String = "askDenyHelp",
    pub ask_editor_help: String = "askEditorHelp",
    pub ask_editor_label: String = "askEditorLabel",
    pub ask_checked: String = "askChecked",
    pub ask_unchecked: String = "askUnchecked",
    pub ask_progress: String = "askProgress",
    pub ask_done: String = "askDone",
    pub ask_recommended: String = "askRecommended",
    pub ask_selected: String = "askSelected",
    pub ask_edit_cursor_style: Vec<TextWord> = "askEditCursorStyle",
    pub ask_editor_prompt: String = "askEditorPrompt",
    pub ask_input_style: Vec<TextWord> = "askInputStyle",
    pub input_border: u8 = "inputBorder",
    /// The input border while vim mode holds the draft out of Insert: the frame says which mode
    /// the next key lands in.
    pub input_border_normal: u8 = "inputBorderNormal",
    /// The border of the pane that holds the keys when `panel.focusMark` is on: the composer, the docked column's divider and the popup card. The unfocused pane draws `panelBorder`.
    pub focus_accent: u8 = "focusAccent",
    pub input_title_colour: u8 = "inputTitleColour",
    pub input_title_bold: bool = "inputTitleBold",
    /// The colour a magic keyword is painted in the input box.
    pub input_keyword: u8 = "inputKeyword",
    /// The input box prompt's colour. `"default"` paints the terminal's own foreground.
    pub input_prompt_colour: FxColour = "inputPromptColour",
    pub input_prompt: String = "inputPrompt",
    pub input_title: String = "inputTitle",
    /// The title while a `/settings` value is edited inline. `{key}` is the setting's key. `inputEditTitle`.
    pub input_edit_title: String = "inputEditTitle",
    /// The bottom rule while a `/settings` value is edited inline, in place of the newline hint. `inputEditBottom`.
    pub input_edit_bottom: String = "inputEditBottom",
    /// The dim text an empty single-line draft shows after the prompt. It names the prefixes that work.
    pub input_placeholder: String = "inputPlaceholder",
    /// The hint drawn right-aligned in the input box's bottom border. `{newline}` is the newline key.
    pub input_newline_hint: String = "inputNewlineHint",
    /// The input border and mode word while vim mode is in Visual mode, so Visual reads apart from
    /// Normal.
    pub input_border_visual_colour: u8 = "inputBorderVisualColour",
    /// The animations' colours, one per surface, from the `fx*` keys.
    pub fx_flash: FxColour = "fxFlash",
    pub fx_pulse: FxColour = "fxPulse",
    pub fx_splash: FxColour = "fxSplash",
    /// Colour of the FRANK wordmark drawn on an empty chat's top rows at start.
    pub startup_wordmark: [u8; 3] = "startupWordmark",
    pub fx_tool_done: FxColour = "fxToolDone",
    pub fx_tool_failed: FxColour = "fxToolFailed",
    pub fx_tool_running: FxColour = "fxToolRunning",
    pub fx_panel_open: FxColour = "fxPanelOpen",
    pub fx_panel_close: FxColour = "fxPanelClose",
    pub fx_popup_open: FxColour = "fxPopupOpen",
    pub fx_ask_picker: FxColour = "fxAskPicker",
    pub fx_error: FxColour = "fxError",
    pub fx_compaction: FxColour = "fxCompaction",
    pub fx_child_finished: FxColour = "fxChildFinished",
    /// The footer's activity slot, when no live colour is set for the activity it shows.
    pub fx_footer_activity: FxColour = "fxFooterActivity",
    /// The top bar's usage segment, when a reading's percent changes.
    pub fx_topbar_usage: FxColour = "fxTopbarUsage",
    /// The fixed colour of the Frank unit role's model.
    pub model_frank: ThemeColour = "modelFrank",
    /// The fixed colour of the planner role's model.
    pub model_planner: ThemeColour = "modelPlanner",
    /// The fixed colour of the explorer role's model.
    pub model_explorer: ThemeColour = "modelExplorer",
    /// The fixed colour of the implementer role's model.
    pub model_implementer: ThemeColour = "modelImplementer",
    /// The fixed colour of the reviewer role's model.
    pub model_reviewer: ThemeColour = "modelReviewer",
    /// The input segment of the usage graph.
    pub usage_input: ThemeColour = "usageInput",
    /// The kin segment of the usage graph.
    pub usage_kin: ThemeColour = "usageKin",
    /// The kout segment of the usage graph.
    pub usage_kout: ThemeColour = "usageKout",
    /// The cache-read segment of the usage graph.
    pub usage_kcr: ThemeColour = "usageKcr",
    /// The cache-write segment of the usage graph.
    pub usage_kcw: ThemeColour = "usageKcw",
    /// The colour of a running item.
    pub status_run: ThemeColour = "statusRun",
    /// The colour of an item waiting at a gate.
    pub status_gate: ThemeColour = "statusGate",
    /// The colour of an item waiting for its turn.
    pub status_wait: ThemeColour = "statusWait",
    /// The colour of a stalled item.
    pub status_stall: ThemeColour = "statusStall",
    /// The colour of a finished item.
    pub status_done: ThemeColour = "statusDone",
    /// The colour of a failed item.
    pub status_fail: ThemeColour = "statusFail",
    /// The colour of a request that is sent with no token yet.
    pub status_request: ThemeColour = "statusRequest",
    /// The colour of a reply that is streaming.
    pub status_stream: ThemeColour = "statusStream",
    /// The colour of a tool that is running.
    pub status_tool: ThemeColour = "statusTool",
    /// The colour of an idle item.
    pub status_idle: ThemeColour = "statusIdle",
    /// The colour of a queued item.
    pub status_queue: ThemeColour = "statusQueue",
    /// The meter colour when the reading is fine.
    pub meter_ok: ThemeColour = "meterOk",
    /// The meter colour when the reading is high.
    pub meter_warm: ThemeColour = "meterWarm",
    /// The meter colour when the reading is at its limit.
    pub meter_hot: ThemeColour = "meterHot",
    /// The meter colour for a low reading.
    pub meter_cool: ThemeColour = "meterCool",
    /// The empty part of a meter.
    pub meter_remainder: ThemeColour = "meterRemainder",
    /// The border of a panel box.
    pub box_border: ThemeColour = "boxBorder",
    /// The divider line inside a panel box.
    pub box_divider: ThemeColour = "boxDivider",
    /// The background of a popup.
    pub popup_surface: ThemeColour = "popupSurface",
    pub select_selected: u8 = "selectSelected",
    pub select_description: u8 = "selectDescription",
    pub select_primary_min: usize = "selectPrimaryMin",
    pub select_primary_max: usize = "selectPrimaryMax",
    pub select_gap: usize = "selectGap",
    pub select_description_min_width: usize = "selectDescriptionMinWidth",
    pub select_description_threshold: usize = "selectDescriptionThreshold",
    pub select_marker: String = "selectMarker",
    pub select_scroll_format: String = "selectScrollFormat",
    pub select_match: u8 = "selectMatch",
    pub select_directory: u8 = "selectDirectory",
    pub select_argument: u8 = "selectArgument",
    pub select_ellipsis: String = "selectEllipsis",
    pub select_hint_command: String = "selectHintCommand",
    pub select_hint_file: String = "selectHintFile",
    pub select_empty_command: String = "selectEmptyCommand",
    pub select_fd_missing: String = "selectFdMissing",
    /// Drawn in the `/session` report for a session with no name.
    pub session_unnamed_text: String = "sessionUnnamedText",
    /// Drawn by `/name` with no text when the session has a name. `{name}` is that name.
    pub session_name_current: String = "sessionNameCurrent",
    /// Drawn by `/name` after it records a name. `{name}` is the name recorded.
    pub session_name_set: String = "sessionNameSet",
    /// Drawn by `/name` with no text when the session has no name.
    pub session_name_usage: String = "sessionNameUsage",
    /// Drawn in the `/session` report for a session that is not saved to a file.
    pub session_in_memory_text: String = "sessionInMemoryText",
    /// The `/session` report. `{file}`, `{id}`, `{name}`, `{model}`, `{messages}`, `{requests}`, `{input}`, `{output}`, `{cacheRead}`, `{cacheWrite}` and `{cost}` are filled in.
    pub session_report_template: String = "sessionReportTemplate",
    /// Drawn before the session picker's selected row, in place of `select_marker`.
    pub session_picker_cursor: String = "sessionPickerCursor",
    /// The session picker's row when nothing matches. Drawn muted, with no cursor.
    pub session_empty_text: String = "sessionEmptyText",
    /// The session picker's row while a body search is in flight and no row matches yet. Drawn muted, with no cursor.
    pub session_searching_text: String = "sessionSearchingText",
    /// The session picker's row when the all-projects scope finds nothing. Drawn muted, with no cursor.
    pub session_empty_all_text: String = "sessionEmptyAllText",
    /// The recent-chats popup's notice when every listed chat is the open chat.
    pub session_only_current_text: String = "sessionOnlyCurrentText",
    /// The `/login` picker's row when its filter matches no provider. Drawn muted, with no cursor.
    pub login_empty_text: String = "loginEmptyText",
    /// The first screen's notice above its lines, shown when nobody is signed in.
    pub first_start_welcome: String = "firstStartWelcome",
    /// The hint row under the first screen's lines. The keys it names are the chat's own.
    pub first_start_list_hint: String = "firstStartListHint",
    /// The notice that says where to get a key. `{page}` is the web page.
    pub first_start_key_page: String = "firstStartKeyPage",
    /// The text before the bullets on the key line. Each bullet is one typed character.
    pub first_start_key_prompt: String = "firstStartKeyPrompt",
    /// The status row while a line is asked for its first reply. `{title}` is the line's name.
    pub first_start_asking: String = "firstStartAsking",
    /// The status row while a browser or code sign-in waits for the person.
    pub first_start_browser: String = "firstStartBrowser",
    /// The notice with the first reply. `{title}` is the line's name and `{reply}` the reply.
    pub first_start_reply: String = "firstStartReply",
    /// The question that closes the first start, the last line above the input box.
    pub first_start_ask: String = "firstStartAsk",
    /// The history search's row when its filter matches no prompt. Drawn muted, with no cursor.
    pub history_empty_text: String = "historyEmptyText",
    /// The row drawn while `/new` waits for the daemon to open the session.
    pub session_new_starting: String = "sessionNewStarting",
    /// The notice after `/new` starts a session.
    pub session_new_status: String = "sessionNewStatus",
    /// The notice after `/resume` switches to a session.
    pub session_resumed_status: String = "sessionResumedStatus",
    /// The notice when the session picker's scope is set to this project's sessions.
    pub session_scope_current: String = "sessionScopeCurrent",
    /// The notice when the session picker's scope is set to every project's sessions.
    pub session_scope_all: String = "sessionScopeAll",
    /// The notice when the session picker sorts sessions by last activity.
    pub session_sort_modified: String = "sessionSortModified",
    /// The notice when the session picker sorts sessions by creation time.
    pub session_sort_created: String = "sessionSortCreated",
    /// The notice when `/clone` has no conversation to copy.
    pub session_clone_empty: String = "sessionCloneEmpty",
    /// The notice when `/clone` copies the session during a running reply. The chat stays on its session.
    pub session_clone_busy: String = "sessionCloneBusy",
    /// The notice after `/clone` makes a new session.
    pub session_clone_status: String = "sessionCloneStatus",
    /// The `/fork` picker's row when there is no user message to fork from. Drawn muted, with no cursor.
    pub session_fork_empty: String = "sessionForkEmpty",
    /// The notice after `/fork` makes a new session from a user message.
    pub session_fork_status: String = "sessionForkStatus",
    /// The notice after `/export` writes a session. `{path}` is where it was written.
    pub session_export_status: String = "sessionExportStatus",
    /// The error row when `/export` fails. `{error}` is the error.
    pub session_export_failed: String = "sessionExportFailed",
    pub panel_tab_selected_style: Vec<TextWord> = "panelTabSelectedStyle",
    /// The row the side panel's server notice draws when the panel starts. `{url}` is the server's URL.
    pub panel_url_notice: String = "panelUrlNotice",
    /// Drawn by `/panel` when its word is not dock, pop, min or off. `{rest}` is the word as Debug prints it.
    pub panel_usage_notice: String = "panelUsageNotice",
    /// The side panel's look, from the `panel*` keys: its colours, tab titles, row labels and
    /// templates. The git footer segment's look, from the `git*` keys, is the last group.
    pub panel_border: u8 = "panelBorder",
    pub panel_title: u8 = "panelTitle",
    pub panel_tab_selected: u8 = "panelTabSelected",
    pub panel_tab_dim: u8 = "panelTabDim",
    /// The colour of the `…N` marks the strip draws at each end that hides tabs.
    pub panel_tab_overflow_colour: u8 = "panelTabOverflowColour",
    /// The Agents tab's row colours, one per role: the Frank unit, planner, explorer, implementer and reviewer rows.
    pub role_frank: u8 = "roleFrank",
    pub role_planner: u8 = "rolePlanner",
    pub role_explorer: u8 = "roleExplorer",
    pub role_implementer: u8 = "roleImplementer",
    pub role_reviewer: u8 = "roleReviewer",
    /// The seats the Agents tab had no colour for: designer, researcher and watcher.
    pub role_designer: u8 = "roleDesigner",
    pub role_researcher: u8 = "roleResearcher",
    pub role_watcher: u8 = "roleWatcher",
    /// Provider account colours.
    pub provider_anthropic: ThemeColour = "providerAnthropic",
    pub provider_openai: ThemeColour = "providerOpenai",
    pub provider_opencode: ThemeColour = "providerOpencode",
    pub provider_openrouter: ThemeColour = "providerOpenrouter",
    /// Device colours.
    pub device_local: ThemeColour = "deviceLocal",
    pub device_peer1: ThemeColour = "devicePeer1",
    pub device_peer2: ThemeColour = "devicePeer2",
    /// The panel background, or `"default"` for the terminal's own.
    pub panel_bg: ThemeColour = "panelBg",
    /// The key hints' colour.
    pub panel_key: ThemeColour = "panelKey",
    /// The edited-value marker's colour.
    pub panel_edited: ThemeColour = "panelEdited",
    pub panel_body: u8 = "panelBody",
    pub panel_label: u8 = "panelLabel",
    pub panel_value: u8 = "panelValue",
    pub panel_tab_separator: String = "panelTabSeparator",
    pub panel_tab_overflow: String = "panelTabOverflow",
    /// The popup panel's frame title.
    pub panel_title_text: String = "panelTitleText",
    /// The transcript behind the popup: `dim` or `none`.
    pub panel_backdrop_style: String = "panelBackdropStyle",
    /// Which progress look the Agents tab rows draw: `none`, `bars` or `rail`.
    pub panel_agents_progress: String = "panelAgentsProgress",
    /// Which progress look the HUD draws: `none` or `strip`.
    pub panel_hud_progress: String = "panelHudProgress",
    /// The filled cells of a progress bar or rail, and the percent text.
    pub panel_progress_colour: u8 = "panelProgressColour",
    /// The empty cells of a progress bar or rail.
    pub panel_progress_empty_colour: u8 = "panelProgressEmptyColour",
    /// Drawn for each filled cell of a progress bar or rail.
    pub panel_progress_filled_glyph: String = "panelProgressFilledGlyph",
    /// Drawn for each empty cell of a progress bar or rail.
    pub panel_progress_empty_glyph: String = "panelProgressEmptyGlyph",
    /// How many cells a progress bar is wide.
    pub panel_progress_bar_width: u8 = "panelProgressBarWidth",
    /// How many cells a progress rail is wide.
    pub panel_progress_rail_cells: u8 = "panelProgressRailCells",
    /// The HUD strip's text. `{pct}` is the mean percent over every agent row, collapsed or not; `{slowest}` is the slowest running Frank unit's percent.
    pub panel_hud_strip_format: String = "panelHudStripFormat",
    /// The popup card's bottom title. `{close}` is the interrupt key.
    pub panel_popup_hint: String = "panelPopupHint",
    /// The same title when the interrupt key would only go back or move focus. `{close}` is that key.
    pub panel_popup_back_hint: String = "panelPopupBackHint",
    pub panel_tab_number_format: String = "panelTabNumberFormat",
    pub panel_tab_numerals: Vec<String> = "panelTabNumerals",
    pub panel_empty: String = "panelEmpty",
    pub panel_settings_no_match: String = "panelSettingsNoMatch",
    pub panel_tab_todos: String = "panelTabTodos",
    pub panel_tab_rules: String = "panelTabRules",
    pub panel_tab_hooks: String = "panelTabHooks",
    pub panel_hooks_pre: String = "panelHooksPre",
    pub panel_hooks_post: String = "panelHooksPost",
    pub panel_hooks_other: String = "panelHooksOther",
    pub panel_hooks_selected: String = "panelHooksSelected",
    pub panel_hooks_cursor: String = "panelHooksCursor",
    pub panel_hooks_bus: String = "panelHooksBus",
    pub panel_label_bus: String = "panelLabelBus",
    pub panel_label_file: String = "panelLabelFile",
    pub panel_label_url: String = "panelLabelUrl",
    pub panel_label_last_refused: String = "panelLabelLastRefused",
    pub panel_hook_allowed: String = "panelHookAllowed",
    pub panel_hook_refused: String = "panelHookRefused",
    pub panel_hook_timed_out: String = "panelHookTimedOut",
    pub panel_hook_failed: String = "panelHookFailed",
    pub panel_hook_none: String = "panelHookNone",
    pub panel_hook_counts: String = "panelHookCounts",
    pub panel_tab_sessions: String = "panelTabSessions",
    pub panel_tab_queue: String = "panelTabQueue",
    pub panel_tab_settings: String = "panelTabSettings",
    pub panel_tab_extensions: String = "panelTabExtensions",
    pub panel_tab_usage: String = "panelTabUsage",
    pub panel_tab_providers: String = "panelTabProviders",
    pub panel_tab_models: String = "panelTabModels",
    pub panel_column_provider: String = "panelColumnProvider",
    pub panel_column_model: String = "panelColumnModel",
    pub panel_column_window: String = "panelColumnWindow",
    pub panel_column_usage: String = "panelColumnUsage",
    pub panel_column_role: String = "panelColumnRole",
    pub panel_column_fallbacks: String = "panelColumnFallbacks",
    pub panel_column_thinking: String = "panelColumnThinking",
    pub panel_column_width: String = "panelColumnWidth",
    /// The mark on the catalog row the session's model uses, in the Providers tab.
    pub panel_home_marker: String = "panelHomeMarker",
    pub panel_tab_lanes: String = "panelTabLanes",
    pub panel_lane_more: String = "panelLaneMore",
    pub panel_model_inherited: String = "panelModelInherited",
    pub panel_row_format: String = "panelRowFormat",
    pub panel_label_state: String = "panelLabelState",
    pub panel_label_name: String = "panelLabelName",
    pub panel_queue_empty: String = "panelQueueEmpty",
    pub panel_empty_todos: String = "panelEmptyTodos",
    pub panel_empty_lanes: String = "panelEmptyLanes",
    pub panel_empty_hooks: String = "panelEmptyHooks",
    pub panel_state_idle: String = "panelStateIdle",
    pub panel_state_reading: String = "panelStateReading",
    pub panel_state_generating: String = "panelStateGenerating",
    pub panel_state_queued: String = "panelStateQueued",
    pub panel_state_error: String = "panelStateError",
    pub panel_state_cut_off: String = "panelStateCutOff",
    pub panel_state_unknown: String = "panelStateUnknown",
    pub panel_lane_glyph_running: String = "panelLaneGlyphRunning",
    pub panel_lane_glyph_completed: String = "panelLaneGlyphCompleted",
    pub panel_lane_glyph_failed: String = "panelLaneGlyphFailed",
    pub panel_lane_glyph_cancelled: String = "panelLaneGlyphCancelled",
    pub panel_lane_glyph_unknown: String = "panelLaneGlyphUnknown",
    pub panel_lane_glyph_budget: String = "panelLaneGlyphBudget",
    pub panel_lane_branch: String = "panelLaneBranch",
    pub panel_lane_last: String = "panelLaneLast",
    pub panel_lane_trunk: String = "panelLaneTrunk",
    pub panel_lane_mode_flat: String = "panelLaneModeFlat",
    pub panel_lane_mode_tree: String = "panelLaneModeTree",
    pub panel_label_recent: String = "panelLabelRecent",
    pub panel_label_share: String = "panelLabelShare",
    pub panel_requests_more: String = "panelRequestsMore",
    pub panel_usage_window_hint: String = "panelUsageWindowHint",
    pub panel_usage_request_rows: usize = "panelUsageRequestRows",
    pub panel_heading_capitalised: bool = "panelHeadingCapitalised",
    pub panel_pie_colours: Vec<u8> = "panelPieColours",
    pub panel_label_last: String = "panelLabelLast",
    pub panel_label_model: String = "panelLabelModel",
    pub panel_label_provider: String = "panelLabelProvider",
    pub panel_label_tokens: String = "panelLabelTokens",
    pub panel_label_cost: String = "panelLabelCost",
    pub panel_label_memory: String = "panelLabelMemory",
    pub panel_label_disk: String = "panelLabelDisk",
    pub panel_label_gpu: String = "panelLabelGpu",
    pub panel_label_filter: String = "panelLabelFilter",
    pub panel_label_value: String = "panelLabelValue",
    pub panel_label_source: String = "panelLabelSource",
    pub panel_label_default: String = "panelLabelDefault",
    pub panel_label_requests: String = "panelLabelRequests",
    pub panel_label_account: String = "panelLabelAccount",
    pub panel_label_window: String = "panelLabelWindow",
    pub panel_label_messages: String = "panelLabelMessages",
    pub panel_todo_card_title: String = "panelTodoCardTitle",
    pub panel_todo_card_border: u8 = "panelTodoCardBorder",
    pub panel_todo_card_max_rows: usize = "panelTodoCardMaxRows",
    pub panel_todo_card_max_cols: usize = "panelTodoCardMaxCols",
    /// The Rules card's title, its border colour, its fold row count and its width cap.
    pub panel_rules_card_title: String = "panelRulesCardTitle",
    pub panel_rules_card_border: u8 = "panelRulesCardBorder",
    pub panel_rules_card_max_rows: usize = "panelRulesCardMaxRows",
    pub panel_rules_card_max_cols: usize = "panelRulesCardMaxCols",
    pub panel_todo_pending_marker: String = "panelTodoPendingMarker",
    pub panel_todo_in_progress_marker: String = "panelTodoInProgressMarker",
    pub panel_todo_done_marker: String = "panelTodoDoneMarker",
    pub panel_todo_blocked_marker: String = "panelTodoBlockedMarker",
    pub panel_todo_abandoned_marker: String = "panelTodoAbandonedMarker",
    /// The floating todo card's fold row, and the side panel Todos tab's.
    pub panel_todo_card_more: String = "panelTodoCardMore",
    /// The `/btw` side question card: its title, its border, its size, and its two body rows.
    pub panel_btw_card_title: String = "panelBtwCardTitle",
    pub panel_btw_card_border: u8 = "panelBtwCardBorder",
    pub panel_btw_card_max_rows: usize = "panelBtwCardMaxRows",
    pub panel_btw_card_max_cols: usize = "panelBtwCardMaxCols",
    pub panel_btw_card_waiting: String = "panelBtwCardWaiting",
    pub panel_btw_card_cancel: String = "panelBtwCardCancel",
    /// The side question card's fold row past `panel_btw_card_max_rows`. `{count}` is the hidden rows.
    pub panel_btw_card_more: String = "panelBtwCardMore",
    /// The word the side question card draws after the key that closes it.
    pub panel_btw_card_close: String = "panelBtwCardClose",
    /// Rows the side panel scrolls per mouse wheel turn.
    pub panel_wheel_rows: usize = "panelWheelRows",
    /// The Devices tab title.
    pub panel_tab_devices: String = "panelTabDevices",
    /// Devices row labels, one per meter row.
    pub panel_label_vrm: String = "panelLabelVrm",
    pub panel_label_swp: String = "panelLabelSwp",
    pub panel_label_cch: String = "panelLabelCch",
    pub panel_label_top: String = "panelLabelTop",
    pub panel_label_net: String = "panelLabelNet",
    pub panel_label_gate: String = "panelLabelGate",
    pub panel_label_load: String = "panelLabelLoad",
    pub panel_label_cores: String = "panelLabelCores",
    pub panel_label_processes: String = "panelLabelProcesses",
    pub panel_label_local_models: String = "panelLabelLocalModels",
    pub panel_label_agents: String = "panelLabelAgents",
    /// Drawn after a host name whose last poll failed.
    pub panel_unreachable: String = "panelUnreachable",
    /// The last successful poll's age. `{time}` is filled in, or `panel_never` when none.
    pub panel_last_ok: String = "panelLastOk",
    pub panel_never: String = "panelNever",
    /// Drawn in place of a figure the host does not report.
    pub panel_unknown: String = "panelUnknown",
    /// Between the parts of a header or a count row.
    pub panel_meta_separator: String = "panelMetaSeparator",
    /// The network row. `{down}` and `{up}` are filled in.
    pub panel_net_format: String = "panelNetFormat",
    /// The meter bar's filled and empty cells.
    pub panel_meter_full: String = "panelMeterFull",
    pub panel_meter_empty: String = "panelMeterEmpty",
    /// The disk percent at which its meter turns the hot colour.
    pub panel_disk_warn_percent: u8 = "panelDiskWarnPercent",
    /// Meter colours: below the warm line, from the warm line, from the hot line, and the cool meters.
    pub panel_meter_ok: u8 = "panelMeterOk",
    pub panel_meter_warm: u8 = "panelMeterWarm",
    pub panel_meter_hot: u8 = "panelMeterHot",
    pub panel_meter_cool: u8 = "panelMeterCool",
    pub panel_tab_agents: String = "panelTabAgents",
    pub panel_no_agents: String = "panelNoAgents",
    pub panel_agents_more: String = "panelAgentsMore",
    pub panel_agent_detail: String = "panelAgentDetail",
    pub panel_agent_observer: String = "panelAgentObserver",
    pub panel_agent_loaded: String = "panelAgentLoaded",
    pub panel_agent_open_mark: String = "panelAgentOpenMark",
    pub panel_agent_closed_mark: String = "panelAgentClosedMark",
    pub panel_label_role: String = "panelLabelRole",
    pub panel_label_per_hour: String = "panelLabelPerHour",
    pub panel_label_per_day: String = "panelLabelPerDay",
    pub panel_label_lane: String = "panelLabelLane",
    pub panel_label_total: String = "panelLabelTotal",
    pub panel_loaded_value: String = "panelLoadedValue",
    pub panel_loaded_total: String = "panelLoadedTotal",
    pub panel_label_last_event: String = "panelLabelLastEvent",
    pub panel_label_duration: String = "panelLabelDuration",
    pub panel_label_parent: String = "panelLabelParent",
    /// Session tab label of the session id row.
    /// Session tab label of the cache token row.
    pub panel_label_cache: String = "panelLabelCache",
    /// Session tab cache token row; `{read}` and `{write}` are the cache token counts.
    /// Session tab context row beside its bar; `{used}` and `{limit}` are token counts, `{percent}` the filled share to one decimal.
    /// Todos tab phase heading; `{phase}` is the phase name, `{done}` the finished items and `{total}` all items.
    pub panel_todo_heading: String = "panelTodoHeading",
    /// Sessions tab mark before the live session's title.
    pub panel_session_active_mark: String = "panelSessionActiveMark",
    /// Queue tab prefix of a steering message.
    pub panel_queue_steering: String = "panelQueueSteering",
    /// Queue tab prefix of a follow-up message.
    pub panel_queue_follow_up: String = "panelQueueFollowUp",
    /// Queue tab header; `{count}` is the number of held messages.
    pub panel_queue_count: String = "panelQueueCount",
    pub panel_settings_filter_hint: String = "panelSettingsFilterHint",
    pub panel_settings_filter_caret: String = "panelSettingsFilterCaret",
    pub panel_settings_empty_value: String = "panelSettingsEmptyValue",
    pub panel_label_event: String = "panelLabelEvent",
    pub panel_extensions_skills: String = "panelExtensionsSkills",
    pub panel_label_api: String = "panelLabelApi",
    pub panel_providers_unread: String = "panelProvidersUnread",
    pub panel_providers_none: String = "panelProvidersNone",
    pub panel_providers_hint: String = "panelProvidersHint",
    /// Machine tab GPU temperature row label, power row label and PCIe link row label.
    /// The Machine tab's GPU temperature. `{degrees}` is filled in.
    /// A power figure; `{watts}` is filled in. The power row joins the draw and the limit with `/`.
    /// The Machine tab's PCIe link. `{gen}` and `{width}` are filled in.
    /// The Machine tab's cores row. `{cores}` and `{threads}` are filled in.
    /// A Machine tab disk row. `{mount}`, `{read}` and `{write}` are filled in.
    /// The Machine tab's disk value on a host that reports no disk counters.
    /// The Devices header of this machine when its name differs from its id. `{name}` is filled in.
    pub panel_local_header: String = "panelLocalHeader",
    pub git_branch: u8 = "gitBranch",
    pub git_staged: u8 = "gitStaged",
    pub git_unstaged: u8 = "gitUnstaged",
    pub git_untracked: u8 = "gitUntracked",
    pub git_staged_format: String = "gitStagedFormat",
    pub git_unstaged_format: String = "gitUnstagedFormat",
    pub git_untracked_format: String = "gitUntrackedFormat",
    /// The row a compaction summary replays as.
    pub compaction_notice: String = "compactionNotice",
    /// The row a compaction leaves in the transcript, live and in a resumed history. `{when}` is the
    /// compaction's time on the transcript clock, formatted by `compactionWhenFormat`; `{before}`
    /// and `{after}` are the context sizes in tokens, digits grouped by commas. How to read what was
    /// summarised belongs in this text.
    pub compaction_row: String = "compactionRow",
    /// The `{after}` of `compactionRow` for a compaction whose file never recorded the size after.
    pub compaction_after_unknown: String = "compactionAfterUnknown",
    /// The strftime pattern that renders `{when}` in `compactionRow`.
    pub compaction_when_format: String = "compactionWhenFormat",
    /// The notice after `/compact` fails. `{reason}` is the error, or the reason key below.
    pub compaction_failed_status: String = "compactionFailedStatus",
    /// The reason `/compact` gives when the session is already compacted.
    pub compaction_already_reason: String = "compactionAlreadyReason",
    /// The notice after `/compact` is cancelled.
    pub compaction_cancelled_status: String = "compactionCancelledStatus",
    /// The notice a `!` command typed during `/compact` draws. The command stays in the input.
    pub compaction_bash_refused: String = "compactionBashRefused",
    /// The notice a `!` command typed while the chat reattaches to the daemon draws. The command stays in the input.
    pub reattach_bash_refused: String = "reattachBashRefused",
    /// The notice a rejoin draws when the daemon it reached is the one the chat had: the connection was
    /// lost and the chat reattached.
    pub daemon_rejoined_notice: String = "daemonRejoinedNotice",
    /// The notice a rejoin draws when the daemon it reached is another process or build: the daemon restarted.
    pub daemon_restarted_notice: String = "daemonRestartedNotice",
    /// The notice a rejoin adds when an Esc pressed during the reconnect stopped the daemon's turn once the
    /// connection was back.
    pub daemon_stopped_notice: String = "daemonStoppedNotice",
    pub task_running_word: String = "taskRunningWord",
    pub task_completed_word: String = "taskCompletedWord",
    pub task_failed_word: String = "taskFailedWord",
    pub task_cancelled_word: String = "taskCancelledWord",
    /// The status word of a child that spent its seat's budget.
    pub task_budget_word: String = "taskBudgetWord",
    /// The heading of a settled child's result card. `{id}`, `{agent}`, `{status}` and `{duration}` (seconds) are the child's.
    pub task_result_heading: String = "taskResultHeading",
    /// Longest last-tool summary the task card shows, in characters. The upstream cuts bash at 60 and
    /// other tools' JSON arguments at 50; this one key covers both.
    pub task_last_tool_chars: usize = "taskLastToolChars",
    /// Decimal places of a task's cost in the card.
    pub task_cost_decimals: usize = "taskCostDecimals",
    /// Token counts below this print in full.
    pub task_tokens_plain_below: u64 = "taskTokensPlainBelow",
    /// Token counts below this print with one decimal in thousands.
    pub task_tokens_decimal_below: u64 = "taskTokensDecimalBelow",
    /// Token counts below this print whole thousands; larger ones print in millions.
    pub task_tokens_whole_below: u64 = "taskTokensWholeBelow",
    pub task_kilo_suffix: String = "taskKiloSuffix",
    pub task_mega_suffix: String = "taskMegaSuffix",
    /// The pending card's line while a `task` call's arguments stream. `{count}` is the items
    /// found so far and `{names}` their names.
    pub task_spawning: String = "taskSpawning",
    /// The pending card's line before a child's name is readable in the stream.
    pub task_spawning_unknown: String = "taskSpawningUnknown",
    /// Between a lane row's facts: the name, the elapsed time, the action and the token count.
    pub task_lane_separator: String = "taskLaneSeparator",
    /// A child's elapsed time under a minute. `{seconds}` is a whole number.
    pub task_elapsed_seconds: String = "taskElapsedSeconds",
    /// A child's elapsed time from a minute. `{minutes}` and `{seconds}` are whole numbers, the
    /// seconds padded to two digits.
    pub task_elapsed_minutes: String = "taskElapsedMinutes",
    /// A running child's live token count, in the task card's own token format. `{tokens}` is
    /// the count, so `200k` and `1.0M` keep their suffixes.
    pub task_lane_tokens: String = "taskLaneTokens",
    /// The row drawn in place of a collapsed child's brief. `{lines}` is the brief's line count
    /// and `{key}` is the expand binding's key.
    pub task_brief_hint: String = "taskBriefHint",
    /// The line a running child's live transcript draws for one tool call. `{summary}` is the
    /// call's `tool arg-summary`, as the progress card writes it.
    pub task_tail_tool: String = "taskTailTool",
    pub tree_branch: String = "treeBranch",
    pub tree_last: String = "treeLast",
    pub tree_vertical: String = "treeVertical",
    pub tree_blank: String = "treeBlank",
    pub tree_connector_fill: String = "treeConnectorFill",
    pub tree_active_marker: String = "treeActiveMarker",
    pub tree_selected_prefix: String = "treeSelectedPrefix",
    pub tree_unselected_prefix: String = "treeUnselectedPrefix",
    pub tree_fold_closed: String = "treeFoldClosed",
    pub tree_fold_open: String = "treeFoldOpen",
    pub fold_open: String = "foldOpen",
    pub tree_folded_root_gap: String = "treeFoldedRootGap",
    pub tree_empty_text: String = "treeEmptyText",
    pub tree_max_visible_rows: usize = "treeMaxVisibleRows",
    pub tree_user_prefix: String = "treeUserPrefix",
    pub tree_assistant_prefix: String = "treeAssistantPrefix",
    pub tree_no_content_text: String = "treeNoContentText",
    pub tree_unnamed_tool: String = "treeUnnamedTool",
    pub tree_tool_template: String = "treeToolTemplate",
    pub tree_tool_read_template: String = "treeToolReadTemplate",
    pub tree_tool_write_template: String = "treeToolWriteTemplate",
    pub tree_tool_edit_template: String = "treeToolEditTemplate",
    pub tree_tool_bash_template: String = "treeToolBashTemplate",
    pub tree_tool_grep_template: String = "treeToolGrepTemplate",
    pub tree_tool_find_template: String = "treeToolFindTemplate",
    pub tree_tool_ls_template: String = "treeToolLsTemplate",
    pub tree_tool_custom_template: String = "treeToolCustomTemplate",
    pub tree_default_path: String = "treeDefaultPath",
    pub tree_read_start_separator: String = "treeReadStartSeparator",
    pub tree_read_end_separator: String = "treeReadEndSeparator",
    pub tree_home_glyph: String = "treeHomeGlyph",
    pub tree_more_marker: String = "treeMoreMarker",
    pub tree_bash_command_limit: usize = "treeBashCommandLimit",
    pub tree_custom_args_limit: usize = "treeCustomArgsLimit",
    pub tree_content_limit: usize = "treeContentLimit",
    pub tree_error_limit: usize = "treeErrorLimit",
    pub tree_aborted_text: String = "treeAbortedText",
    pub tree_compaction_template: String = "treeCompactionTemplate",
    /// The `/tree` row a handoff entry draws as. `{}` is the token count in thousands.
    pub tree_handoff_template: String = "treeHandoffTemplate",
    pub tree_branch_summary_template: String = "treeBranchSummaryTemplate",
    pub tree_custom_message_template: String = "treeCustomMessageTemplate",
    pub tree_bash_template: String = "treeBashTemplate",
    pub tree_model_template: String = "treeModelTemplate",
    pub tree_thinking_template: String = "treeThinkingTemplate",
    pub tree_custom_template: String = "treeCustomTemplate",
    pub tree_context_omit_template: String = "treeContextOmitTemplate",
    pub tree_context_replace_template: String = "treeContextReplaceTemplate",
    pub tree_label_entry_template: String = "treeLabelEntryTemplate",
    pub tree_cleared_label: String = "treeClearedLabel",
    pub tree_title_template: String = "treeTitleTemplate",
    pub tree_empty_title: String = "treeEmptyTitle",
    pub tree_empty_title_italic: bool = "treeEmptyTitleItalic",
    pub tree_other_template: String = "treeOtherTemplate",
    pub tree_label_template: String = "treeLabelTemplate",
    pub tree_counter_template: String = "treeCounterTemplate",
    pub tree_status_default: String = "treeStatusDefault",
    pub tree_status_no_tools: String = "treeStatusNoTools",
    pub tree_status_user: String = "treeStatusUser",
    pub tree_status_labeled: String = "treeStatusLabeled",
    pub tree_status_all: String = "treeStatusAll",
    pub tree_accent: [u8; 3] = "treeAccent",
    pub tree_success: [u8; 3] = "treeSuccess",
    pub tree_muted: [u8; 3] = "treeMuted",
    pub tree_dim: [u8; 3] = "treeDim",
    pub tree_warning: [u8; 3] = "treeWarning",
    pub tree_error: [u8; 3] = "treeError",
    pub tree_custom_message_label: [u8; 3] = "treeCustomMessageLabel",
    pub tree_border_accent: [u8; 3] = "treeBorderAccent",
    pub tree_selected_bg: [u8; 3] = "treeSelectedBg",
    pub tree_selected_bold: bool = "treeSelectedBold",
    pub tree_already_at_point: String = "treeAlreadyAtPoint",
    pub tree_navigated_notice: String = "treeNavigatedNotice",
    /// The `/tree` label prompt's hint, the notice after a label is written, and the notice after
    /// one is cleared. `{label}` is the label written.
    pub tree_label_hint: String = "treeLabelHint",
    pub tree_label_set: String = "treeLabelSet",
    pub tree_label_cleared: String = "treeLabelCleared",
    /// The `/tree` branch summary's choices, custom prompt hint and notices, from the `treeSummary*`
    /// and `treeSummarize*` keys.
    pub tree_summary_no: String = "treeSummaryNo",
    pub tree_summary_ask: String = "treeSummaryAsk",
    pub tree_summary_no_match: String = "treeSummaryNoMatch",
    pub tree_summarize: String = "treeSummarize",
    pub tree_summarize_custom: String = "treeSummarizeCustom",
    pub tree_summary_custom_hint: String = "treeSummaryCustomHint",
    pub tree_summary_cancelled: String = "treeSummaryCancelled",
    pub tree_summarizing: String = "treeSummarizing",
    /// Percent of the rows the screen leaves that the `/tree` list window takes.
    pub tree_height_percent: usize = "treeHeightPercent",
    /// Shortest list window; the header is left out when the screen is too short for both.
    pub tree_min_visible_rows: usize = "treeMinVisibleRows",
    /// First row of the `/tree` screen. Empty leaves the row out.
    pub tree_header_title: String = "treeHeaderTitle",
    /// The key hints row. `{confirm}`, `{cancel}`, `{filter}`, `{userOnly}` and `{label}` are the first key bound to those actions.
    pub tree_help_template: String = "treeHelpTemplate",
    /// The search row; `{query}` is the text typed so far.
    pub tree_search_template: String = "treeSearchTemplate",
    /// Repeated across the width under the header.
    pub tree_rule: String = "treeRule",
    /// A multi-line entry shows its first non-blank line only; otherwise its lines are joined.
    pub tree_first_line_only: bool = "treeFirstLineOnly",
    /// The session picker's age for a time under a minute.
    pub age_now: String = "ageNow",
    /// The session picker's age in minutes. `{n}` is the count.
    pub age_minutes: String = "ageMinutes",
    /// The session picker's age in hours. `{n}` is the count.
    pub age_hours: String = "ageHours",
    /// The session picker's age in days. `{n}` is the count.
    pub age_days: String = "ageDays",
    /// The session picker's age in weeks. `{n}` is the count.
    pub age_weeks: String = "ageWeeks",
    /// The session picker's age in months. `{n}` is the count.
    pub age_months: String = "ageMonths",
    /// The session picker's age in years. `{n}` is the count.
    pub age_years: String = "ageYears",
    /// The hint row the first press of the quit key draws on an empty input. `{key}` is the quit key.
    pub quit_hint: String = "quitHint",
    /// The same hint row while a reply or command runs. `{key}` is the quit key.
    pub quit_busy_hint: String = "quitBusyHint",
    /// The line printed after the chat closes on a quit that left a reply running in the daemon.
    pub reply_kept_hint: String = "replyKeptHint",
    /// The line printed after the chat closes. `{id}` is the session's id.
    pub resume_hint: String = "resumeHint",
    /// Drawn when `!` is run while a reply is still running.
    pub bash_busy_notice: String = "bashBusyNotice",
    /// Drawn in place of a `!` command's output when it printed nothing.
    pub bash_no_output_text: String = "bashNoOutputText",
    /// Drawn after a `!` command exits with a code other than zero. `{code}` is the exit code.
    pub bash_exit_code_notice: String = "bashExitCodeNotice",
    /// Drawn after a `!` command is cancelled.
    pub bash_cancelled_notice: String = "bashCancelledNotice",
    /// The `/daemon` status row. `{pid}`, `{build}`, `{uptime}` (seconds) and `{sessions}` are the answering daemon's.
    pub daemon_status_format: String = "daemonStatusFormat",
    /// `/daemon`'s drift row when the installed `frank` is the daemon's build. `{build}` is the sha.
    pub daemon_drift_same: String = "daemonDriftSame",
    /// `/daemon`'s drift row when the installed `frank` is another build. `{installed}` and `{build}` are the shas.
    pub daemon_drift_format: String = "daemonDriftFormat",
    /// `/daemon`'s drift row when the installed `frank` did not report a build. `{reason}` is why.
    pub daemon_drift_unknown: String = "daemonDriftUnknown",
    /// `/daemon` text when no daemon answers.
    pub daemon_not_running: String = "daemonNotRunning",
    /// `/daemon start` text after it started a daemon. `{pid}` is its pid.
    pub daemon_started_format: String = "daemonStartedFormat",
    /// `/daemon start` text when a daemon already answers. `{pid}` is its pid.
    pub daemon_already_format: String = "daemonAlreadyFormat",
    /// `/daemon stop` text after the drain. `{pid}` is the pid that stopped.
    pub daemon_stopped_format: String = "daemonStoppedFormat",
    /// `/daemon` error for a subcommand it does not know.
    pub daemon_usage: String = "daemonUsage",
    /// `/daemon` error in a chat that holds no daemon launch path.
    pub daemon_no_control: String = "daemonNoControl",
    /// The notice above the `/daemon stop` confirm picker. `{count}` is the other sessions on the daemon.
    pub daemon_stop_ask_format: String = "daemonStopAskFormat",
    /// The confirm picker's row that leaves the daemon running.
    pub daemon_stop_keep: String = "daemonStopKeep",
    /// The confirm picker's row that stops the daemon.
    pub daemon_stop_confirm: String = "daemonStopConfirm",
    /// `/daemon stop` text after the confirm picker kept the daemon.
    pub daemon_kept: String = "daemonKept",
    /// Drawn beside the active profile's row in the profile picker.
    pub profile_active_badge: String = "profileActiveBadge",
    /// The profile picker's description column: `{roles}` is the profile's role-row count.
    pub profile_roles_format: String = "profileRolesFormat",
    /// The restart subject for a restart the user asked for.
    pub restart_asked_subject: String = "restartAskedSubject",
    /// The restart subject for a restart a new build caused. `{build}` is the build id.
    pub restart_build_subject: String = "restartBuildSubject",
    /// The restart waiting line when one background job runs. `{subject}` is the restart subject.
    pub restart_waiting_one: String = "restartWaitingOne",
    /// The restart waiting line when several background jobs run. `{subject}` and `{count}` are filled in.
    pub restart_waiting_many: String = "restartWaitingMany",
    /// Drawn when the interrupt key cancels a pending restart.
    pub restart_cancelled: String = "restartCancelled",
    /// Drawn when the installed build changes again while a restart watches it.
    pub restart_build_changed_again: String = "restartBuildChangedAgain",
    /// Drawn when the new build cannot run. `{reason}` is the reason.
    pub restart_cannot_run: String = "restartCannotRun",
    /// The starting frame's status row while a chat that a refresh started waits for the daemon and its session.
    pub restart_reloading_status: String = "restartReloadingStatus",
    /// The same status row on any other start.
    pub restart_starting_status: String = "restartStartingStatus",
    /// The first part of the resumed notice. `{version}` and `{sha}` are the build's version and commit.
    pub resumed_status: String = "resumedStatus",
    /// Part of the resumed notice when a draft was kept.
    pub resumed_kept_draft: String = "resumedKeptDraft",
    /// Part of the resumed notice when a scroll position was kept. `{row}` is the row.
    pub resumed_kept_scroll: String = "resumedKeptScroll",
    /// Part of the resumed notice when one queued message was kept.
    pub resumed_kept_queued_one: String = "resumedKeptQueuedOne",
    /// Part of the resumed notice when several queued messages were kept. `{count}` is how many.
    pub resumed_kept_queued_many: String = "resumedKeptQueuedMany",
    /// The `/cost` report. `{requests}`, `{input}`, `{output}`, `{cacheRead}`, `{cacheWrite}`, `{cost}` and `{models}` are filled in; `{models}` is the per-model rows.
    pub cost_report_template: String = "costReportTemplate",
    /// One row of the `/cost` report per model, when more than one ran. `{model}` and `{cost}` are filled in.
    pub cost_model_row_template: String = "costModelRowTemplate",
    /// The `/cost` and `/session` total when some call rows have no price. `{cost}` is the sum of the priced rows and `{count}` how many it leaves out.
    pub cost_partial_template: String = "costPartialTemplate",
    /// Drawn in place of a `/cost` count or USD amount that no call row reported.
    pub cost_unknown_text: String = "costUnknownText",
    /// The reason a failed `/copy` task gives for `copy_failed_notice`. `{error}` is the join error.
    pub copy_task_failed_reason: String = "copyTaskFailedReason",
    /// Drawn when a built-in command typed during a reply waits for the reply to finish. `{command}` is the typed line.
    pub waits_for_reply_notice: String = "waitsForReplyNotice",
    /// Drawn after a built-in command typed during a reply has stopped the reply and run. `{command}` is the typed line.
    pub stops_reply_notice: String = "stopsReplyNotice",
    /// Drawn when a command that only an idle chat runs is typed beside a reply or a hold; the line goes back to the input. `{command}` is the command's name.
    pub command_needs_idle_notice: String = "commandNeedsIdleNotice",
    /// Drawn when a model changed during a reply is saved: it applies from the reply's next request. `{model}` is the selector.
    pub saved_model_notice: String = "savedModelNotice",
    /// Drawn when a profile switched during a reply is saved: it applies before the next message. `{profile}` is the name.
    pub saved_profile_notice: String = "savedProfileNotice",
    /// Drawn when a thinking level changed during a reply is saved: it applies from the next request. `{level}` is the level.
    pub saved_level_notice: String = "savedLevelNotice",
    /// Drawn when fast mode is turned on during a reply: it applies when the reply finishes.
    pub saved_fast_on_notice: String = "savedFastOnNotice",
    /// Drawn when fast mode is turned off during a reply: it applies when the reply finishes.
    pub saved_fast_off_notice: String = "savedFastOffNotice",
    /// Drawn when plan mode is turned on during a reply: it applies before the next message.
    pub saved_plan_on_notice: String = "savedPlanOnNotice",
    /// Drawn when plan mode is turned off during a reply: it applies before the next message.
    pub saved_plan_off_notice: String = "savedPlanOffNotice",
    /// Drawn when vibe mode is turned on during a reply: it applies before the next message.
    pub saved_vibe_on_notice: String = "savedVibeOnNotice",
    /// Drawn when vibe mode is turned off during a reply: it applies before the next message.
    pub saved_vibe_off_notice: String = "savedVibeOffNotice",
    /// Drawn when subagents are turned on during a reply: they apply before the next message.
    pub saved_subagents_on_notice: String = "savedSubagentsOnNotice",
    /// Drawn when subagents are turned off during a reply: they apply before the next message.
    pub saved_subagents_off_notice: String = "savedSubagentsOffNotice",
    /// Drawn after `/fast on` on an idle chat.
    pub fast_on_notice: String = "fastOnNotice",
    /// Drawn after `/fast off` on an idle chat.
    pub fast_off_notice: String = "fastOffNotice",
    /// Drawn after `/copy` puts the last reply on the clipboard.
    pub copy_done_notice: String = "copyDoneNotice",
    /// Drawn after a drag selection is copied to the clipboard.
    pub copy_selection_done_notice: String = "copySelectionDoneNotice",
    /// Drawn when `/copy` has no assistant reply to copy.
    pub copy_empty_notice: String = "copyEmptyNotice",
    /// Drawn when the copy command fails. `{error}` is the reason.
    pub copy_failed_notice: String = "copyFailedNotice",
    /// Drawn while a scheduled retry waits. `{attempt}` and `{maxAttempts}` are the retry's numbers,
    /// `{seconds}` is the time left and `{key}` is the interrupt key.
    pub retry_status: String = "retryStatus",
    /// The retry row's text while `chat.cancelConfirmMs` is above 0. The same fills as `retry_status`.
    pub retry_status_twice: String = "retryStatusTwice",
    /// Drawn when the interrupt key (`app.interrupt`) cancels a retry wait. `{attempt}` is the retry's
    /// number and `{reason}` is `retry_cancelled_reason`.
    pub retry_failed_status: String = "retryFailedStatus",
    /// The reason a cancelled retry gives for `retry_failed_status`.
    pub retry_cancelled_reason: String = "retryCancelledReason",
    pub settings_id_style: Vec<TextWord> = "settingsIdStyle",
    /// The hint row under the settings picker: `{layer}` names the file Enter would write.
    pub settings_pick_hint: String = "settingsPickHint",
    /// The hint row under the settings picker's Basic tab while nothing is typed.
    pub settings_basic_hint: String = "settingsBasicHint",
    /// The label of the settings tab that lists the basic settings, with its count.
    pub settings_tab_basic: String = "settingsTabBasic",
    /// The label of the settings tab that lists every setting, when `chat.settingsView` is `basic`.
    pub settings_tab_advanced: String = "settingsTabAdvanced",
    /// The label of the settings tab that lists every setting, when `chat.settingsView` is `advanced`.
    pub settings_tab_all: String = "settingsTabAll",
    /// The glyph drawn before the selected settings tab's label.
    pub settings_tab_marker: String = "settingsTabMarker",
    /// The text drawn between settings tab labels.
    pub settings_tab_separator: String = "settingsTabSeparator",
    /// The palette index of the selected settings tab's label.
    pub settings_tab_selected: u8 = "settingsTabSelected",
    /// The palette index of the unselected settings tab labels.
    pub settings_tab_idle: u8 = "settingsTabIdle",
    /// The hint row while a setting's options are listed: `{id}` is the key.
    pub settings_choose_hint: String = "settingsChooseHint",
    /// The notice for Enter on a list or table key: `{id}` is the key.
    pub settings_table_notice: String = "settingsTableNotice",
    /// `{layer}` in the settings hint for a key that is written to the global settings file.
    pub settings_layer_global: String = "settingsLayerGlobal",
    /// `{layer}` in the settings hint for a key that is written to the project settings file.
    pub settings_layer_project: String = "settingsLayerProject",
    /// The header a `/settings` group of keys with no section draws, when `chat.settingsSectionHeaders` is on.
    pub settings_top_level_header: String = "settingsTopLevelHeader",
    /// Text styles: each is a list of `bold`, `dim`, `italic`, `underline` or `reversed`; an empty
    /// list draws the plain text.
    pub pending_style: Vec<TextWord> = "pendingStyle",
    pub pending_glyph: String = "pendingGlyph",
    /// The label of a queued steering row above the input.
    pub pending_steering_label: String = "pendingSteeringLabel",
    /// The label of a queued follow-up row above the input.
    pub pending_follow_up_label: String = "pendingFollowUpLabel",
    /// The hint row under the queued rows. `{key}` is the key bound to `app.message.dequeue`.
    pub pending_dequeue_hint: String = "pendingDequeueHint",
    /// The hint row shown while a follow-up is queued. `{key}` is the key bound to `app.message.promote`.
    pub pending_promote_hint: String = "pendingPromoteHint",
    /// The colour of a queued steering row.
    pub pending_steering_colour: u8 = "pendingSteeringColour",
    /// The colour of a queued follow-up row.
    pub pending_follow_up_colour: u8 = "pendingFollowUpColour",
    /// Drawn before a queued steering message, gutter included.
    pub pending_steering_prefix: String = "pendingSteeringPrefix",
    /// Drawn before a queued follow-up message, gutter included.
    pub pending_follow_up_prefix: String = "pendingFollowUpPrefix",
    /// Appended to a queued message that has more lines than the one shown. `{count}` is how many.
    pub pending_more_lines: String = "pendingMoreLines",
    /// The `/model` and model-cycle status line. `{model}` is the model id.
    pub model_status: String = "modelStatus",
    /// Drawn when a model pick is saved as default. `{model}` is the model id and `{role}` the role.
    pub model_default_saved: String = "modelDefaultSaved",
    /// Drawn when a thinking level pick is saved as default. `{level}` is the level, `{role}` the role and `{model}` the model id.
    pub thinking_default_saved: String = "thinkingDefaultSaved",
    /// Appended to `model_status` when the model reasons and the level is not `off`. `{level}` is the level.
    pub model_thinking_suffix: String = "modelThinkingSuffix",
    /// Drawn when model cycling has only one model in the scope.
    pub model_cycle_one_scoped: String = "modelCycleOneScoped",
    /// Drawn when model cycling has only one model available.
    pub model_cycle_one_available: String = "modelCycleOneAvailable",
    /// Drawn after the model id in the model picker when the model is the default.
    pub model_default_badge: String = "modelDefaultBadge",
    /// Drawn after the model id in the model picker when the model is the chat's current one.
    pub model_current_badge: String = "modelCurrentBadge",
    /// The model picker's description column: `{window}` is the model's context window.
    pub model_window_format: String = "modelWindowFormat",
    /// Appended to the model picker's description column when the model reasons.
    pub model_reasoning_badge: String = "modelReasoningBadge",
    /// The model picker's price text: `{input}` and `{output}` are dollars per million tokens, or `-` when unpriced.
    pub model_cost_format: String = "modelCostFormat",
    /// The widest the model picker's name column grows, in columns, before its description
    /// column starts.
    pub model_picker_name_max: usize = "modelPickerNameMax",
    /// Template for a truncated tool body. `{count}` is the hidden line count, `{key}` is
    /// the expand binding's key.
    pub more_lines: String = "moreLines",
    pub collapsed_body_lines: usize = "collapsedBodyLines",
    pub collapsed_bash_lines: usize = "collapsedBashLines",
    pub collapsed_default_lines: usize = "collapsedDefaultLines",
    /// Lines of an error row drawn with detail off; `/detail` and the expand key (`app.tools.expand`) draw all of them.
    pub collapsed_error_lines: usize = "collapsedErrorLines",
    /// Fold only when more than this many lines would be hidden; fewer show in full, since a
    /// fold row that hides one line costs a row and saves none.
    pub collapsed_slack_lines: usize = "collapsedSlackLines",
    /// Tools whose collapsed card keeps the last lines, so the end of a long build shows.
    pub collapsed_tail_tools: Vec<String> = "collapsedTailTools",
    /// `more_lines` for exactly one hidden line.
    pub more_line_one: String = "moreLineOne",
    /// Suffix on a folded harness turn's row naming how many tools it ran: {count} is the number.
    pub fold_tools: String = "foldTools",
    /// fold_tools for exactly one tool.
    pub fold_tools_one: String = "foldToolsOne",
    /// The footer's look, from `[footer]` in a theme file. Which segments draw is the
    /// `chat.footer.segments` settings key.
    pub footer: ThemeFooter = "footer",
    /// The top bar's look, from `[topbar]` in a theme file.
    pub topbar: ThemeTopbar = "topbar",
    /// The thinking phase's status-row spinner. Each field is optional; an unset one falls back to the
    /// shared `spinnerFrames`, `spinnerIntervalMs` and `busySpinnerColour`.
    pub thinking_spinner_frames: Option<Frames> = "thinkingSpinnerFrames",
    pub thinking_spinner_interval_ms: Option<u64> = "thinkingSpinnerIntervalMs",
    pub thinking_spinner_colour: Option<u8> = "thinkingSpinnerColour",
    /// The replying phase's status-row spinner, as the thinking phase's.
    pub replying_spinner_frames: Option<Frames> = "replyingSpinnerFrames",
    pub replying_spinner_interval_ms: Option<u64> = "replyingSpinnerIntervalMs",
    pub replying_spinner_colour: Option<u8> = "replyingSpinnerColour",
    /// The tool phase's status-row spinner, as the thinking phase's.
    pub tool_spinner_frames: Option<Frames> = "toolSpinnerFrames",
    pub tool_spinner_interval_ms: Option<u64> = "toolSpinnerIntervalMs",
    pub tool_spinner_colour: Option<u8> = "toolSpinnerColour",
    /// The retry phase's status-row spinner, as the thinking phase's.
    pub retry_spinner_frames: Option<Frames> = "retrySpinnerFrames",
    pub retry_spinner_interval_ms: Option<u64> = "retrySpinnerIntervalMs",
    pub retry_spinner_colour: Option<u8> = "retrySpinnerColour",
    /// The compacting phase's status-row spinner, as the thinking phase's.
    pub compacting_spinner_frames: Option<Frames> = "compactingSpinnerFrames",
    pub compacting_spinner_interval_ms: Option<u64> = "compactingSpinnerIntervalMs",
    pub compacting_spinner_colour: Option<u8> = "compactingSpinnerColour",
    /// The reattaching phase's status-row spinner, as the thinking phase's.
    pub reattaching_spinner_frames: Option<Frames> = "reattachingSpinnerFrames",
    pub reattaching_spinner_interval_ms: Option<u64> = "reattachingSpinnerIntervalMs",
    pub reattaching_spinner_colour: Option<u8> = "reattachingSpinnerColour",
}
}

/// The footer's look, from `[footer]` in a theme file. Each `…Style` key of the older theme files is
/// still accepted as an alias of its colour key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ThemeFooter {
    pub segment_separator: String,
    pub spinner_frames: Frames,
    /// The activity slot's glyph frames; unset, the footer's `spinner_frames`.
    pub activity_spinner_frames: Option<Frames>,
    pub bar_width_cells: usize,
    pub bar_filled: String,
    pub bar_empty: String,
    pub model_bold: bool,
    #[serde(alias = "spinnerStyle")]
    pub spinner_colour: u8,
    /// The activity slot's glyph colour; unset, the activity kind's own colour.
    pub activity_spinner_colour: Option<u8>,
    #[serde(alias = "elapsedStyle")]
    pub elapsed_colour: u8,
    #[serde(alias = "contextStyle")]
    pub context_colour: u8,
    #[serde(alias = "costStyle")]
    pub cost_colour: u8,
    pub ttft_format: String,
    #[serde(alias = "ttftStyle")]
    pub ttft_colour: u8,
    pub prefill_rate_format: String,
    #[serde(alias = "prefillRateStyle")]
    pub prefill_rate_colour: u8,
    pub decode_rate_format: String,
    #[serde(alias = "decodeRateStyle")]
    pub decode_rate_colour: u8,
    pub total_rate_format: String,
    #[serde(alias = "totalRateStyle")]
    pub total_rate_colour: u8,
    #[serde(alias = "separatorStyle")]
    pub separator_colour: u8,
    pub model_colour: u8,
    /// The context figure turns to the warn colour at or past `context_warn_percent` of the window and
    /// to the full colour at or past `context_full_percent`.
    pub context_warn_colour: u8,
    pub context_full_colour: u8,
    pub context_warn_percent: u8,
    pub context_full_percent: u8,
    /// Plan, loop and goal state change what the chat does, so each has its own accent.
    pub plan_colour: u8,
    pub loop_colour: u8,
    pub goal_colour: u8,
    /// The footer's activity segment draws each kind of background work in its own colour.
    pub activity_update_colour: u8,
    pub activity_gate_colour: u8,
    pub activity_build_colour: u8,
    pub activity_jobs_colour: u8,
    /// The footer's daemon and profile segments each draw in their own colour.
    pub daemon_colour: u8,
    pub profile_colour: u8,
    /// The footer's child segment draws in its own colour.
    pub child_colour: u8,
    /// The footer's delegation and orchestrate segments each draw in their own colour.
    pub delegation_colour: u8,
    pub orchestrate_colour: u8,
    /// A prefill rate is drawn only from a time-to-first-token at least this long, in ms.
    pub prefill_floor_ms: u64,
    /// A decode rate is drawn only from a decode window at least this long, in ms.
    pub decode_floor_ms: u64,
    /// How often the footer's activity segment's spinner advances, in ms.
    pub activity_interval_ms: u64,
}

/// The built-in frame sets a frames key may name in place of listing its frames. `braille` is the
/// busy spinner's default; `slide` is the compacting phase's set.
const BUILT_IN_FRAMES: &[(&str, &[&str])] = &[
    (
        "braille",
        &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"],
    ),
    (
        "slide",
        &["[=   ]", "[ =  ]", "[  = ]", "[   =]", "[  = ]", "[ =  ]"],
    ),
];

/// A spinner's frames in a theme file: a list of frames, or the name of a built-in set. A list is
/// refused when it is empty, since the spinner steps through the frames.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Frames(pub Vec<String>);

/// The top bar's draw style, `style` in `[topbar]`: each segment a rounded pill, the pills on a
/// strip with lanes, landing and build on a second row, or a bar per segment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TopbarStyle {
    #[default]
    Pills,
    Strip,
    Bars,
}

/// The top bar's look, from `[topbar]` in a theme file. Colours are 256-colour palette indices.
/// `capLeft` and `capRight` are the caps that round each pill: Nerd Font glyphs, or plain characters
/// on a terminal without them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ThemeTopbar {
    pub style: TopbarStyle,
    pub model_colour: u8,
    pub session_colour: u8,
    pub context_colour: u8,
    pub context_warn_colour: u8,
    pub context_full_colour: u8,
    pub usage_colour: u8,
    pub usage_windows: bool,
    pub plan_colour: u8,
    pub lanes_colour: u8,
    pub landing_colour: u8,
    pub build_colour: u8,
    pub pool_colour: u8,
    pub clock_colour: u8,
    pub pill_bg_colour: u8,
    pub strip_bg_colour: u8,
    pub bar_filled_colour: u8,
    pub bar_empty_colour: u8,
    pub cap_left: String,
    pub cap_right: String,
    /// The session tabs' colours: the tab in view, a tab with unread output, and a tab that asks.
    pub tab_colour: u8,
    pub tab_current_colour: u8,
    pub tab_unread_colour: u8,
    pub tab_ask_colour: u8,
    /// The session tabs' state glyphs: running, idle, asking and unread.
    pub tab_running_glyph: String,
    pub tab_idle_glyph: String,
    pub tab_ask_glyph: String,
    pub tab_unread_glyph: String,
}

/// A text style word in a theme file. Each one adds one modifier to the text it styles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextWord {
    Bold,
    Dim,
    Italic,
    Underline,
    Reversed,
    Strikethrough,
}

/// A panel colour from a theme file: a 256-colour palette index, `"default"` for the terminal's own
/// colour, or `"#rrggbb"` for a 24-bit colour (digits of either case). A painter draws the `Rgb` as it
/// is on a terminal that shows 24-bit colour, and as the nearest palette index on one that does not.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ThemeColour {
    Index(u8),
    Default,
    Rgb(u8, u8, u8),
}

impl Default for ThemeColour {
    fn default() -> Self {
        Self::Index(0)
    }
}

/// Prints an index as its number, the form the look's debug text had when these keys were plain
/// palette indices. frank-theme's golden tests fingerprint that text, so a theme with no hex colour
/// keeps its pinned look.
impl fmt::Debug for ThemeColour {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Index(index) => write!(f, "{index}"),
            Self::Default => f.write_str("default"),
            Self::Rgb(r, g, b) => write!(f, "#{r:02x}{g:02x}{b:02x}"),
        }
    }
}

impl ThemeColour {
    /// Reads a colour that a theme file gives as a string: `"default"` or `"#rrggbb"`. A palette
    /// index is a number, so it is read by the deserializer, not here.
    fn parse(text: &str) -> Option<Self> {
        if text == "default" {
            return Some(Self::Default);
        }
        let digits = text.strip_prefix('#')?;
        if digits.len() != 6 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let channel = |range: std::ops::Range<usize>| u8::from_str_radix(&digits[range], 16).ok();
        Some(Self::Rgb(channel(0..2)?, channel(2..4)?, channel(4..6)?))
    }
}

impl<'de> Deserialize<'de> for ThemeColour {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ColourVisitor;

        impl serde::de::Visitor<'_> for ColourVisitor {
            type Value = ThemeColour;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a 256-colour palette index, \"default\", or \"#rrggbb\"")
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<ThemeColour, E> {
                u8::try_from(value)
                    .map(ThemeColour::Index)
                    .map_err(|_| E::custom(format!("a palette index is 0 to 255, found {value}")))
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<ThemeColour, E> {
                u64::try_from(value)
                    .map_err(|_| E::custom(format!("a palette index is 0 to 255, found {value}")))
                    .and_then(|value| self.visit_u64(value))
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<ThemeColour, E> {
                ThemeColour::parse(value).ok_or_else(|| {
                    E::custom(format!(
                        "expected a palette index, \"default\", or \"#rrggbb\", found {value:?}"
                    ))
                })
            }
        }

        deserializer.deserialize_any(ColourVisitor)
    }
}

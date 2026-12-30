use super::*;
use crate::chat_zone::zone_name;

#[path = "chat_moved.rs"]
mod chat_moved;
#[path = "chat_rows.rs"]
mod chat_rows;
use chat_moved::{segment_name, tui_mode_name};

/// The chat's preferences, from the `[chat]` settings table.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatSettings {
    pub timestamp_zone: TimestampZone,
    /// How the chat takes the screen: the alternate screen, or the main screen with the
    /// transcript left in scrollback when the run ends.
    pub tui_mode: TuiMode,
    /// Where the chat's turns run: in the daemon, or in the chat process on its own session file.
    pub placement: Placement,
    pub footer: ChatFooterSettings,
    pub topbar: ChatTopbarSettings,
    pub input_border: ChatInputBorderSettings,
    pub select_max_visible: usize,
    pub picker_max_visible: usize,
    /// Percent of the chat's height the input box may take before its rows scroll.
    pub input_max_height_percent: usize,
    pub fd_path: String,
    pub fd_max_results: usize,
    pub file_completion_max_items: usize,
    pub folder_mention_max_entries: usize,
    pub fd_base_depth: usize,
    pub fd_poll_interval_ms: u64,
    pub copy_command: String,
    /// The editor command `app.chat.editor` (`ctrl+g`) and a lone-`$` line run on the input draft. Empty means `$EDITOR`, then `$VISUAL`, then `vi`.
    pub external_editor: String,
    /// The program `/tab` and the session picker's new-tab key start, as an argument list with no shell. `{cwd}` and `{session}` in an argument are replaced. Empty opens nothing.
    pub new_tab_command: Vec<String>,
    pub git_refresh_ms: u64,
    /// Seconds between re-reads of the quota windows the footer and the top bar show.
    pub usage_refresh_secs: std::num::NonZeroU64,
    pub hide_thinking_block: bool,
    pub expand_thinking: bool,
    /// When true a pasted image draws in the transcript as a thumbnail or a dimension block; when
    /// false the transcript keeps only the `[Image #N]` marker.
    pub pasted_images: bool,
    /// Most columns a pasted image's thumbnail takes in the transcript.
    pub pasted_image_max_cols: u16,
    /// Most text rows a pasted image's thumbnail takes in the transcript; each row holds two pixels.
    pub pasted_image_max_rows: u16,
    /// Flag a run whose final reply names a source file with no tool call and no file:line
    /// citation (see claim_check::evidence_gap).
    pub require_evidence: bool,
    /// Draws a model's read of a skill (`read` with a skill reference of the form `skill:` then the name) as a `Skill` card in the transcript, not a `Read` card. `false` keeps the Read card.
    pub skill_cards: bool,
    /// Whether a fenced mermaid block is drawn as a diagram by the text mermaid painter; `false`
    /// keeps the fence as a code block.
    pub diagrams: bool,
    /// Whether the Rules card draws a decision line for each decision-model call and each regex or
    /// code check; `false` draws the rule fires only, as before.
    pub show_decisions: bool,
    /// Whether `/settings` draws a header row above each section's keys.
    pub settings_section_headers: bool,
    /// What `/settings` opens on: the basic settings with a tab for the rest, or every setting.
    pub settings_view: SettingsView,
    pub transcript_keep_rows: usize,
    /// Whether the idle row above the input names the scroll, history and panel keys.
    pub key_hints: bool,
    /// What the send key queues while a reply runs.
    pub busy_enter: BusyEnter,
    /// Whether a steering message reaches a tool call that has a side effect.
    pub interrupt_mode: InterruptMode,
    /// Whether link text is an OSC 8 hyperlink with its URL hidden: `auto` follows the terminal.
    pub hyperlinks: Hyperlinks,
    /// Which chat design draws: `classic` is the old look, `redesign` the new one.
    pub design: ChatDesign,
    /// Least screen width in columns at which the redesign (`chat.design = redesign`) draws its sidebar column right of the chat.
    pub sidebar_min_cols: u16,
    /// Width in columns of the redesign's sidebar column, divider included.
    pub sidebar_cols: u16,
    /// The theme `theme = "auto"` draws with when the terminal reports a light background.
    pub light_theme: String,
    /// The theme `theme = "auto"` draws with when the terminal reports a dark background, or does
    /// not answer.
    pub dark_theme: String,
    /// Milliseconds the startup OSC 11 background query waits for the terminal.
    pub color_query_timeout_ms: u64,
    /// Milliseconds the startup keyboard-protocol query waits for the terminal's answer.
    pub keyboard_query_timeout_ms: u64,
    /// Whether the startup probe asks the terminal for the TSP native surface. When Tern answers the startup hello, the chat opens surface `s1` inline and draws the whole transcript and the composer as native parts, and the ANSI chat is not painted while that surface is open. Off by default. The surface is inline, so a fullscreen chat leaves the alternate screen when it opens.
    pub native_surface: bool,
    /// The width the native surface's transcript cards and composer take at most, a Tern width `<n>ch` (`max.w`), default `96ch`. Read only while the native surface is on.
    pub native_surface_width: String,
    /// Whether Frank reports its run state to the terminal with OSC 7501 (idle, working, blocked, done, error), so a terminal such as Tern shows whether it is working or waiting on you.
    pub program_status: bool,
    /// Whether the terminal gets a notification when a long turn ends or a question waits while you are in another window.
    pub notice: Notice,
    /// Least seconds a turn must have run for its end to send a notification.
    pub notice_min_secs: u64,
    /// Whether a notification also rings the terminal bell.
    pub notice_bell: bool,
    /// Most columns of the reply or question a notification shows after the chat title.
    pub notice_max_cols: usize,
    /// Whether the FRANK block wordmark shows on the empty chat's top rows at start.
    pub startup_wordmark: bool,
    /// Whether the chat prints the new build's changelog after the resumed notice when a refresh
    /// resumes the chat on a new build. `true` prints the newest `## ` section of the changelog,
    /// the same text `/changelog` prints; `false` prints only the resumed notice.
    pub resumed_changelog: bool,
    /// Seconds a shutdown gets once the chat's terminal is gone.
    pub hangup_secs: u64,
    /// Characters of the sending process's command line the exit reason names.
    pub exit_sender_argv_max_chars: usize,
    /// Frames per second the chat draws at most while something changed.
    pub redraw_fps: u64,
    /// Milliseconds between a pending /restart's looks at the running jobs; `0` counts as 1.
    pub restart_poll_ms: u64,
    /// Milliseconds between an idle chat's stats of the settings and theme files; `0` counts as 1.
    pub look_poll_ms: u64,
    /// Milliseconds a `frank studio` write waits for the daemon's look-reload reply; `0` counts as 1.
    pub look_poke_timeout_ms: u64,
    /// Milliseconds between an idle chat's looks for agent mail; `0` counts as 1.
    pub hub_poll_ms: u64,
    /// Milliseconds of the static chat's clock, which moves the elapsed counter; `0` counts as 1.
    pub static_tick_ms: u64,
    /// Milliseconds a loop turn's slowest phase may take before one `stall` line is appended to
    /// the chat process log.
    pub stall_ms: u64,
    /// Most `hud geometry` and `terminal size` lines the chat appends to the chat process log per
    /// minute; `0` writes neither.
    pub layout_log_per_minute: u64,
    /// Size cap in bytes of what the chat reads from a running child's session file per frame tick.
    pub task_tail_max_bytes: u64,
    /// Least time between two reads of a running child's session file for the task card's live lines.
    pub task_tail_poll_ms: u64,
    /// Whether a running task's card is pinned above the input.
    pub pin_task_card: bool,
    /// Whether the transcript shows the messages this chat's own lanes send each other.
    pub agent_messages: bool,
    /// Whether a streamed reply is revealed at a paced rate rather than as each delta arrives.
    pub smooth_streaming: bool,
    /// Characters per second the paced reveal shows when nothing is buffered.
    pub reveal_base_cps: f64,
    /// Characters per second the paced reveal adds per buffered character.
    pub reveal_backlog_gain: f64,
    /// Characters per second the paced reveal never goes past.
    pub reveal_max_cps: f64,
    /// Milliseconds of elapsed time one paced-reveal step may credit, so an idle gap cannot dump the
    /// next burst at once. Read while `smooth_streaming` is on.
    pub reveal_max_step_ms: u64,
    /// Shortest `/loop` interval in seconds.
    pub loop_min_interval_secs: u64,
    /// Longest `/loop` interval in seconds.
    pub loop_max_interval_secs: u64,
    /// Most runs one `/loop` makes; `0` means no cap.
    pub loop_max_runs: u64,
    /// Seconds one `/loop` stays active at most; `0` means no cap.
    pub loop_max_duration_secs: u64,
    /// Prompts the history file keeps; `0` turns the file off.
    pub input_history_file_limit: usize,
    /// The longest prompt, in bytes, the history file stores.
    pub input_history_entry_max_bytes: usize,
    /// Milliseconds a second press of the quit key confirms a quit after the first; `0` quits on
    /// the first press.
    pub quit_confirm_ms: u64,
    /// Milliseconds a second press of the interrupt key stops a running reply after the first; `0`
    /// stops it on the first press.
    #[serde(default = "default_cancel_confirm_ms")]
    pub cancel_confirm_ms: u64,
    /// Whether letting go of a drag selection copies it. `app.chat.copySelection` copies either way.
    pub copy_on_select: bool,
    /// Milliseconds the status row shows that a drag selection was copied.
    pub copy_notice_ms: u64,
    /// Milliseconds the status row shows a child action's line; `0` shows nothing.
    pub child_notice_ms: u64,
    /// The prompt template whose send marks the session orchestrated; the footer's `orchestrate`
    /// segment shows it.
    pub orchestrate_prompt: String,
}

/// The built-in `chat.cancelConfirmMs`, the same window as `chat.quitConfirmMs`.
const CANCEL_CONFIRM_MS: u64 = 2000;

fn default_cancel_confirm_ms() -> u64 {
    CANCEL_CONFIRM_MS
}

/// The footer's segments, from the `[chat.footer]` settings table.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatFooterSettings {
    pub segments: Vec<FooterSegment>,
    /// The footer segments the redesign look (`chat.design = redesign`) draws, in drawing order,
    /// from the same ids as `segments`. Classic ignores it.
    #[serde(default = "default_redesign_segments")]
    pub redesign_segments: Vec<FooterSegment>,
    /// Seconds the activity slot shows one running activity before it moves to the next.
    pub activity_rotate_secs: u64,
}

/// The built-in `chat.footer.redesignSegments` list: the redesign footer draws the model, the
/// profile and plan mode, the context bar and the session tokens until a settings layer sets its
/// own list.
fn default_redesign_segments() -> Vec<FooterSegment> {
    vec![
        FooterSegment::Model,
        FooterSegment::Profile,
        FooterSegment::Plan,
        FooterSegment::Context,
        FooterSegment::Tokens,
    ]
}

/// The top bar's settings, from the `[chat.topbar]` settings table.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatTopbarSettings {
    pub enabled: bool,
    pub segments: Vec<FooterSegment>,
    /// Most session tabs the `tabs` segment draws.
    pub tab_count: usize,
    /// Columns of a session tab's label drawn before it ends in an ellipsis.
    pub tab_label_width: usize,
    pub tab_scope: TabScope,
}

/// The input box's top-border segments, from the `[chat.inputBorder]` settings table.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatInputBorderSettings {
    pub left: Vec<FooterSegment>,
    pub right: Vec<FooterSegment>,
}

/// Which sessions the `tabs` segment lists: every session, or only the chat's project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TabScope {
    All,
    Project,
}

/// The clock for chat timestamps: the machine's local time, or UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimestampZone {
    Local,
    Utc,
}

/// The screen the chat takes: the terminal's alternate screen buffer, or the main screen, whose
/// transcript stays in the terminal's scrollback. pi's `tuiMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TuiMode {
    Fullscreen,
    Regular,
}

impl TuiMode {
    /// The mode a `chat.tuiMode` name or a `--tui-mode` value names, `None` for any other word.
    pub fn from_name(name: &str) -> Option<TuiMode> {
        match name {
            "fullscreen" => Some(TuiMode::Fullscreen),
            "regular" => Some(TuiMode::Regular),
            _ => None,
        }
    }
}

/// What `/settings` opens on: the fifteen settings most people change, with a tab for the rest, or
/// every setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingsView {
    Basic,
    Advanced,
}

/// Where the chat's turns run: in the daemon, or in the chat process on its own session file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Placement { Daemon, Outside }

impl Placement {
    pub fn as_str(self) -> &'static str {
        match self { Placement::Daemon => "daemon", Placement::Outside => "outside" }
    }
}

/// What the send key does while a reply runs: queue a follow-up, taken when the model would stop,
/// or queue a steering message, taken before its next call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BusyEnter {
    FollowUp,
    Steer,
    /// The steer key: cancels or backgrounds the running tool calls, so the message reaches the model
    /// at once. Not a `chat.busyEnter` value, so it is never read from settings.
    #[serde(skip)]
    Force,
}

/// When a queued steering message interrupts tool execution: `immediate` tells a running call
/// about it, so a foreground shell backgrounds itself and the message reaches the model now;
/// `wait` lets a call with a side effect finish first. A pure wait (`jobs` wait, `wait`, `task` wait, `hub`
/// wait) is cut short either way. the reference harness `packages/coding-agent/src/modes/settings.ts:776-784`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InterruptMode {
    Immediate,
    Wait,
}

impl From<InterruptMode> for frank_tool_trait::types::InterruptMode {
    fn from(mode: InterruptMode) -> Self {
        match mode {
            InterruptMode::Immediate => Self::Immediate,
            InterruptMode::Wait => Self::Wait,
        }
    }
}

/// Whether link text is written as an OSC 8 hyperlink: always, never, or when the terminal is one
/// known to draw them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Hyperlinks {
    Auto,
    On,
    Off,
}

impl Hyperlinks {
    pub fn name(self) -> &'static str {
        match self {
            Hyperlinks::Auto => "auto",
            Hyperlinks::On => "on",
            Hyperlinks::Off => "off",
        }
    }
}

/// When the chat sends a terminal notification: only while the terminal reports that it lost the
/// focus, never, or also when the terminal never reported its focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Notice {
    On,
    Off,
    Always,
}

impl Notice {
    pub fn name(self) -> &'static str {
        match self {
            Notice::On => "on",
            Notice::Off => "off",
            Notice::Always => "always",
        }
    }
}

/// One footer segment id: the spinner, elapsed time, model, plan mode, context bar, cost, time to
/// first token, prefill rate, decode rate, total rate, or the git branch and changed-file counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FooterSegment {
    Spinner,
    /// Drawn while the chat has lost its daemon: reconnecting or down.
    Daemon,
    Elapsed,
    Model,
    /// The profile the session runs.
    Profile,
    /// The open child session's marker.
    Child,
    /// The vim mode and half-typed command, while `tui.vimMode` is on.
    Vim,
    /// Drawn while plan mode is on, and nothing otherwise.
    Plan,
    /// Drawn while a `/loop` is active.
    Loop,
    /// Drawn while a goal is on the session.
    Goal,
    /// The background work running right now: update installs, landings, build slots and this
    /// chat's own background jobs, each with the spinner and its elapsed time.
    Activity,
    Context,
    Cost,
    Ttft,
    /// Input tokens per second over the window TTFT measures.
    PrefillRate,
    DecodeRate,
    TotalRate,
    Git,
    /// The session's name or id.
    Session,
    /// The session's token total with the cache percent.
    Tokens,
    /// The session's token usage.
    Usage,
    /// The lanes running now.
    Lanes,
    /// The landing in progress.
    Landing,
    /// The build slots running now.
    Build,
    /// The clock.
    Clock,
    /// The level the root delegates at, and the layer that set it.
    Delegation,
    /// Whether the orchestrate prompt was sent in this session.
    Orchestrate,
    /// The lane pool: lanes running, lanes waiting and the refill verdict.
    Pool,
    /// The session tabs: one per busy or unread session, and the current one.
    Tabs,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "chat.timestampZone",
        category: Category::Chat,
        ty: SettingTy::Enum(&["local", "utc"]),
        default: "local",
        doc: "The clock the chat's timestamps are drawn in: `local` for the machine's local time, or `utc`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.tuiMode",
        category: Category::Chat,
        ty: SettingTy::Enum(&["fullscreen", "regular"]),
        default: "fullscreen",
        doc: "How the chat takes the screen: `fullscreen` runs in the terminal's alternate screen buffer and its quit restores the view the chat covered, `regular` draws on the main screen so the transcript stays in the terminal's own scrollback. pi's `tuiMode`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.placement",
        category: Category::Chat,
        ty: SettingTy::Enum(&["daemon", "outside"]),
        default: "daemon",
        doc: "`daemon` (default) runs the chat's turns in the daemon; `outside` runs them in the chat process on its own session file, so a killed, stopped or reloading daemon does not stop a turn. Lane tools, `task`, the hub and the panel still use the daemon. `outside` does not yet deliver lane results or hub messages to the chat, nor resume by id (`-c`, `--fork`, `--session-id`); use `--session PATH` or start a new chat.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.hyperlinks",
        category: Category::Chat,
        ty: SettingTy::Enum(&["auto", "on", "off"]),
        default: "auto",
        doc: "Whether markdown links are OSC 8 hyperlinks. `on` makes the link text clickable and drops the ` (url)` that follows it, `off` keeps the visible URL and writes no escape, `auto` is `on` for terminals known to draw OSC 8 (kitty, ghostty, wezterm, iTerm2, Warp, Windows Terminal, VS Code, Alacritty, and tmux when its client lists `hyperlinks`) and `off` for the rest. pi's `hyperlinks` capability.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.footer.segments",
        category: Category::Chat,
        ty: SettingTy::List("str"),
        default: r#"["child", "daemon", "activity", "vim", "profile", "plan", "delegation", "orchestrate", "loop", "goal", "cost"]"#,
        doc: "The footer segments that draw, in drawing order: `child`, `spinner`, `daemon`, `activity`, `elapsed`, `model`, `vim`, `profile`, `plan`, `loop`, `goal`, `context`, `cost`, `ttft`, `prefillRate`, `decodeRate`, `totalRate` and `git`, the ids `delegation`, `orchestrate` and `pool`, and the ids `session`, `tokens`, `usage`, `lanes`, `landing`, `build` and `clock`. An empty list draws no footer row. `daemon` draws `daemon reconnecting` while the chat is looking for its daemon and `daemon down` when none answered, and nothing while the daemon is attached. `activity` draws the background work running right now, one at a time with the spinner, its elapsed seconds and its place as `n/m`, moving on every `chat.footer.activityRotateSecs` seconds: `updating` while a `frank update` builds or installs, `landing` while a landing holds its lock or its build slot, `build` while build slots run, with the count and the number on the build machine, and `jobs` for this chat's own background jobs. It draws nothing when none of that runs. `vim` draws the vim mode and a half-typed command, such as `NORMAL 2d`, while `tui.vimMode` is on and nothing otherwise. It follows the model by default, so a short row cuts the model to keep the mode and the mode stays visible when the input box scrolls. `profile` draws the profile the session runs, such as `profile local`, and nothing until the chat has learned it. `plan` draws while plan mode is on and nothing otherwise. `loop` draws the `/loop` status while a loop is active and nothing otherwise; a list that leaves it out hides the status. `goal` draws the goal's round and phase while a goal is on the session, and nothing otherwise. `git` shows the branch and the staged, unstaged and untracked counts of the working directory, and draws nothing outside a git checkout. An id that is not one of them fails the settings load. The footer's colours, glyphs and label templates are theme keys.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.footer.redesignSegments",
        category: Category::Chat,
        ty: SettingTy::List("str"),
        default: r#"["model", "profile", "plan", "context", "tokens"]"#,
        doc: "The footer segments the redesign look (`chat.design = redesign`) draws, in drawing order, from the same ids as `chat.footer.segments`. Classic ignores it. An empty list draws no footer row.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.inputBorder.left",
        category: Category::Chat,
        ty: SettingTy::List("str"),
        default: r#"["model"]"#,
        doc: "The segments drawn in the chat input box's top border on the left, in drawing order, after the opening corner in place of the `input` title: the same ids as `chat.footer.segments`. Pieces are joined with ` · `. An empty list draws nothing on the left. An id that is not one of them fails the settings load.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.inputBorder.right",
        category: Category::Chat,
        ty: SettingTy::List("str"),
        default: r#"["context", "decodeRate"]"#,
        doc: "The segments drawn in the chat input box's top border on the right, in drawing order, before the closing corner: the same ids as `chat.footer.segments`. Pieces are joined with ` · `. An empty list draws nothing on the right. When the row is too narrow, right pieces drop first from the end, then left pieces. An id that is not one of them fails the settings load.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.topbar.enabled",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Whether the top bar draws above the transcript. `false` draws none, `true` draws the bar with the look the theme's `topbar.style` names and the `chat.topbar.segments` settings. The look is the theme key `topbar.style` (`pills`, `strip`, `bars`), selected by theme, not a setting here.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.topbar.segments",
        category: Category::Chat,
        ty: SettingTy::List("str"),
        default: r#"["session", "usage", "pool", "clock"]"#,
        doc: "The top bar's segments, in drawing order, from the same ids as `chat.footer.segments`. An empty list draws no top bar. An id that is not one of them fails the settings load.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.topbar.tabCount",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "6",
        doc: "Most session tabs the `tabs` segment draws in the top bar, when `tabs` is in `chat.topbar.segments`.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.topbar.tabLabelWidth",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "18",
        doc: "Columns of a session tab's label the top bar draws before the label ends in an ellipsis.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.topbar.tabScope",
        category: Category::Chat,
        ty: SettingTy::Enum(&["all", "project"]),
        default: "all",
        doc: "Which sessions the `tabs` segment lists: `all` lists every busy or unread session, this project's first; `project` lists only this project's sessions and the current one.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.selectMaxVisible",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "5",
        doc: "Rows the slash-command popup and the `/settings` list show at once. A value outside 3 to 20 is clamped to that range.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.pickerMaxVisible",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "10",
        doc: "Rows the `/model`, `/thinking`, `/resume`, `/fork` and `/theme` pickers show at once, clamped to 3 to 20 like `chat.selectMaxVisible`. `/settings` is not one of them.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.inputMaxHeightPercent",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "40",
        doc: "The most the input box takes of the chat's height, in percent, borders included. A longer draft scrolls inside the box and the cursor row stays visible. The box is never under 3 rows, and a value outside 10 to 100 is clamped to that range.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.fdPath",
        category: Category::Chat,
        ty: SettingTy::Str,
        default: "fd",
        doc: "The fd executable used for file completion. Empty disables it.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.fdMaxResults",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "100",
        doc: "Maximum results per fd search.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.fileCompletionMaxItems",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "20",
        doc: "Maximum file completion suggestions.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.folderMentionMaxEntries",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "200",
        doc: "The most direct entries an `@dir/` mention in a chat message lists, one per line, directories ending in `/`; a last line says how many were left out. Inside a git repository git-ignored entries are skipped. Print mode does not expand `@dir/`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.fdBaseDepth",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "1",
        doc: "Depth of the first file completion search.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.fdPollIntervalMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "5",
        doc: "Milliseconds between file search process checks.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.lightTheme",
        category: Category::Appearance,
        ty: SettingTy::Themes,
        default: "light",
        doc: "The theme `theme = \"auto\"` draws with when the terminal reports a light background.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.darkTheme",
        category: Category::Appearance,
        ty: SettingTy::Themes,
        default: "default",
        doc: "The theme `theme = \"auto\"` draws with when the terminal reports a dark background, or does not answer.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.colorQueryTimeoutMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "100",
        doc: "Milliseconds the startup OSC 11 background query waits for the terminal. A terminal that does not answer costs this wait once and then draws `chat.darkTheme`. A value above 5000 waits 5000.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.keyboardQueryTimeoutMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "250",
        doc: "Milliseconds the startup keyboard-protocol query waits for the terminal. A terminal that answers in time gets its keyboard flags; one that does not is treated as not supporting the protocol, and its flags are still pushed. A value above 5000 waits 5000.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.nativeSurface",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Whether the startup probe asks the terminal for the TSP native surface. `true` writes the TSP hello frame before the keyboard query and splits the terminal's TSP reply out of the input stream, so it never reaches the composer. When Tern answers the startup hello, the chat opens surface `s1` inline and draws the whole transcript and the composer as native parts, and the ANSI chat is not painted while that surface is open. Off by default. The surface is inline, so a fullscreen chat leaves the alternate screen when it opens.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.nativeSurfaceWidth",
        category: Category::Chat,
        ty: SettingTy::Str,
        default: "96ch",
        doc: "The most width the native surface's transcript cards and the composer take, as a Tern width: `<n>ch` is columns (default 96ch). Only read while chat.nativeSurface is on.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.programStatus",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether Frank reports its run state to the terminal with OSC 7501 (idle, working, blocked, done, error), so a terminal such as Tern shows whether it is working or waiting on you. `false` removes the report and writes nothing.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.notice",
        category: Category::Chat,
        ty: SettingTy::Enum(&["on", "off", "always"]),
        default: "on",
        doc: "Whether the chat sends a terminal notification (OSC 9) when a turn of at least `chat.noticeMinSecs` ends, or when it starts to wait for an answer or an approval. `on` sends it only while the terminal reports that it lost the focus, `always` also when the terminal never reported its focus, `off` never. None is sent while the terminal has the focus. Inside tmux it needs `focus-events on` and `allow-passthrough`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.noticeMinSecs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "30",
        doc: "Least seconds a turn must have run for its end to send the `chat.notice` notification. `0` sends one for every turn. A question or an approval sends one whatever the time.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.noticeBell",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Whether a `chat.notice` notification also rings the terminal bell.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.noticeMaxCols",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "120",
        doc: "Most columns of the reply or question a `chat.notice` notification shows after the chat title. `0` shows the title alone.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.startupWordmark",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "true",
        doc: "The FRANK block wordmark as the first rows of an empty chat's transcript at start. A user message, a reply or a resumed session's rows end it for that session; notices do not. A new empty session (/new, or a session switch that starts empty) brings it back. false hides it.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.resumedChangelog",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the chat prints the new build's changelog after the resumed notice when a refresh resumes the chat on a new build. `true` prints the newest `## ` section of the changelog, the same text `/changelog` prints; `false` prints only the resumed notice.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.hangupSecs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "2",
        doc: "Seconds the chat's shutdown gets once its terminal has hung up: the session close and the MCP servers are given this long, then the process restores the terminal and exits so a dead pane leaves no frank behind. `0` exits at once. A normal quit and a live terminal wait as long as the close takes. A SIGHUP to an attached chat exits within about 0.2 s whatever the bound.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.exitSenderArgvMaxChars",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "200",
        doc: "Characters of the sending process's command line the exit reason names, as in `… pid M: exiting: signal SIGTERM from pid N (command)`. The command is cut to this length. `0` names the pid and drops the command. macOS and Linux read the command line (Linux from `/proc/<pid>/cmdline`). Elsewhere the sender is not read and the exit line stays `signal SIGTERM`. A signal pending across a stop arrives with no sender pid.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.copyCommand",
        category: Category::Chat,
        ty: SettingTy::Str,
        default: "pbcopy",
        doc: "The command `/copy` and a drag selection in the transcript run, with the last assistant reply or the selected text on its stdin. It splits on spaces into a program and its arguments, with no shell, so `xclip -selection clipboard` works. A command that fails or runs past 5 seconds reports an error in the chat.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.newTabCommand",
        category: Category::Chat,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "The program `/tab` and the session picker's `app.session.newTab` key (`ctrl+n`) start to open a session in a new terminal tab. It is an argument list run with no shell: `{cwd}` in an argument becomes the chat's folder and `{session}` the session id. A program that cannot start is reported in the chat. Empty opens nothing: `/tab` then names the command to type by hand, `frank --session <id>`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.externalEditor",
        category: Category::Chat,
        ty: SettingTy::Str,
        default: "",
        doc: "The editor command the chat input's external-editor key (`app.chat.editor`, `ctrl+g`) and a lone-`$` line run on the input draft. It splits on spaces into a program and its arguments, with no shell, so `code --wait` works. Empty means `$EDITOR`, then `$VISUAL`, then `vi`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.copyOnSelect",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Copy a drag selection through `chat.copyCommand` the moment the left button comes up. `false` leaves the selection painted and copies nothing until `app.chat.copySelection` (`alt+c` by default) is pressed, so a drag no longer overwrites the clipboard.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.copyNoticeMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Milliseconds the status row shows `copySelectionDoneNotice` after a drag selection is copied. The notice is not a transcript row. `0` shows nothing. A failed copy still reports an error row in the chat.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.orchestratePrompt",
        category: Category::Chat,
        ty: SettingTy::Str,
        default: "orchestrate",
        doc: "The prompt template whose send marks the session orchestrated. A send whose text is `/<this>` alone, or `/<this>` followed by whitespace, sets the footer's `orchestrate` segment to `orchestrate on`, unless its argument is exactly `off`, which sets `orchestrate off`. Sends of any other text leave it as it was. Each such send is saved in the session as an `orchestrate` entry, so a restarted or resumed chat reads the newest one back; a session with none reads `orchestrate off`.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "chat.childNoticeMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Milliseconds the status row shows the line for a child action. `0` shows nothing.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.footer.activityRotateSecs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "5",
        doc: "Seconds the footer's `activity` segment shows one running background activity before it moves to the next. The segment is one fixed-width slot, so moving on never shifts the footer. `0` holds the first activity.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.gitRefreshMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "30000",
        doc: "Milliseconds between full git status reads for the `git` segment (the slow path, which catches working-tree edits). The segment also rereads at once when `.git/index` or HEAD changes, checked once a second, so a stage, commit or checkout shows within about a second. The default is 30 s, not 2 s, because each read spawns git. The watch starts when `chat.footer.segments` names `git`, or when `chat.topbar.enabled` is on and `chat.topbar.segments` names it. A value of 0 counts as 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.usageRefreshSecs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "60",
        doc: "Seconds between re-reads of the quota windows the footer and the top bar show. The provider still polls every `accounts.usagePollSecs`; the footer's re-read lags by at most this many seconds, so the default 60 trades a minute of staleness for idle CPU.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.sidebarMinCols",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "120",
        doc: "Least screen width in columns at which the redesign (`chat.design = redesign`) draws its sidebar column right of the chat; a narrower screen or a docked side panel draws no column.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.sidebarCols",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "38",
        doc: "Width in columns of the redesign's sidebar column, divider included.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.hideThinkingBlock",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Draw thinking blocks in the chat transcript. `false` shows them, `true` hides them; the `app.thinking.toggle` key (`ctrl+t`) flips it and writes this key. pi's key of the same name.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.expandThinking",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Expand thinking blocks in the chat transcript when `true`, so they show in full at launch. The `app.thinking.expand` key (`alt+x`) flips the live view; it does not write this key.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.pastedImages",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "true",
        doc: "When `true` a pasted image draws in the transcript as a thumbnail or a dimension block; when `false` the transcript keeps only the `[Image #N]` marker.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.pastedImageMaxCols",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "40",
        doc: "Most columns a pasted image's thumbnail takes in the chat transcript. The thumbnail shrinks to fit this and `chat.pastedImageMaxRows`, keeping its aspect ratio.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.pastedImageMaxRows",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "8",
        doc: "Most text rows a pasted image's thumbnail takes in the chat transcript. Each row holds two pixels of the thumbnail, so the thumbnail is at most twice this many pixels tall.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.requireEvidence",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "false",
        doc: "When `true`, a run whose final reply names a source file (a token ending in .rs, .ts, .tsx, .js, .py, .go, .toml or .sh) with no tool call in the run and no `file:line` citation gets a `custom` `evidence` entry in the transcript and a warning on stderr that names the files (print, chat and goal runs; a daemon lane keeps the entry only). It reads the reply text only and blocks nothing.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "chat.skillCards",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Draw a skill read as a Skill card in the chat transcript: a model's read of a skill reference of the form skill: then the name shows a card titled Skill with the skill's name, not a Read card. false keeps the Read card; true shows the Skill card.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.diagrams",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Draw a fenced `mermaid` block in an assistant reply as a diagram, with the text mermaid painter. `false` keeps the fence as a code block; `true` draws the diagram.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.showDecisions",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Draw a decision line in the chat's Rules card for every decision-model call and every regex or code decision: `decision <question>: <answer> p=<probability> <model> <latency>ms $<cost> -> <effect>`, or `code <rule>: <what it did>`. `false` draws the rule fires only. `frank decide list` prints the recorded calls afterward whatever this is.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.settingsSectionHeaders",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Draw a header row above each section's keys in `/settings`, with `top level` for keys that have no section. `false` lists the keys with no headers; `true` shows the headers. A filter typed in `/settings` hides them either way.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.settingsView",
        category: Category::Chat,
        ty: SettingTy::Enum(&["basic", "advanced"]),
        default: "basic",
        doc: "What `/settings` opens on. `basic` opens it on the fifteen settings most people change, with a tab for the rest; `advanced` opens it on every setting.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.transcriptKeepRows",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "512",
        doc: "Rows on each side of the visible window that keep their built transcript plan and rows; farther entries drop them and rebuild on return. `0` keeps every entry's plan once built.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.busyEnter",
        category: Category::Chat,
        ty: SettingTy::Enum(&["followUp", "steer"]),
        default: "steer",
        doc: "What the send key (`app.chat.send`, `enter` by default) queues while a reply runs. `followUp` queues the input as a follow-up, taken when the model would stop; the promote key (`app.message.promote`, `enter` on an empty input by default) then turns the newest follow-up into a steering message. `steer` queues the input as a steering message, taken before the model's next call. `app.message.followUp` and `app.message.steer` queue either kind whatever this says.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.interruptMode",
        category: Category::Chat,
        ty: SettingTy::Enum(&["immediate", "wait"]),
        default: "immediate",
        doc: "When a message queued while a tool runs reaches the model. `immediate` tells the running call at once: a pure wait is cut short, and a foreground shell backgrounds itself so the command keeps running as a job and the message reaches the model now. `wait` lets a call with a side effect finish first; a pure wait (`jobs` wait, `wait`, `task` wait, `hub` wait) is still cut short, since it has nothing to finish. A background job is never cancelled by an interrupt. the reference harness's `interruptMode` (`packages/coding-agent/src/modes/settings.ts:776-784`).",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.keyHints",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Draw the idle hint row above the input that names the keys for scrolling, prompt history, the side panel and expanding tool output (`PageUp/PageDown scroll · ctrl+r history · …`). The keys are read from the keybindings, so a rebound key shows its binding and an unbound one drops its hint. The wording is the theme's `keyHints` and `keyHintSeparator`. `false` draws no row.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.stallMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "100",
        doc: "Milliseconds a chat loop turn's slowest phase (input, daemon event handling, layout or paint) may take before the chat appends one `stall` line to the chat process log (`daemon.chatLogFile`). The line names that phase, the event kind, the phase time, the lane count and the daemon RPC wait. A turn at or under this writes nothing. `0` logs every turn whose slowest phase is over 0 ms.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.layoutLogPerMinute",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "30",
        doc: "Most `hud geometry` and `terminal size` lines the chat appends to the chat process log (`daemon.chatLogFile`) per minute. The HUD line says where the float card drew, the terminal size and the cell width in pixels, and it is written on a change, at most once a second, and an overflow change counts as a change. `0` writes neither.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.redrawFps",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "30",
        doc: "Most frames per second the chat draws while a reply runs. A streamed delta, a spinner tick or a key only marks the screen changed, and the next frame tick draws it, so a fast stream costs at most this many frames. An idle chat's live effect (a pending tool card's `fx.toolRunning` loop, the ask preview's loop) draws no faster either: its next frame waits one period from its last drawn frame. A wheel turn, or a key or click that changes the side panel's shown tab, does not wait for the frame tick: it moves the view and draws on the event, so scrolling and side panel tab changes are not paced by this key. `0` counts as 1. The default 30 halves the chat's streaming CPU against the reference's 60 fps and still reveals a few rows per frame.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.restartPollMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "250",
        doc: "Milliseconds between a pending `/restart`'s looks at the running jobs. `0` counts as 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.lookPollMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Milliseconds between an idle chat's stats of the settings and theme files its look is read from, so a theme edit repaints promptly. `0` counts as 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.lookPokeTimeoutMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "500",
        doc: "Milliseconds a `frank studio` write waits for the daemon's look-reload reply before it gives up and leaves the chat to its `chat.lookPollMs` poll. `0` counts as 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.hubPollMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Milliseconds between an idle chat's looks for agent mail the root has not shown yet. `0` counts as 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.staticTickMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Milliseconds between the clock ticks of a chat with `panel.motion` off, which move the elapsed counter, the retry countdown and the closed-ask check. `0` counts as 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.taskTailMaxBytes",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "65536",
        doc: "Size cap in bytes of what the chat reads from a running child's session file per frame tick to draw the child's live lines under its task card. A longer backlog is skipped to its last bytes; `0` draws no live lines.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.taskTailPollMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "100",
        doc: "Least milliseconds between two reads of a running `task` child's session file for the card's live lines. The read keeps the file open and reads only what was added. A value of 0 counts as 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.pinTaskCard",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Pin the card of a `task` call with a running child in a strip above the input. `false` pins none, and task cards stay in the transcript.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.agentMessages",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Show each message this chat's own lanes send each other as one dim line in the transcript. The lines are never saved and never reach the model. `false` shows none; mail to the root keeps its own rows either way.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.smoothStreaming",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Reveal a streamed reply at a paced rate. `true` buffers the reply and thinking text and shows it a few characters per frame, faster while more is buffered, so a provider's bursts appear as a steady flow; a later event such as a tool card waits until the text before it is shown. `false` shows each delta as it arrives, still drawn on the frame tick.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.revealBaseCps",
        category: Category::Chat,
        ty: SettingTy::Float,
        default: "180",
        doc: "Characters per second the paced reveal shows when almost nothing is buffered, so the tail of a burst drains at this rate. Read while `chat.smoothStreaming` is on. the reference's `BASE_REVEAL_CPS`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.revealBacklogGain",
        category: Category::Chat,
        ty: SettingTy::Float,
        default: "3",
        doc: "Characters per second the paced reveal adds for each buffered character, so it keeps up with a fast model: at a steady incoming rate R the buffer settles near (R - `chat.revealBaseCps`) / this gain. the reference's `REVEAL_BACKLOG_GAIN`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.revealMaxCps",
        category: Category::Chat,
        ty: SettingTy::Float,
        default: "960",
        doc: "Characters per second the paced reveal never goes past, whatever the buffer holds, so a reply that arrives in one burst still scrolls in over a few seconds instead of as a wall of text. the reference's `MAX_REVEAL_CPS`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.revealMaxStepMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "50",
        doc: "Milliseconds of elapsed time one paced-reveal step may credit, so an idle gap cannot dump the next burst at once. `0` is no cap. Read while `chat.smoothStreaming` is on. the reference's `MAX_REVEAL_STEP`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.loopMinIntervalSecs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "10",
        doc: "Shortest interval `/loop <interval> <prompt>` accepts, in seconds. A shorter interval is refused with a message naming this bound. `0` counts as 1, and a value above `chat.loopMaxIntervalSecs` counts as that key's value.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.loopMaxIntervalSecs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "86400",
        doc: "Longest interval `/loop <interval> <prompt>` accepts, in seconds. A longer interval is refused with a message naming this bound. `0` counts as 1. The default is one day.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.loopMaxRuns",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "100",
        doc: "Most runs one `/loop` makes before it ends itself and says so in the chat. `0` means no cap. `/loop stop` ends a loop sooner.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.loopMaxDurationSecs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "0",
        doc: "Seconds one `/loop` stays active at most, counted from the `/loop` command, before it ends itself and says so in the chat. `0` means no cap.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.inputHistoryFileLimit",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Prompts the history file `history.jsonl` in the agent directory keeps. The chat reads the newest ones at start, so `up` and the `app.history.search` key (`ctrl+r`) reach earlier sessions' prompts, and a file with more than twice this many lines is rewritten to the newest ones. `0` turns the file off: nothing is read or written. The `inputHistoryLimit` row of app.toml's `[chat]` table still bounds how many the chat holds.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.inputHistoryEntryMaxBytes",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "10000",
        doc: "The longest prompt, in bytes, the history file stores. A longer one, such as a big paste, is sent but not kept, so it cannot bloat the file.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.cancelConfirmMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Milliseconds a second press of the interrupt key (`app.interrupt`, `escape` by default) confirms stopping a running reply, `!` command, compaction or wait. The first press shows a hint naming the key in the busy row, and a second press inside this window stops it. A press after the window, or any other key, starts over. `0` stops on the first press.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chat.quitConfirmMs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Milliseconds a second press of the quit key (`app.exit`, `ctrl+c` by default) confirms a quit. With the input empty, the first press draws a hint row naming the key, and a second press inside this window quits. A press after the window, or any other key, starts over. `0` quits on the first press. the reference harness and pi use 500 and draw no hint.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "chat.timestampZone" => zone_name(settings.get::<ChatSettings>().timestamp_zone).to_owned(),
        "chat.tuiMode" => tui_mode_name(settings.get::<ChatSettings>().tui_mode).to_owned(),
        "chat.placement" => settings.get::<ChatSettings>().placement.as_str().to_owned(),
        "chat.footer.segments" => settings
            .get::<ChatSettings>()
            .footer
            .segments
            .iter()
            .copied()
            .map(segment_name)
            .collect::<Vec<_>>()
            .join(","),
        "chat.footer.redesignSegments" => settings
            .get::<ChatSettings>()
            .footer
            .redesign_segments
            .iter()
            .copied()
            .map(segment_name)
            .collect::<Vec<_>>()
            .join(","),
        "chat.inputBorder.left" => settings
            .get::<ChatSettings>()
            .input_border
            .left
            .iter()
            .copied()
            .map(segment_name)
            .collect::<Vec<_>>()
            .join(","),
        "chat.inputBorder.right" => settings
            .get::<ChatSettings>()
            .input_border
            .right
            .iter()
            .copied()
            .map(segment_name)
            .collect::<Vec<_>>()
            .join(","),
        "chat.topbar.enabled" => settings.get::<ChatSettings>().topbar.enabled.to_string(),
        "chat.topbar.segments" => settings
            .get::<ChatSettings>()
            .topbar
            .segments
            .iter()
            .copied()
            .map(segment_name)
            .collect::<Vec<_>>()
            .join(","),
        "chat.topbar.tabCount" => settings.get::<ChatSettings>().topbar.tab_count.to_string(),
        "chat.topbar.tabLabelWidth" => settings
            .get::<ChatSettings>()
            .topbar
            .tab_label_width
            .to_string(),
        "chat.topbar.tabScope" => match settings.get::<ChatSettings>().topbar.tab_scope {
            TabScope::All => "all",
            TabScope::Project => "project",
        }
        .to_owned(),
        "chat.selectMaxVisible" => settings
            .get::<ChatSettings>()
            .select_max_visible
            .to_string(),
        "chat.pickerMaxVisible" => settings
            .get::<ChatSettings>()
            .picker_max_visible
            .to_string(),
        "chat.inputMaxHeightPercent" => settings
            .get::<ChatSettings>()
            .input_max_height_percent
            .to_string(),
        "chat.fdPath" => settings.get::<ChatSettings>().fd_path.clone(),
        "chat.fdMaxResults" => settings.get::<ChatSettings>().fd_max_results.to_string(),
        "chat.fileCompletionMaxItems" => settings
            .get::<ChatSettings>()
            .file_completion_max_items
            .to_string(),
        "chat.folderMentionMaxEntries" => settings
            .get::<ChatSettings>()
            .folder_mention_max_entries
            .to_string(),
        "chat.fdBaseDepth" => settings.get::<ChatSettings>().fd_base_depth.to_string(),
        "chat.fdPollIntervalMs" => settings
            .get::<ChatSettings>()
            .fd_poll_interval_ms
            .to_string(),
        "chat.lightTheme" => settings.get::<ChatSettings>().light_theme.clone(),
        "chat.darkTheme" => settings.get::<ChatSettings>().dark_theme.clone(),
        "chat.colorQueryTimeoutMs" => settings
            .get::<ChatSettings>()
            .color_query_timeout_ms
            .to_string(),
        "chat.keyboardQueryTimeoutMs" => settings
            .get::<ChatSettings>()
            .keyboard_query_timeout_ms
            .to_string(),
        "chat.nativeSurface" => settings.get::<ChatSettings>().native_surface.to_string(),
        "chat.nativeSurfaceWidth" => settings.get::<ChatSettings>().native_surface_width.clone(),
        "chat.programStatus" => settings.get::<ChatSettings>().program_status.to_string(),
        "chat.notice" => settings.get::<ChatSettings>().notice.name().to_owned(),
        "chat.noticeMinSecs" => settings.get::<ChatSettings>().notice_min_secs.to_string(),
        "chat.noticeBell" => settings.get::<ChatSettings>().notice_bell.to_string(),
        "chat.noticeMaxCols" => settings.get::<ChatSettings>().notice_max_cols.to_string(),
        "chat.startupWordmark" => settings.get::<ChatSettings>().startup_wordmark.to_string(),
        "chat.resumedChangelog" => settings.get::<ChatSettings>().resumed_changelog.to_string(),
        "chat.hangupSecs" => settings.get::<ChatSettings>().hangup_secs.to_string(),
        "chat.exitSenderArgvMaxChars" => settings
            .get::<ChatSettings>()
            .exit_sender_argv_max_chars
            .to_string(),
        "chat.copyCommand" => settings.get::<ChatSettings>().copy_command.clone(),
        "chat.externalEditor" => settings.get::<ChatSettings>().external_editor.clone(),
        "chat.newTabCommand" => settings.get::<ChatSettings>().new_tab_command.join(","),
        "chat.copyOnSelect" => settings.get::<ChatSettings>().copy_on_select.to_string(),
        "chat.copyNoticeMs" => settings.get::<ChatSettings>().copy_notice_ms.to_string(),
        "chat.childNoticeMs" => settings.get::<ChatSettings>().child_notice_ms.to_string(),
        "chat.hyperlinks" => settings.get::<ChatSettings>().hyperlinks.name().to_owned(),
        "chat.design" => settings.get::<ChatSettings>().design.name().to_owned(),
        "chat.sidebarMinCols" => settings.get::<ChatSettings>().sidebar_min_cols.to_string(),
        "chat.sidebarCols" => settings.get::<ChatSettings>().sidebar_cols.to_string(),
        "chat.gitRefreshMs" => settings.get::<ChatSettings>().git_refresh_ms.to_string(),
        "chat.usageRefreshSecs" => settings
            .get::<ChatSettings>()
            .usage_refresh_secs
            .to_string(),
        "chat.hideThinkingBlock" => settings
            .get::<ChatSettings>()
            .hide_thinking_block
            .to_string(),
        "chat.expandThinking" => settings.get::<ChatSettings>().expand_thinking.to_string(),
        "chat.pastedImages" => settings.get::<ChatSettings>().pasted_images.to_string(),
        "chat.pastedImageMaxCols" => settings
            .get::<ChatSettings>()
            .pasted_image_max_cols
            .to_string(),
        "chat.pastedImageMaxRows" => settings
            .get::<ChatSettings>()
            .pasted_image_max_rows
            .to_string(),
        "chat.requireEvidence" => settings.get::<ChatSettings>().require_evidence.to_string(),
        "chat.skillCards" => settings.get::<ChatSettings>().skill_cards.to_string(),
        "chat.diagrams" => settings.get::<ChatSettings>().diagrams.to_string(),
        "chat.showDecisions" => settings.get::<ChatSettings>().show_decisions.to_string(),
        "chat.settingsSectionHeaders" => settings
            .get::<ChatSettings>()
            .settings_section_headers
            .to_string(),
        "chat.settingsView" => match settings.get::<ChatSettings>().settings_view {
            SettingsView::Basic => "basic",
            SettingsView::Advanced => "advanced",
        }
        .to_owned(),
        "chat.transcriptKeepRows" => settings
            .get::<ChatSettings>()
            .transcript_keep_rows
            .to_string(),
        "chat.keyHints" => settings.get::<ChatSettings>().key_hints.to_string(),
        "chat.busyEnter" => match settings.get::<ChatSettings>().busy_enter {
            BusyEnter::FollowUp => "followUp",
            BusyEnter::Steer => "steer",
            BusyEnter::Force => "force",
        }
        .to_owned(),
        "chat.interruptMode" => match settings.get::<ChatSettings>().interrupt_mode {
            InterruptMode::Immediate => "immediate",
            InterruptMode::Wait => "wait",
        }
        .to_owned(),
        "chat.redrawFps" => settings.get::<ChatSettings>().redraw_fps.to_string(),
        "chat.restartPollMs" => settings.get::<ChatSettings>().restart_poll_ms.to_string(),
        "chat.lookPollMs" => settings.get::<ChatSettings>().look_poll_ms.to_string(),
        "chat.lookPokeTimeoutMs" => settings
            .get::<ChatSettings>()
            .look_poke_timeout_ms
            .to_string(),
        "chat.hubPollMs" => settings.get::<ChatSettings>().hub_poll_ms.to_string(),
        "chat.staticTickMs" => settings.get::<ChatSettings>().static_tick_ms.to_string(),
        "chat.stallMs" => settings.get::<ChatSettings>().stall_ms.to_string(),
        "chat.layoutLogPerMinute" => settings
            .get::<ChatSettings>()
            .layout_log_per_minute
            .to_string(),
        "chat.taskTailMaxBytes" => settings
            .get::<ChatSettings>()
            .task_tail_max_bytes
            .to_string(),
        "chat.taskTailPollMs" => settings.get::<ChatSettings>().task_tail_poll_ms.to_string(),
        "chat.pinTaskCard" => settings.get::<ChatSettings>().pin_task_card.to_string(),
        "chat.agentMessages" => settings.get::<ChatSettings>().agent_messages.to_string(),
        "chat.smoothStreaming" => settings.get::<ChatSettings>().smooth_streaming.to_string(),
        "chat.revealBaseCps" => settings.get::<ChatSettings>().reveal_base_cps.to_string(),
        "chat.revealBacklogGain" => settings
            .get::<ChatSettings>()
            .reveal_backlog_gain
            .to_string(),
        "chat.revealMaxCps" => settings.get::<ChatSettings>().reveal_max_cps.to_string(),
        "chat.revealMaxStepMs" => settings
            .get::<ChatSettings>()
            .reveal_max_step_ms
            .to_string(),
        "chat.loopMinIntervalSecs" => settings
            .get::<ChatSettings>()
            .loop_min_interval_secs
            .to_string(),
        "chat.loopMaxIntervalSecs" => settings
            .get::<ChatSettings>()
            .loop_max_interval_secs
            .to_string(),
        "chat.loopMaxRuns" => settings.get::<ChatSettings>().loop_max_runs.to_string(),
        "chat.loopMaxDurationSecs" => settings
            .get::<ChatSettings>()
            .loop_max_duration_secs
            .to_string(),
        "chat.inputHistoryFileLimit" => settings
            .get::<ChatSettings>()
            .input_history_file_limit
            .to_string(),
        "chat.inputHistoryEntryMaxBytes" => settings
            .get::<ChatSettings>()
            .input_history_entry_max_bytes
            .to_string(),
        "chat.footer.activityRotateSecs" => settings
            .get::<ChatSettings>()
            .footer
            .activity_rotate_secs
            .to_string(),
        "chat.cancelConfirmMs" => settings.get::<ChatSettings>().cancel_confirm_ms.to_string(),
        "chat.quitConfirmMs" => settings.get::<ChatSettings>().quit_confirm_ms.to_string(),
        "chat.orchestratePrompt" => settings.get::<ChatSettings>().orchestrate_prompt.clone(),
        _ => return None,
    })
}

use super::*;

impl Group for ChatSettings {
    type Doc = Settings;
    const KEY: &'static str = "chat";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# The chat theme whose look applies, and the chat's own preferences. The look values live in
# assets/themes/, and the keys the chat answers to live in assets/config/keybindings.toml.
# The clock for chat timestamps: `local` for the machine's local time, or `utc`.
timestampZone = "local"
# How the chat takes the screen: `fullscreen` runs in the terminal's alternate screen buffer, and
# `regular` draws on the main screen so the transcript stays in the terminal's own scrollback.
tuiMode = "fullscreen"
placement = "daemon" # `daemon` (the default) or `outside` in the chat process on its own session file.
# Rows the slash popup and the `/settings` list show at once. Values outside 3 to 20 are clamped.
selectMaxVisible = 5
# Rows the model, thinking, resume, fork and theme pickers show at once. Values outside 3 to 20 are clamped.
pickerMaxVisible = 10
# The most of the chat's height the input box takes, in percent. A longer draft scrolls inside it. Values outside 10 to 100 are clamped.
inputMaxHeightPercent = 40
fdPath = "fd"
fdMaxResults = 100
fileCompletionMaxItems = 20
folderMentionMaxEntries = 200
fdBaseDepth = 1
fdPollIntervalMs = 5
# The theme `theme = "auto"` draws with when the terminal reports a light background.
lightTheme = "light"
# The theme `theme = "auto"` draws with when the terminal reports a dark background, or does not answer.
darkTheme = "default"
# Milliseconds the startup OSC 11 background query waits for the terminal. A value above 5000 waits 5000.
colorQueryTimeoutMs = 100
# Milliseconds the startup keyboard-protocol query waits for the terminal. A value above 5000 waits 5000.
keyboardQueryTimeoutMs = 250
# Whether the startup probe asks the terminal for the TSP native surface. `true` writes the TSP hello frame before the keyboard query.
nativeSurface = false
# The most width the native surface's transcript cards and the composer take, as a Tern width: `<n>ch` is columns. Only read while nativeSurface is on.
nativeSurfaceWidth = "96ch"
# Whether Frank reports its run state to the terminal with OSC 7501 (idle, working, blocked, done, error), so a terminal such as Tern shows whether it is working or waiting on you. `false` removes the report and writes nothing.
programStatus = true
# When the terminal gets a notification (OSC 9) for a long turn's end or a waiting question: `on` only while it reports that it lost the focus, `always` also when it never reported its focus, `off` never.
notice = "on"
# Least seconds a turn must have run for its end to send a notification. `0` sends one for every turn.
noticeMinSecs = 30
# Whether a notification also rings the terminal bell.
noticeBell = false
# Most columns of the reply or question a notification shows after the chat title. `0` shows the title alone.
noticeMaxCols = 120
# Whether the FRANK block wordmark shows on the empty chat's top rows at start. `false` hides it.
startupWordmark = true
# Whether the chat prints the new build's changelog after the resumed notice when a refresh resumes it
# on a new build. `false` prints only the resumed notice.
resumedChangelog = true
# Seconds the chat's shutdown gets once its terminal has hung up. 0 exits at once.
hangupSecs = 2
# Characters of the sending process's command line an exit reason names. `0` drops the command.
exitSenderArgvMaxChars = 200
# The command `/copy` runs, with the last reply on its stdin. It splits on spaces into a program and its arguments, with no shell. `pbcopy` is the macOS default. Linux sets `wl-copy`, `xclip -selection clipboard` or `xsel --clipboard --input`.
copyCommand = "pbcopy"
# The editor command the chat input's external-editor key (ctrl+g) and a lone-`$` line run on the input draft. It splits on spaces into a program and its arguments, with no shell. Empty means `$EDITOR`, then `$VISUAL`, then `vi`.
externalEditor = ""
# The program `/tab` and the session picker's new-tab key (ctrl+n) start to open a session in a new terminal tab. An argument list with no shell: `{cwd}` becomes the chat's folder and `{session}` the session id. Empty opens nothing.
newTabCommand = []
# Copies a drag selection through `copyCommand` when the left button comes up. `false` leaves the
# selection painted and copies only on `app.chat.copySelection` (`alt+c`), so a drag never overwrites the clipboard.
copyOnSelect = true
# Milliseconds the status row shows that a drag selection was copied. `0` shows nothing.
copyNoticeMs = 2000
# Milliseconds the status row shows the line for a child action. `0` shows nothing.
childNoticeMs = 2000
# The prompt template whose send marks the session orchestrated.
orchestratePrompt = "orchestrate"
# Whether markdown links are OSC 8 hyperlinks: `auto` follows the terminal, `on` always, `off` never.
# A hyperlink makes the link text clickable and drops the ` (url)` that follows it.
hyperlinks = "auto"
# Which chat design draws: `classic` is the old look, `redesign` the new one.
design = "classic"
# Least screen width in columns at which the redesign draws its sidebar column right of the chat.
sidebarMinCols = 120
# Width in columns of the redesign's sidebar column, divider included.
sidebarCols = 38
# Milliseconds between checks of the git status the `git` segment shows, in the footer row or the top bar.
gitRefreshMs = 30000
# Seconds between re-reads of the quota windows the footer and the top bar show. The provider still polls every `accounts.usagePollSecs`; the footer's re-read lags by at most this many seconds, so the default 60 trades a minute of staleness for idle CPU.
usageRefreshSecs = 60
# Hides the model's thinking blocks in the chat when true. `ctrl+t` in the chat flips it.
# The flip writes the key to the global settings file; later runs start the same unless a project file sets it.
hideThinkingBlock = false
# Expands the model's thinking blocks in the chat when true. `alt+x` in the chat flips the live view; it does not write this key.
expandThinking = false
# When true a pasted image draws in the transcript as a thumbnail or a dimension block; when false the transcript keeps only the `[Image #N]` marker.
pastedImages = true
# Most columns a pasted image's thumbnail takes in the chat transcript.
pastedImageMaxCols = 40
# Most text rows a pasted image's thumbnail takes in the chat transcript; each row holds two pixels.
pastedImageMaxRows = 8
# Flags a run whose final reply names a source file with no tool call and no file:line citation. It warns and writes an `evidence` entry; it blocks nothing.
requireEvidence = false
# Draws a model's read of a skill (skill://name) as a Skill card in the transcript. Off keeps the Read card.
skillCards = false
# Draws a fenced mermaid block in an assistant reply as a diagram. Off keeps the fence as a code block.
diagrams = false
# Draws a decision line in the Rules card for each decision-model call and each regex or code check.
showDecisions = true
# Draws a header row above each section's keys in `/settings`, with `top level` for keys that have no section. Off lists the keys with no headers.
settingsSectionHeaders = false
# What `/settings` opens on: `basic` (the fifteen settings most people change, with a tab for the rest) or `advanced` (every setting).
settingsView = "basic"
# Rows the chat transcript keeps.
transcriptKeepRows = 512
# Draws the idle hint row above the input naming the scroll, history, panel and expand keys.
keyHints = true
# What the send key queues while a reply runs: `followUp` (taken when the model would stop; the
# promote key then steers the newest one) or `steer` (taken before the model's next call).
busyEnter = "steer"
# Whether a steering message reaches a tool call with a side effect: `immediate` tells it at once,
# so a foreground shell backgrounds itself and the message reaches the model now; `wait` lets that
# call finish first. A pure wait is cut short either way.
interruptMode = "immediate"
# Most frames per second the chat draws. A delta, spinner tick or key marks the screen changed and
# the next frame tick draws it, except a side-panel tab change or a wheel turn draws on the event.
# 30 halves the chat's streaming CPU against the reference's 60 (measured
# 2026-10-28) and still reveals at most a few rows per frame.
redrawFps = 30
# Milliseconds between a pending `/restart`'s looks at the running jobs. `0` counts as 1.
restartPollMs = 250
# Milliseconds between an idle chat's stats of the settings and theme files its look is read from. `0` counts as 1.
lookPollMs = 2000
# Milliseconds a `frank studio` write waits for the daemon's look-reload reply before it gives up
# and leaves the chat to its `chat.lookPollMs` poll. `0` counts as 1.
lookPokeTimeoutMs = 500
# Milliseconds between an idle chat's looks for agent mail the root has not shown yet. `0` counts as 1.
hubPollMs = 2000
# Milliseconds between the clock ticks of a chat with `panel.motion` off. `0` counts as 1.
staticTickMs = 1000
# Milliseconds a loop turn's slowest phase may take before one stall line is appended to the chat
# process log. A turn at or under this writes nothing.
stallMs = 100
# Most `hud geometry` and `terminal size` lines appended to the chat process log per minute. `0`
# writes neither.
layoutLogPerMinute = 30
# Size cap in bytes of what the chat reads from a running child's session file per frame tick to draw
# the child's live lines under its task card. A longer backlog is skipped to its last bytes; `0` draws none.
taskTailMaxBytes = 65536
# Least milliseconds between two reads of a running task child's session file for the card's live lines.
taskTailPollMs = 100
# Pin the card of a task call with a running child above the input (true) or leave it in the transcript (false).
pinTaskCard = true
# Show each message this chat's own lanes send each other as one dim line in the transcript (true) or show none (false).
agentMessages = true
# Reveal a streamed reply at a paced rate (true) or as each delta arrives (false).
smoothStreaming = true
# The paced reveal: base characters per second, characters per second added per buffered
# character, and the ceiling. The reference's BASE_REVEAL_CPS, REVEAL_BACKLOG_GAIN and MAX_REVEAL_CPS
# (the reference harness's stream_buffer.rs@2a9e7f6).
revealBaseCps = 180.0
revealBacklogGain = 3.0
revealMaxCps = 960.0
# Milliseconds of elapsed time one paced-reveal step may credit, so an idle gap cannot dump the next
# burst at once. The reference's MAX_REVEAL_STEP.
revealMaxStepMs = 50
# `/loop <interval> <prompt>` bounds, in seconds. The interval must fall between the first two. The
# run and duration caps end a loop on their own; 0 means no cap. Frank's own values.
loopMinIntervalSecs = 10
loopMaxIntervalSecs = 86400
loopMaxRuns = 100
loopMaxDurationSecs = 0
# The prompt history file `history.jsonl` in the agent directory: how many prompts it keeps (0 turns
# it off) and the longest prompt, in bytes, it stores.
inputHistoryFileLimit = 1000
inputHistoryEntryMaxBytes = 10000
# Milliseconds a second press of the quit key confirms a quit. `0` quits on the first press.
quitConfirmMs = 2000

[footer]
# The footer segments that draw, in drawing order. An id that is not a segment fails the load.
segments = ["child", "daemon", "activity", "vim", "profile", "plan", "delegation", "orchestrate", "loop", "goal", "cost"]
# Seconds the footer's activity slot shows one running activity before it moves on.
activityRotateSecs = 5

[inputBorder]
# The input box's top-border segments on the left, in drawing order. An id that is not a segment fails the load.
left = ["model"]
# The input box's top-border segments on the right, in drawing order. An id that is not a segment fails the load.
right = ["context", "decodeRate"]

[topbar]
# Whether the top bar draws above the transcript.
enabled = false
# The top bar's segments, in drawing order. An id that is not a segment fails the load.
segments = ["session", "usage", "pool", "clock"]
# Most session tabs the `tabs` segment draws.
tabCount = 6
# Columns of a session tab's label drawn before it ends in an ellipsis.
tabLabelWidth = 18
# Which sessions the `tabs` segment lists: `all` or `project`.
tabScope = "all"
"#;
}

use super::*;

/// The inbox of a lane's open questions: how long an item waits for an answer, how long a settled
/// one stays listed, whether the chat shows the digest card on open, and the program that opens an
/// attachment.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InboxSettings {
    pub default_decide_by_secs: u64,
    pub keep_answered_days: u64,
    pub digest_on_open: bool,
    pub digest_max_lines: u64,
    pub replies_keep: u64,
    pub open_command: String,
    pub remind_notify_command: String,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "inbox.defaultDecideBySecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "86400",
        doc: "Seconds an inbox item waits for an answer when its poster names no deadline (`frank inbox add --decide-by`, an `ask` question folded in). At the deadline an open item becomes Defaulted and takes its default option; the lane that posted it has already carried on with that default. At least 1.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "inbox.keepAnsweredDays",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "7",
        doc: "Days an item that is no longer open (answered, defaulted or dismissed) stays listed by `frank inbox list --all` before the daemon deletes it.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "inbox.digestOnOpen",
        category: Category::Daemon,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the chat draws the digest once on open: one transcript notice listing the landings and the lanes that settled since the chat last opened (`data/chat-last-open`), newest first, capped by `inbox.digestMaxLines`. `landed <unit> <sha8>` for a landing, `failed <lane> <seat> <label>` for a failed lane and `READY <lane> <seat> <label>` for a completed one. False draws nothing. Default true.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "inbox.digestMaxLines",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "5",
        doc: "Most lines the chat-open digest draws, the newest first (`inbox.digestOnOpen`). Default 5. At least 1.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "inbox.repliesKeep",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "50",
        doc: "Most root-chat replies the Inbox tab's Replies folder lists, the newest first. Default 50. 0 lists none.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "inbox.remindNotifyCommand",
        category: Category::Daemon,
        ty: SettingTy::Str,
        default: "osascript -e 'display notification (system attribute \"FRANK_NOTIFY_TEXT\") with title \"frank remind\"'",
        doc: "Command the daemon runs when a `frank remind` timer ends, with the reminder text on its stdin and in `FRANK_NOTIFY_TEXT`, under `sh -c`. The default posts a macOS notification. Killed after `daemon.notifyTimeoutSecs`. Empty means no notification; the reminder still reaches `frank inbox list`.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "inbox.openCommand",
        category: Category::Daemon,
        ty: SettingTy::Str,
        default: "",
        doc: "Program `frank inbox open` runs with the attachment path as its only argument. Empty means the program named by `share.openCommand`.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "inbox.defaultDecideBySecs" => settings
            .get::<InboxSettings>()
            .default_decide_by_secs
            .to_string(),
        "inbox.keepAnsweredDays" => settings
            .get::<InboxSettings>()
            .keep_answered_days
            .to_string(),
        "inbox.digestOnOpen" => settings.get::<InboxSettings>().digest_on_open.to_string(),
        "inbox.digestMaxLines" => settings.get::<InboxSettings>().digest_max_lines.to_string(),
        "inbox.repliesKeep" => settings.get::<InboxSettings>().replies_keep.to_string(),
        "inbox.openCommand" => settings.get::<InboxSettings>().open_command.clone(),
        "inbox.remindNotifyCommand" => settings
            .get::<InboxSettings>()
            .remind_notify_command
            .clone(),
        _ => return None,
    })
}

pub fn check(settings: &Settings) -> Result<()> {
    ensure!(
        settings
            .get::<InboxSettings>()
            .default_decide_by_secs
            >= 1,
        "inbox.defaultDecideBySecs must be at least 1, got 0"
    );
    Ok(())
}

impl Group for InboxSettings {
    type Doc = Settings;
    const KEY: &'static str = "inbox";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Seconds an inbox item waits for an answer when its poster names no deadline; at least 1.
defaultDecideBySecs = 86400
# Days a non-open inbox item stays listed before the daemon deletes it.
keepAnsweredDays = 7
# Whether the chat draws the digest of landings and settled lanes once on open.
digestOnOpen = true
# Most lines the chat-open digest draws, newest first; at least 1.
digestMaxLines = 5
# Most root-chat replies the Inbox tab's Replies folder lists, newest first; 0 lists none.
repliesKeep = 50
# The program `frank inbox open` runs with the attachment path; empty means share.openCommand.
openCommand = ""
# The command run when a `frank remind` timer ends, with the text in FRANK_NOTIFY_TEXT; empty is off.
remindNotifyCommand = "osascript -e 'display notification (system attribute \"FRANK_NOTIFY_TEXT\") with title \"frank remind\"'"
"#;
}

use super::*;
use frank_chan_types::AccountSettings;

/// The `[chan]` table: where channel stores live, and one `[chan.accounts.<id>]` row per account.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChanSettings {
    pub dir: String,
    pub cwd: String,
    pub accounts: BTreeMap<String, AccountSettings>,
    /// Seconds for Telegram getMe, sendMessage, editMessageText and sendChatAction when the account
    /// file omits `requestTimeoutSecs`.
    #[serde(default = "default_telegram_http_timeout_secs")]
    pub telegram_http_timeout_secs: u64,
}

fn default_telegram_http_timeout_secs() -> u64 {
    30
}

/// The keys one `[chan.accounts.<id>]` row holds, for [`super::NAMED_ROWS`]: a row key outside
/// this list is dropped with a warning, like the other tables whose rows the user names.
pub const ACCOUNT_FIELDS: &[&str] = &[
    "channel",
    "credential",
    "dmPolicy",
    "groupPolicy",
    "allowFrom",
    "requireMention",
    "ratePerMin",
    "turnTimeoutSecs",
    "pairingReplyIntervalSecs",
    "pairingReplyCount",
    "credentialTimeoutSecs",
    "rateWindowSecs",
    "maxThreads",
    "maxLineBytes",
    "maxResponseBytes",
    "replyMaxResends",
    "replyMaxAgeSecs",
];

/// Every account row must pass `into_account`, so a bad row fails settings load.
pub fn check(c: &ChanSettings) -> anyhow::Result<()> {
    for (id, account) in &c.accounts {
        account.clone().into_account(id)?;
    }
    Ok(())
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "chan.dir",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "channels",
        doc: "Directory under the agent directory holding each channel account's allowlist, pairing requests, thread map and kept replies files.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chan.cwd",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "",
        doc: "The working directory the channel's sessions open in; empty means the agent directory.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chan.accounts",
        category: Category::Lanes,
        ty: SettingTy::Table("account"),
        default: "{}",
        doc: "Named channel accounts. Each `[chan.accounts.<id>]` row takes `channel`, `credential`, `dmPolicy`, `groupPolicy`, `allowFrom`, `requireMention`, `ratePerMin`, `turnTimeoutSecs`, `pairingReplyIntervalSecs`, `pairingReplyCount`, `credentialTimeoutSecs`, `rateWindowSecs`, `maxThreads`, `maxLineBytes`, `maxResponseBytes`, `replyMaxResends` and `replyMaxAgeSecs`. A credential is an argv whose stdout is the token, so the token never sits in settings or the environment. `dmPolicy = \"open\"` needs `\"*\"` in `allowFrom`; a row that breaks this fails settings load. `pairingReplyIntervalSecs` (default 60) and `pairingReplyCount` (default 1) cap pairing replies per account and sender; 0 on either lifts the cap. `replyMaxResends` (default 5) and `replyMaxAgeSecs` (default 86400) bound how often and how long an undelivered reply is kept for a resend at the next start; past either it is dropped and logged.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "chan.telegramHttpTimeoutSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "30",
        doc: "Seconds for Telegram getMe, sendMessage, editMessageText and sendChatAction when the account file omits requestTimeoutSecs. 0 counts as 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "chan.dir" => settings.get::<ChanSettings>().dir.clone(),
        "chan.cwd" => settings.get::<ChanSettings>().cwd.clone(),
        "chan.accounts" => {
            let accounts = &settings.get::<ChanSettings>().accounts;
            if accounts.is_empty() {
                "{}".to_owned()
            } else {
                accounts
                    .iter()
                    .map(|(name, account)| format!("{name}={}", account.channel))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        "chan.telegramHttpTimeoutSecs" => settings
            .get::<ChanSettings>()
            .telegram_http_timeout_secs
            .to_string(),
        _ => return None,
    })
}

impl Group for ChanSettings {
    type Doc = Settings;
    const KEY: &'static str = "chan";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Channel accounts (chat bridges). `dir` is under the agent directory. Tokens are never set here:
# a `credential` argv prints the token on stdout.
dir = "channels"
cwd = ""
accounts = {}
telegramHttpTimeoutSecs = 30
# Account-row defaults (not keys of this table): pairingReplyIntervalSecs = 60, pairingReplyCount = 1.
"#;
}

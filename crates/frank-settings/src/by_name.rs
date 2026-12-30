//! Reads `Settings` from a merged table one key at a time. A derived `Deserialize` over this many
//! keys takes a 133 KB debug frame, which sits under every open; the same reason
//! the theme look is read by name. Each key still goes through the field type's own
//! `Deserialize`, inside a one-key table, so an error names its key path the way the derived reader's
//! does; the strict read (`check_file`) reports that error, where an unknown key is an error and the
//! user must be told which key.

use std::fmt;
use std::marker::PhantomData;

use serde::de::{self, DeserializeOwned, Error as _, IgnoredAny, MapAccess, Visitor};

use super::{
    Deserialize, Group, Groups, Settings,
    chat::ChatSettings,
    fx::{FxPresetsSettings, FxSettings},
    build::BuildSettings,
    capacity::CapacitySettings,
    chan::ChanSettings,
    curation::CurationSettings,
    decision::DecisionSettings,
    eval::{EvalSettings, ExtensionsSettings},
    gate::GateSettings,
    handoff::HandoffSettings,
    inbox::InboxSettings,
    factory::FactorySettings,
    acp::AcpSettings,
    addr::AddrSettings,
    ast::AstSettings,
    backup::BackupSettings,
    context_promotion::ContextPromotionSettings,
    bench::BenchSettings,
    daemon::DaemonSettings,
    goal::GoalSettings,
    hooks::HooksSettings,
    kb::KbSettings,
    plan::PlanSettings,
    prewalk::PrewalkSettings,
    program::ProgramSettings,
    orchestrate::OrchestrateSettings,
    ledger::LedgerSettings,
    replay::ReplaySettings,
    rpc::RpcSettings,
    spend::SpendSettings,
    update::UpdateSettings,
    init::InitSettings,
    magic::MagicKeywordsSettings,
    pretty::PrettySettings,
    prompt::PromptSettings,
    research::ResearchSettings,
    bash::BashSettings,
    browser::BrowserSettings,
    computer::ComputerSettings,
    devices::{DevicesSettings, MachineSettings},
    lsp::LspSettings,
    media::MediaSettings,
    web::{WebSearchSettings, WebfetchSettings},
    land::LandSettings,
    lanes::LanesSettings,
    msg::MsgSettings,
    balance::ModelServersSettings,
    remote::{MachinesSettings, RemoteSettings},
    repos::ReposSettings,
    review::ReviewSettings,
    panel::{LoginSettings, PanelSettings},
    secrets::SecretsSettings,
    session::{
        BranchSummarySettings, CompactionSettings, HistorySettings, RetrySettings, SessionSettings,
    },
    session_picker::SessionPickerSettings,
    silent::DoctorSettings,
    templates::TemplatesSettings,
    todo::TodoSettings,
    task::TaskSettings,
    tools::ToolsSettings,
    tui::TuiSettings,
    judge::JudgeSettings,
    mcp::McpSettings,
    loop_settings::LoopSettings,
    providers::{AccountsSettings, ProviderLanesSettings, ThinkingBudgets},
    tool_tuning::{BtwSettings, FindToolSettings, ReadToolSettings},
    memory::MemorySettings,
    metrics::MetricsSettings,
    sessions::SessionsSettings,
    proxy::ProxySettings,
    relay::RelaySettings,
    safety::{ApprovalsSettings, SafetySettings},
    sandbox::SandboxSettings,
    session_search::SessionSearchSettings,
    tripwire::TripwireSettings,
    feature_trial::FeatureTrialSettings,
};
use frank_config::isolation::IsolationSettings;
use frank_theme::chat_theme::theme_key;

/// One settings value, read out of a table holding only its key.
struct Entry<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Entry<T> {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct One<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for One<T> {
            type Value = Entry<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a table with one settings key")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Entry<T>, A::Error> {
                map.next_key::<IgnoredAny>()?;
                map.next_value().map(Entry)
            }
        }

        deserializer.deserialize_map(One(PhantomData))
    }
}

/// The key a settings field has in a settings file: the field name in camelCase.
fn key_of(field: &str) -> String {
    theme_key(field.trim_start_matches("r#"))
}

/// Takes the value of `field` out of the table. A key that is absent is `None`.
fn take<T: DeserializeOwned>(
    table: &mut toml::Table,
    field: &str,
) -> Result<Option<T>, toml::de::Error> {
    let key = key_of(field);
    let Some(value) = table.remove(&key) else {
        return Ok(None);
    };
    let mut one = toml::Table::new();
    one.insert(key, value);
    Entry::<T>::deserialize(toml::Value::Table(one)).map(|entry| Some(entry.0))
}

fn required<T: DeserializeOwned>(
    table: &mut toml::Table,
    field: &str,
) -> Result<T, toml::de::Error> {
    take(table, field)?
        .ok_or_else(|| toml::de::Error::custom(format!("missing field `{}`", key_of(field))))
}

fn defaulted<T: DeserializeOwned + Default>(
    table: &mut toml::Table,
    field: &str,
) -> Result<T, toml::de::Error> {
    Ok(take(table, field)?.unwrap_or_default())
}

fn optional<T: DeserializeOwned>(
    table: &mut toml::Table,
    field: &str,
) -> Result<Option<T>, toml::de::Error> {
    Ok(take::<Option<T>>(table, field)?.flatten())
}

fn unknown(key: &str, fields: &[&str]) -> toml::de::Error {
    let expected: Vec<String> = fields
        .iter()
        .map(|field| format!("`{}`", key_of(field)))
        .collect();
    toml::de::Error::custom(format!(
        "unknown field `{key}`, expected one of {}",
        expected.join(", ")
    ))
}

/// Names every scalar settings field once, by how a missing key reads: an error, the type's default,
/// or `None`; and every settings group once, by the typed store it fills. The struct literal fails to
/// compile when a field is missing from the lists.
macro_rules! settings_keys {
    (
        required: $($required:ident),+;
        defaulted: $($defaulted:ident),+;
        optional: $($optional:ident),+;
        groups: $($group:ty),+ $(;)?
    ) => {
        impl Settings {
            /// The settings a merged table holds. An unknown key is an error naming it, and so is a
            /// required key the table lacks.
            pub fn from_table(mut table: toml::Table) -> Result<Self, toml::de::Error> {
                const FIELDS: &[&str] = &[
                    $(stringify!($required),)+
                    $(stringify!($defaulted),)+
                    $(stringify!($optional),)+
                    $(<$group as Group>::KEY,)+
                ];
                if let Some(key) = table
                    .keys()
                    .find(|key| !FIELDS.iter().any(|field| key_of(field) == **key))
                {
                    return Err(unknown(key, FIELDS));
                }
                let mut groups = Groups::default();
                $(groups.put(required::<$group>(&mut table, <$group as Group>::KEY)?);)+
                Ok(Self {
                    groups,
                    $($required: required(&mut table, stringify!($required))?,)+
                    $($defaulted: defaulted(&mut table, stringify!($defaulted))?,)+
                    $($optional: optional(&mut table, stringify!($optional))?,)+
                })
            }

            /// Lays every group's built-in values under its key, so a read of the merged table
            /// starts from them.
            pub(crate) fn lay_group_defaults(table: &mut toml::Table) -> Result<(), toml::de::Error> {
                $(table.insert(<$group as Group>::KEY.to_owned(), toml::Value::Table(toml::from_str(<$group as Group>::DEFAULTS)?));)+
                Ok(())
            }
        }
    };
}

settings_keys!(
    required:
        default_project_trust,
        offline,
        default_thinking_level,
        theme,
        active_profile,
        print_profile,
        roles_dir,
        enabled_models,
        disabled_providers,
        enabled_providers,
        enabled_agents,
        default_tools,
        default_extension_tools,
        default_extension_hooks,
        default_extension_host_tools,
        skills,
        skill_description_chars,
        skill_invocation,
        prompts,
        playbooks,
        prompt_docs,
        context_max_bytes,
        context_import_max_depth,
        tool_result_context_permille,
        steering_mode,
        follow_up_mode,
        cache_message_window,
        http_idle_timeout_ms,
        first_token_timeout_ms,
        http_idle_ping_max_multiplier,
        http_stream_event_max_bytes,
        reload_binary,
        reload_binary_poll_seconds,
        shell_command_timeout_ms;
    defaulted:
        advisor,
        actions,
        model_roles,
        model_sets,
        thinking_levels,
        thinking_levels_by_role,
        aliases,
        priority,
        experiments,
        thinking_progress_updates;
    optional:
        chain,
        auth_dir,
        default_model,
        default_provider,
        session_dir,
        shell_path,
        cache_retention;
    groups:
        SessionSettings,
        RetrySettings,
        HistorySettings,
        CompactionSettings,
        BranchSummarySettings,
        InitSettings,
        HandoffSettings,
        ChatSettings,
        FxSettings,
        FxPresetsSettings,
        TuiSettings,
        PrettySettings,
        MagicKeywordsSettings,
        DoctorSettings,
        SessionPickerSettings,
        TodoSettings,
        TemplatesSettings,
        PromptSettings,
        ResearchSettings,
        BashSettings,
        BrowserSettings,
        ComputerSettings,
        MachineSettings,
        DevicesSettings,
        LspSettings,
        MediaSettings,
        WebfetchSettings,
        WebSearchSettings,
        LandSettings,
        ReposSettings,
        CapacitySettings,
        ReviewSettings,
        MsgSettings,
        InboxSettings,
        FactorySettings,
        BuildSettings,
        LanesSettings,
        AcpSettings,
        AddrSettings,
        AstSettings,
        BackupSettings,
        ContextPromotionSettings,
        BenchSettings,
        DaemonSettings,
        GoalSettings,
        HooksSettings,
        KbSettings,
        PlanSettings,
        PrewalkSettings,
        ProgramSettings,
        OrchestrateSettings,
        LedgerSettings,
        ReplaySettings,
        RpcSettings,
        SpendSettings,
        UpdateSettings,
        ExtensionsSettings,
        EvalSettings,
        ThinkingBudgets,
        LoopSettings,
        AccountsSettings,
        ProviderLanesSettings,
        ReadToolSettings,
        FindToolSettings,
        BtwSettings,
        CurationSettings,
        McpSettings,
        JudgeSettings,
        DecisionSettings,
        GateSettings,
        IsolationSettings,
        MemorySettings,
        MetricsSettings,
        SessionsSettings,
        ProxySettings,
        RelaySettings,
        ApprovalsSettings,
        SafetySettings,
        SessionSearchSettings,
        TripwireSettings,
        FeatureTrialSettings,
        PanelSettings,
        LoginSettings,
        SecretsSettings,
        SandboxSettings,
        ChanSettings,
        ToolsSettings,
        MachinesSettings,
        ModelServersSettings,
        RemoteSettings,
        TaskSettings
);

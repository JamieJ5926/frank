//! The slash-command registry: the command identities, the parse the submit path and the popup
//! share, and the two dispatches the chat calls. Each command's table rows, completions and run
//! live in its own file beside this one; the rows are listed here in table order.

use std::sync::Arc;

use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;
use anyhow::Result;
use frank_rpc::port::ModelChoice;
use frank_types::PromptTemplate;
use frank_tui::autocomplete::{ArgumentCompletions, AutocompleteItem, CommandSpec, SlashCommand};
use frank_ext_wire::ext::CommandSpec as ExtCommandSpec;
use frank_fmt::text::fill;
use ratatui::crossterm::event::Event;
use tokio::sync::mpsc;

use super::thinking::ThinkingLevels;
use super::{
    accounts, add_provider, advisor, agents, annotate, attach, branch, bug, catchup, changelog,
    child, clone, cls, commit, compact, context, copy, cost, daemon, detail, dump, export, fast,
    fork, freeze, goal, handoff, help, home, hotkeys, import, issue, login, logout, loop_cmd, mcp, memory,
    model, msg, name, new, panel, plan, plan_review, plugin, profile, quit, receipt, reload, reply,
    restart, resume, review, rewind, scoped_models, seats, session, settings, share, studio,
    subagents, tab, theme, thinking, tree, trust, undo, usage, vibe,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Advisor,
    Freeze,
    Help,
    Cost,
    Model,
    Profile,
    Attach,
    Daemon,
    Thinking,
    Settings,
    New,
    Compact,
    Handoff,
    Resume,
    Reload,
    Restart,
    Clone,
    ClearView,
    Commit,
    Fork,
    Export,
    Share,
    Issue,
    Tree,
    Home,
    Detail,
    Panel,
    Copy,
    Hotkeys,
    Name,
    Rewind,
    Undo,
    Branch,
    Session,
    Mcp,
    Plugin,
    Accounts,
    Usage,
    Receipt,
    Seats,
    Msg,
    Reply,
    Agents,
    Child,
    Login,
    AddProvider,
    Quit,
    Theme,
    Studio,
    Annotate,
    Plan,
    PlanReview,
    Review,
    Vibe,
    Fast,
    Subagents,
    Loop,
    Goal,
    Dump,
    Context,
    Memory,
    Logout,
    Trust,
    Import,
    ScopedModels,
    Bug,
    Changelog,
    Catchup,
    Tab,
    Back,
}

/// What a built-in command does when it is typed while a reply runs. `Immediate` runs beside the reply,
/// and so does every picker choice and browser move. The other two wait, and each carries the reason in its
/// table row, so a command cannot wait without saying why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timing {
    /// Runs beside the reply. A setting it saves reaches the reply's next request.
    Immediate,
    /// Stops the reply at the act (the command's Enter, or the pick it opens), then runs once the stopped
    /// reply has returned.
    StopsReply { why: &'static str },
    /// Waits for the reply to finish without stopping it: a line that starts a model turn of its own, a command
    /// that would change the transcript the reply appends to, or one the daemon serves only while idle. The chat
    /// prints the waiting notice at once.
    Queues { why: &'static str },
    /// Ends the chat. The reply loop and a compaction hold leave at once, as the quit key does; an idle chat quits.
    Leaves,
}

impl Timing {
    /// The reason a command stops the reply or waits; `None` for one that runs beside it.
    pub fn why(self) -> Option<&'static str> {
        match self {
            Timing::Immediate | Timing::Leaves => None,
            Timing::StopsReply { why } | Timing::Queues { why } => Some(why),
        }
    }
}

/// One table row: a name the user types, or an alias that runs the same command.
pub struct CommandDef {
    pub command: Command,
    pub timing: Timing,
    pub name: &'static str,
    pub description: &'static str,
    pub argument_hint: Option<&'static str>,
    pub arguments: fn(Arc<Vec<ModelChoice>>, ThinkingLevels) -> Option<ArgumentCompletions>,
}

/// The rows of every command file, in table order. Aliases sit in the file of the command they run.
const FILES: &[&[CommandDef]] = &[
    advisor::DEFS,
    freeze::DEFS,
    help::DEFS,
    cost::DEFS,
    model::DEFS,
    thinking::DEFS,
    profile::DEFS,
    attach::DEFS,
    daemon::DEFS,
    settings::DEFS,
    new::DEFS,
    cls::DEFS,
    compact::DEFS,
    handoff::DEFS,
    resume::DEFS,
    reload::DEFS,
    restart::DEFS,
    clone::DEFS,
    commit::DEFS,
    fork::DEFS,
    share::DEFS,
    issue::DEFS,
    child::DEFS,
    export::DEFS,
    tree::DEFS,
    home::DEFS,
    detail::DEFS,
    panel::DEFS,
    copy::DEFS,
    hotkeys::DEFS,
    name::DEFS,
    rewind::DEFS,
    undo::DEFS,
    branch::DEFS,
    session::DEFS,
    mcp::DEFS,
    accounts::DEFS,
    usage::DEFS,
    receipt::DEFS,
    seats::DEFS,
    plugin::DEFS,
    msg::DEFS,
    reply::DEFS,
    agents::DEFS,
    annotate::DEFS,
    login::DEFS,
    logout::DEFS,
    trust::DEFS,
    import::DEFS,
    scoped_models::DEFS,
    bug::DEFS,
    changelog::DEFS,
    catchup::DEFS,
    add_provider::DEFS,
    quit::DEFS,
    theme::DEFS,
    studio::DEFS,
    vibe::DEFS,
    fast::DEFS,
    subagents::DEFS,
    plan::DEFS,
    plan_review::DEFS,
    review::DEFS,
    memory::DEFS,
    loop_cmd::DEFS,
    goal::DEFS,
    dump::DEFS,
    context::DEFS,
    tab::DEFS,
];

/// Subcommands that run another command: `/mcp reload` is `/reload`. Each row is `(command, word,
/// target)`, and the target takes no rest.
const ALIASES: &[(Command, &str, Command)] = &[(Command::Mcp, "reload", Command::Reload)];

/// Every table row, in table order.
pub fn defs() -> impl Iterator<Item = &'static CommandDef> {
    FILES.iter().flat_map(|file| file.iter())
}

/// Matches `/name` exactly or `/name <rest>`; `/helpx` and `/he` match nothing. The rest is trimmed.
pub fn parse(text: &str) -> Option<(Command, &str)> {
    let body = text.strip_prefix('/')?;
    let (name, rest) = match body.split_once(' ') {
        Some((name, rest)) => (name, rest.trim()),
        None => (body, ""),
    };
    let def = defs().find(|def| def.name == name)?;
    match ALIASES
        .iter()
        .find(|(command, word, _)| *command == def.command && *word == rest)
    {
        Some((_, _, target)) => Some((*target, "")),
        None => Some((def.command, rest)),
    }
}

/// The timing of `command` with argument `rest`. A row's timing holds for every argument, except the forms
/// the rules below narrow: the ones that change nothing run beside the reply.
pub fn timing(command: Command, rest: &str) -> Timing {
    let rest = rest.trim();
    match command {
        Command::Session if rest == "delete" => Timing::StopsReply {
            why: "the daemon refuses a delete while a reply runs (runtime/chat.rs delete_session)",
        },
        Command::Daemon if !matches!(rest, "" | "status") => Timing::Queues {
            why: "restart and stop end the daemon this reply runs in, so they wait for the reply to finish",
        },
        Command::Daemon => Timing::Immediate,
        // `/goal` and `/goal stop` read or end the goal; an objective or `resume` starts a model turn.
        Command::Goal if !matches!(rest, "" | "stop") => Timing::Queues {
            why: "a goal starts model turns of its own, and one turn runs at a time",
        },
        Command::Goal => Timing::Immediate,
        _ => {
            defs()
                .find(|def| def.command == command)
                .expect("parsed command has a definition")
                .timing
        }
    }
}

/// `timing` for the daemon the chat talks to: `turn_settings` says whether it applies a model, a level, fast
/// mode, a title, the advisor flag and an export while a reply runs. Without it, those wait for the reply's end.
/// `busy_commands` says whether it serves clone, share, subagents, vibe, plan and profile while a reply runs.
pub fn timing_on(command: Command, rest: &str, turn_settings: bool, busy_commands: bool) -> Timing {
    match command {
        Command::Model
        | Command::Thinking
        | Command::Fast
        | Command::Name
        | Command::Advisor
        | Command::Export
            if !turn_settings =>
        {
            Timing::Queues {
                why: "this daemon serves a model, a level, fast mode, a title, the advisor flag or an export only when the reply ends",
            }
        }
        Command::Clone | Command::Share | Command::Subagents | Command::Vibe | Command::Plan if !busy_commands => {
            Timing::Queues {
                why: "this daemon serves clone, share, subagents, vibe or plan while a turn runs only when the reply ends",
            }
        }
        // A bare `/profile` opens the picker from a read that every daemon serves; only a name switches.
        Command::Profile if !busy_commands && !rest.trim().is_empty() => Timing::Queues {
            why: "this daemon serves a profile switch while a turn runs only when the reply ends",
        },
        _ => timing(command, rest),
    }
}

/// The built-in command names, in table order: the names an extension command may not take.
pub fn names() -> Vec<&'static str> {
    defs().map(|def| def.name).collect()
}

/// Matches `/name` or `/name <rest>` against the extension commands `ext`, as `parse` matches the
/// built-ins. `resolve_commands` drops any extension name a built-in holds, so one line never
/// matches both.
pub fn parse_extension<'a>(text: &'a str, ext: &[ExtCommandSpec]) -> Option<(&'a str, &'a str)> {
    let body = text.strip_prefix('/')?;
    let (name, rest) = match body.split_once(' ') {
        Some((name, rest)) => (name, rest.trim()),
        None => (body, ""),
    };
    ext.iter()
        .any(|spec| spec.name == name)
        .then_some((name, rest))
}

/// The autocomplete rows for the registry: the built-in rows in table order, then the extension
/// commands `ext` in registry order, then the prompt templates and command files `templates`, then
/// one `skill:name` row per skill in `skills` (`(name, description)`), as pi lists them.
/// `models` feeds the `/model` argument completions and `thinking` the `/thinking` ones. A template
/// whose name a row above already holds is left out, so no name is listed twice.
pub fn specs(
    models: Vec<ModelChoice>,
    thinking: ThinkingLevels,
    ext: &[ExtCommandSpec],
    templates: &[PromptTemplate],
    skills: &[(String, String)],
) -> Vec<CommandSpec> {
    let models = Arc::new(models);
    let mut rows: Vec<CommandSpec> = defs()
        .map(|def| {
            CommandSpec::Command(SlashCommand {
                name: def.name.to_owned(),
                description: Some(def.description.to_owned()),
                argument_hint: def.argument_hint.map(str::to_owned),
                get_argument_completions: (def.arguments)(Arc::clone(&models), thinking.clone()),
            })
        })
        .collect();
    rows.extend(ext.iter().map(|spec| {
        CommandSpec::Command(SlashCommand {
            name: spec.name.clone(),
            description: (!spec.description.is_empty()).then(|| spec.description.clone()),
            argument_hint: None,
            get_argument_completions: None,
        })
    }));
    rows.extend(
        templates
            .iter()
            .filter(|template| {
                !defs().any(|def| def.name == template.name)
                    && !ext.iter().any(|spec| spec.name == template.name)
            })
            .map(|template| {
                CommandSpec::Command(SlashCommand {
                    name: template.name.clone(),
                    description: (!template.description.is_empty())
                        .then(|| template.description.clone()),
                    argument_hint: template.argument_hint.clone(),
                    get_argument_completions: None,
                })
            }),
    );
    rows.extend(skills.iter().map(|(name, description)| {
        CommandSpec::Command(SlashCommand {
            name: format!("skill:{name}"),
            description: (!description.is_empty()).then(|| description.clone()),
            argument_hint: None,
            get_argument_completions: None,
        })
    }));
    rows
}

/// Argument completions offering `words`, each filtered by the typed prefix.
pub(super) fn word_completions(words: &'static [&'static str]) -> ArgumentCompletions {
    Arc::new(move |prefix: &str| {
        let items: Vec<AutocompleteItem> =
            frank_tui::fuzzy_filter(words, prefix, |word: &&str| *word)
                .into_iter()
                .map(|word| AutocompleteItem {
                    value: word.to_string(),
                    label: word.to_string(),
                    description: None,
                    hint: None,
                    directory: false,
                })
                .collect();
        (!items.is_empty()).then_some(items)
    })
}

/// The `arguments` of a row that takes no completions.
pub(super) fn no_arguments(
    _: Arc<Vec<ModelChoice>>,
    _: ThinkingLevels,
) -> Option<ArgumentCompletions> {
    None
}

/// Runs an immediate command, beside a reply or on an idle chat. Its return says whether the typed line
/// was taken: `/msg` and `/reply` leave the line in the input when their usage check fails.
pub(in crate) async fn run_immediate(
    ui: &mut Ui<'_>,
    chat: &Chat,
    command: Command,
    rest: &str,
    keys: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<bool> {
    Ok(match command {
        Command::Help => help::run(ui, chat, rest).await,
        Command::Cost => cost::run(ui, chat, rest).await,
        Command::Settings => settings::run(ui, chat, rest).await,
        Command::Theme => theme::run(ui, chat, rest).await,
        Command::Tab => tab::run(ui, chat, rest).await,
        Command::Studio => studio::run(ui, chat, rest).await,
        Command::Annotate => annotate::run(ui, chat, rest).await,
        Command::Detail => detail::run(ui, chat, rest).await,
        Command::ClearView => cls::run(ui, chat, rest).await,
        Command::Panel => panel::run(ui, chat, rest).await,
        Command::Copy => copy::run(ui, chat, rest).await,
        Command::Session => session::run(ui, chat, rest).await,
        Command::Receipt => receipt::run(ui, chat, rest).await,
        Command::Hotkeys => hotkeys::run(ui, chat, rest).await,
        Command::Plugin => plugin::run(ui, chat, rest).await,
        Command::Mcp => mcp::run(ui, chat, rest).await,
        Command::Accounts => accounts::run(ui, chat, rest).await,
        Command::AddProvider => add_provider::run(ui, chat, rest).await,
        Command::Usage => usage::run(ui, chat, rest).await,
        Command::Seats => seats::run(ui, chat, rest).await,
        Command::Msg => msg::run(ui, chat, rest).await,
        Command::Reply => reply::run(ui, chat, rest).await,
        Command::Agents => agents::run(ui, chat, rest),
        Command::Child => child::run(ui, chat, rest),
        Command::Memory => memory::run(ui, chat, rest).await,
        Command::Reload => reload::run(ui, chat).await,
        Command::Logout => logout::run(ui, chat, rest).await,
        Command::Trust => trust::run(ui, chat, rest).await,
        Command::Import => import::run(ui, chat, rest).await,
        Command::ScopedModels => scoped_models::run(ui, chat, rest).await,
        Command::Bug => bug::run(ui, chat, rest).await,
        Command::Changelog => changelog::run(ui, chat, rest).await,
        Command::Advisor => {
            advisor::run(ui, chat, rest).await?;
            true
        }
        Command::Freeze => freeze::run(ui, chat, rest).await?,
        Command::Context => {
            context::run(ui, chat).await?;
            true
        }
        Command::Dump => {
            dump::run(ui, chat, rest).await?;
            true
        }
        Command::Export => {
            export::run(ui, chat, rest).await?;
            true
        }
        Command::Fast => {
            fast::run(ui, chat, rest).await?;
            true
        }
        Command::Commit => {
            commit::run(ui, chat, rest, keys).await?;
            true
        }
        Command::Review => {
            review::run(ui, chat).await?;
            true
        }
        Command::Catchup => {
            catchup::run_catchup(ui).await?;
            true
        }
        Command::Back => {
            catchup::run_back(ui).await?;
            true
        }
        Command::Home => {
            home::run(ui, chat).await?;
            true
        }
        Command::Issue => {
            issue::run(ui, chat, rest).await?;
            true
        }
        Command::Login => {
            login::run(ui, chat, rest).await?;
            true
        }
        Command::Loop => {
            loop_cmd::run(ui, chat, rest)?;
            true
        }
        Command::Model => {
            model::run(ui, chat, rest).await?;
            true
        }
        Command::Resume => {
            resume::run(ui, chat).await?;
            true
        }
        Command::Tree => {
            tree::run(ui, chat).await?;
            true
        }
        Command::Fork => {
            fork::run(ui, chat).await?;
            true
        }
        Command::Name => {
            name::run(ui, chat, rest).await?;
            true
        }
        Command::PlanReview => {
            plan_review::run(ui, chat).await?;
            true
        }
        Command::Restart => {
            restart::run(ui, chat).await?;
            true
        }
        Command::Thinking => {
            thinking::run(ui, chat, rest).await?;
            true
        }
        Command::Daemon => {
            daemon::run(ui, chat, rest).await?;
            true
        }
        Command::Profile => {
            profile::run(ui, chat, rest).await?;
            true
        }
        Command::Goal => {
            goal::run(ui, chat, rest, keys).await?;
            true
        }
        Command::Clone => {
            clone::run(ui, chat).await?;
            true
        }
        Command::Share => {
            share::run(ui, chat).await?;
            true
        }
        Command::Plan => {
            plan::run(ui, chat, rest).await?;
            true
        }
        Command::Vibe => {
            vibe::run(ui, chat).await?;
            true
        }
        Command::Subagents => {
            subagents::run(ui, chat, rest).await?;
            true
        }
        // `/new`, `/compact`, `/handoff`, `/rewind`, `/undo`, `/branch`, `/attach` and `/quit` end the reply, rewrite
        // the transcript or files it changes or leave the chat, so only an idle chat runs them (`run_deferred`). No timing row
        // sends one here; if a line gets here it goes back to the input with the reason, rather than the dispatch
        // and the table disagreeing.
        Command::New
        | Command::Compact
        | Command::Handoff
        | Command::Rewind
        | Command::Undo
        | Command::Branch
        | Command::Attach
        | Command::Quit => {
            let name = defs()
                .find(|def| def.command == command)
                .map_or("", |def| def.name);
            let notice = fill(
                &ui.state.texts().command_needs_idle_notice,
                &[("command", name)],
            );
            ui.state.push_notice(notice);
            false
        }
    })
}

/// Runs a command on an idle chat that its timing does not run beside the reply: the commands that stop the
/// reply or wait for it, and `/quit`, which ends the chat with `Next::Quit`. Any other line, such as `/daemon`
/// with no argument, runs through `run_immediate`, the same handler that runs it beside a reply. The file of each
/// command ends the turn's model view sync itself, and returns early where the command ends the chat.
pub(in crate) async fn run_deferred(
    ui: &mut Ui<'_>,
    chat: &mut Chat,
    command: Command,
    rest: &str,
    keys: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<Next> {
    match command {
        Command::Advisor => advisor::run(ui, chat, rest).await,
        Command::Model => model::run(ui, chat, rest).await,
        Command::Thinking => thinking::run(ui, chat, rest).await,
        Command::Attach => attach::run(ui, chat, rest).await,
        Command::Daemon => daemon::run(ui, chat, rest).await,
        Command::New => new::run(ui, chat, keys).await,
        Command::Compact => compact::run(ui, chat, rest, keys).await,
        Command::Handoff => handoff::run(ui, chat, rest, keys).await,
        Command::Commit => commit::run(ui, chat, rest, keys).await,
        Command::Fork => fork::run(ui, chat).await,
        Command::Rewind => rewind::run(ui, chat, rest).await,
        Command::Undo => undo::run(ui, chat, rest).await,
        Command::Branch => branch::run(ui, chat, rest).await,
        Command::Session if rest == "delete" => session::delete(ui, chat).await,
        Command::PlanReview => plan_review::run(ui, chat).await,
        Command::Review => review::run(ui, chat).await,
        Command::Loop => loop_cmd::run(ui, chat, rest),
        Command::Goal => goal::run(ui, chat, rest, keys).await,
        Command::Dump => dump::run(ui, chat, rest).await,
        Command::Context => context::run(ui, chat).await,
        Command::Catchup => catchup::run_catchup(ui).await,
        Command::Back => catchup::run_back(ui).await,
        Command::Quit => quit::run(),
        _ => {
            run_immediate(ui, chat, command, rest, keys).await?;
            Ok(Next::Idle)
        }
    }
}


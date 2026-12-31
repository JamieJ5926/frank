//! The chat's slash commands run without a chat screen: `frank session cmd <id> '<line>'` runs one
//! line on a daemon session. Each command is one arm of `run_headless`. A text arm prints the report
//! its chat command builds, a daemon arm calls one `RemoteChat` method, and a screen arm refuses
//! with the screen that does the work.

use chrono::Utc;
use frank_rpc::port::CompactError;
use frank_runtime::runtime::setup::Setup;
use frank_settings::memory::MemorySettings;
use frank_tui_chat::chat::Look;
use frank_ext_wire::ext::CommandReply;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::cost;
use super::entries::{self, Command};
use super::help;
use super::hotkeys;
use crate::cmd_info::{self, Info};
use crate::cmd_model;
use crate::cmd_session;
use frank_chat_state::look_map;
use frank_chat_state::prefs::ChatPrefs;
use frank_chat_remote::remote::{Local, RemoteChat as Chat};
use frank_chat_state::state::session;
use frank_chat_state::state::session_usage;

/// What a headless line leaves: `Done` is stdout, `Failed` and `Refused` are stderr.
#[derive(Debug)]
pub enum Outcome {
    Done(String),
    Failed(String),
    Refused(String),
}

/// The local settings a headless chat reads, the same ones the TUI reads for its chat.
pub fn local(setup: &Setup) -> Local {
    Local::of(
        &setup.loaded.settings,
        setup.app.compaction.chars_per_token,
        entries::names(),
    )
}

/// What a typed line is: a built-in with its rest, an extension command with its rest, or neither.
enum Classified<'a> {
    Builtin(Command, &'a str),
    Extension(&'a str, &'a str),
    Other,
}

fn classify<'a>(line: &'a str, extensions: &[frank_ext_wire::ext::CommandSpec]) -> Classified<'a> {
    if let Some((command, rest)) = entries::parse(line) {
        return Classified::Builtin(command, rest);
    }
    match entries::parse_extension(line, extensions) {
        Some((name, rest)) => Classified::Extension(name, rest),
        None => Classified::Other,
    }
}

/// Runs one typed line on the session `chat` holds.
pub async fn run_line(chat: &Chat, setup: &Setup, line: &str) -> Outcome {
    let line = line.trim();
    let extensions = chat.extension_commands(&entries::names());
    match classify(line, &extensions) {
        Classified::Builtin(command, rest) => run_headless(chat, setup, command, rest).await,
        Classified::Extension(name, rest) => run_extension(chat, name, rest).await,
        Classified::Other => Outcome::Failed(format!(
            "not a chat command: {line}; /help lists the commands"
        )),
    }
}

async fn run_extension(chat: &Chat, name: &str, rest: &str) -> Outcome {
    match chat
        .run_extension_command(name, rest, &CancellationToken::new())
        .await
    {
        Ok(CommandReply::Text { text }) => Outcome::Done(text),
        Ok(CommandReply::Turn { .. }) => Outcome::Refused(format!(
            "/{name} sends a prompt turn, which only the chat runs; run it there"
        )),
        Err(error) => failed(error),
    }
}

fn failed(error: anyhow::Error) -> Outcome {
    Outcome::Failed(format!("{error:#}"))
}

/// A row that only changes the chat screen, refused with the screen that does it.
fn screen_only(name: &str, screen: &str) -> Outcome {
    Outcome::Refused(format!(
        "/{name} works on {screen}, which only the chat has; run it there"
    ))
}

/// `/logout <provider>`: the result line, or the refusal `remove` gives an OAuth or device provider.
fn logout(setup: &Setup, rest: &str) -> Outcome {
    let name = rest.trim();
    if name.is_empty() {
        return Outcome::Refused(super::logout::USAGE.to_owned());
    }
    match frank_commands::accounts::remove(setup, name) {
        Ok(line) => Outcome::Done(line),
        Err(error) => failed(error),
    }
}

/// A row whose headless path is not built yet.
fn later(name: &str) -> Outcome {
    Outcome::Refused(format!(
        "/{name} is not on the headless path yet; run it in the chat"
    ))
}

/// The prefs, the look and the theme text the chat draws with, read the way `frank` reads them at
/// startup, so a broken user theme falls back to the built-in look here too.
fn chat_look(setup: &Setup) -> anyhow::Result<(ChatPrefs, Look, frank_theme::chat_theme::Look)> {
    let (prefs, _) = ChatPrefs::resolve(
        &setup.app,
        &setup.loaded.settings,
        &setup.agent_dir,
        setup.run_off.themes,
    )?;
    let (look, theme) = look_map::look_at_startup(&prefs, &setup.app.text_table, &setup.agent_dir)?;
    Ok((prefs, look, theme))
}

/// A task-backed report, as the chat's `/mcp`, `/accounts`, `/usage` and `/seats` show it: the
/// warnings, then the report, or the error.
async fn info(chat: &Chat, info: Info) -> Outcome {
    let (urls, _) = mpsc::unbounded_channel();
    let (_no_paste, paste) = mpsc::unbounded_channel();
    match cmd_info::start(info, chat.trust_override(), None, urls, paste).await {
        Ok(output) => {
            let mut lines = output.warnings;
            if let Some(error) = output.error {
                lines.push(error);
                return Outcome::Failed(lines.join("\n"));
            }
            lines.push(output.report.trim_end_matches('\n').to_owned());
            Outcome::Done(lines.join("\n"))
        }
        Err(error) => Outcome::Failed(error.to_string()),
    }
}

/// `/name`: with no text, the notice the chat shows for the session's name; with text,
/// sets the session's title.
async fn title(chat: &Chat, setup: &Setup, rest: &str) -> Outcome {
    if rest.trim().is_empty() {
        return match chat_look(setup) {
            Ok((_, _, theme)) => {
                let name = chat.session_name();
                let named = name.is_some();
                let notice = cmd_session::title_notice(name, &theme);
                if named {
                    Outcome::Done(notice)
                } else {
                    Outcome::Failed(notice)
                }
            }
            Err(error) => failed(error),
        };
    }
    match chat.set_session_title(rest).await {
        Ok(recorded) => Outcome::Done(recorded),
        Err(error) => failed(error),
    }
}

/// `/handoff [focus]`: writes the note and compacts the session, then prints the notice the chat shows.
async fn handoff(chat: &Chat, rest: &str) -> Outcome {
    let token = CancellationToken::new();
    match chat
        .handoff((!rest.trim().is_empty()).then_some(rest.trim()), &token)
        .await
    {
        Ok(out) => Outcome::Done(super::handoff::notice(&out)),
        Err(error) => Outcome::Failed(super::handoff::failure(error)),
    }
}

/// `/compact [focus]`: compacts the session on the daemon, then prints the row the chat shows for it.
/// The time is now, on the local clock; the sizes are the daemon's before and estimated after.
async fn compact(chat: &Chat, setup: &Setup, rest: &str) -> Outcome {
    let (prefs, texts) = match chat_look(setup) {
        Ok((prefs, _, theme)) => (prefs, theme),
        Err(error) => return failed(error),
    };
    let token = CancellationToken::new();
    let focus = rest.trim();
    match chat
        .compact((!focus.is_empty()).then_some(focus), &token)
        .await
    {
        Ok(out) => Outcome::Done(
            texts
                .compaction_row
                .replace(
                    "{when}",
                    &session::stamp(
                        prefs.timestamp_zone,
                        Utc::now(),
                        &texts.compaction_when_format,
                    ),
                )
                .replace("{before}", &session::group_digits(out.tokens_before))
                .replace(
                    "{after}",
                    &session::group_digits(out.estimated_tokens_after),
                ),
        ),
        Err(error) => compact_outcome(&texts, error),
    }
}

/// The outcome of a compaction that made no summary, in the chat's `/compact` wording. Nothing to
/// compact is a plain line, not a failure: a short chat is not an error.
fn compact_outcome(texts: &frank_theme::chat_theme::Look, error: CompactError) -> Outcome {
    match error {
        CompactError::Cancelled => Outcome::Failed(texts.compaction_cancelled_status.clone()),
        CompactError::Nothing(reason) => Outcome::Done(reason.to_string()),
        CompactError::Already => Outcome::Failed(
            texts
                .compaction_failed_status
                .replace("{reason}", &texts.compaction_already_reason),
        ),
        CompactError::Failed(reason) => {
            Outcome::Failed(texts.compaction_failed_status.replace("{reason}", &reason))
        }
    }
}

/// `/model NAME`: switches to the one catalog row the name exactly names. A name that names no single
/// row is refused, since the model picker that takes it is in the chat.
async fn model(chat: &Chat, rest: &str) -> Outcome {
    match cmd_model::exact_selector(chat, rest) {
        Ok(Some(selector)) => match chat.set_model(&selector).await {
            Ok((applied, warning)) => Outcome::Done(match warning {
                Some(warning) => format!("{applied}\n{warning}"),
                None => applied,
            }),
            Err(error) => failed(error),
        },
        Ok(None) => Outcome::Refused(format!(
            "/model {rest} names no single model; the model picker is in the chat, so pick there"
        )),
        Err(error) => failed(error),
    }
}

async fn run_headless(chat: &Chat, setup: &Setup, command: Command, rest: &str) -> Outcome {
    if let Err(error) = cmd_session::load_branch_view(chat, command).await {
        return failed(error);
    }
    match command {
        Command::Help => match chat_look(setup) {
            Ok((prefs, look, _)) => Outcome::Done(help::text(
                &prefs.keys,
                &look.theme.footer.segment_separator,
            )),
            Err(error) => failed(error),
        },
        Command::Hotkeys => match chat_look(setup) {
            Ok((prefs, _, _)) => Outcome::Done(hotkeys::text(&prefs.keys)),
            Err(error) => failed(error),
        },
        Command::Cost => match chat_look(setup) {
            Ok((_, look, _)) => Outcome::Done(cost::report(
                &session_usage(&chat.tree()),
                &look,
                chat.earlier_entries(),
            )),
            Err(error) => failed(error),
        },
        Command::Memory => match frank_memory::memory::command::run(
            &setup.agent_dir,
            &|| {
                let texts = frank_runtime::prompt::PromptTexts::load(&setup.agent_dir, setup.seed())?;
                Ok(frank_memory::memory::MemoryTexts {
                    guidance: texts.get(frank_runtime::prompt::Text::MemoryGuidance).to_owned(),
                    extract_system: texts.get(frank_runtime::prompt::Text::MemoryExtractSystem).to_owned(),
                    extract_input: texts.get(frank_runtime::prompt::Text::MemoryExtractInput).to_owned(),
                })
            },
            setup.loaded.settings.get::<MemorySettings>(),
            &setup.cwd,
            rest,
        ) {
            Ok(text) => Outcome::Done(text),
            Err(error) => failed(error),
        },
        Command::Plugin => Outcome::Done(frank_admin::plugin::text(chat.trust_override(), rest)),
        Command::Logout => logout(setup, rest),
        Command::Trust => match super::trust::text(setup, rest) {
            Ok(text) => Outcome::Done(text),
            Err(error) => failed(error),
        },
        Command::Import => {
            let path = rest.trim();
            if path.is_empty() {
                return Outcome::Refused(super::import::USAGE.to_owned());
            }
            match super::import::text(chat.trust_override(), path) {
                Ok(text) => Outcome::Done(text),
                Err(error) => failed(error),
            }
        }
        Command::ScopedModels => match chat.available_models() {
            Ok(models) => Outcome::Done(super::scoped_models::text(
                &models,
                &chat.provider(),
                &chat.model_id(),
                rest,
            )),
            Err(error) => failed(error),
        },
        Command::Bug => {
            let session = chat.session_id();
            Outcome::Done(super::bug::text(
                session.as_deref(),
                &chat.provider(),
                &chat.model_id(),
                rest,
            ))
        }
        Command::Changelog => Outcome::Done(super::changelog::text()),
        Command::Usage => info(chat, Info::Usage).await,
        Command::Accounts => info(chat, Info::Accounts).await,
        Command::Seats => info(chat, Info::Seats).await,
        Command::Mcp => info(chat, Info::Mcp).await,

        Command::Name => title(chat, setup, rest).await,
        Command::Model => {
            if rest.is_empty() {
                screen_only("model", "the model picker")
            } else {
                model(chat, rest).await
            }
        }
        Command::Thinking => {
            if rest.is_empty() {
                screen_only("thinking", "the thinking picker")
            } else {
                later("thinking")
            }
        }
        Command::Session => {
            if rest == "delete" {
                Outcome::Refused(
                    "/session delete removes the session's files and is only run from the chat"
                        .to_owned(),
                )
            } else {
                later("session")
            }
        }

        Command::Issue => Outcome::Refused(
            "/issue's answer appears in the chat, which only the chat has; ask it there".to_owned(),
        ),
        Command::Theme => screen_only("theme", "the theme picker"),
        Command::Tab => screen_only("tab", "the chat screen"),
        Command::Studio => screen_only("studio", "the studio screen"),
        Command::Settings => screen_only("settings", "the settings screen"),
        Command::Panel => screen_only("panel", "the side panel"),
        Command::Detail => screen_only("detail", "the detail view"),
        Command::Catchup => screen_only("catchup", "the catch-up picker"),
        Command::Back => screen_only("back", "the chat viewport"),
        Command::Home => screen_only("home", "the home screen"),
        Command::Tree => screen_only("tree", "the tree screen"),
        Command::PlanReview => screen_only("plan-review", "the plan review screen"),
        Command::Review => screen_only("review", "the chat screen"),
        Command::Annotate => screen_only("annotate", "the chat screen"),
        Command::Child => screen_only("child", "the child screen"),
        Command::Resume => screen_only("resume", "the resume picker"),
        Command::Fork => screen_only("fork", "the fork picker"),
        Command::Copy => screen_only("copy", "the chat's clipboard"),
        Command::Quit => screen_only("quit", "the chat screen"),
        Command::Restart => screen_only("restart", "the chat screen"),
        Command::Login => screen_only("login", "the login picker"),
        Command::AddProvider => screen_only("add", "the add-provider screen"),
        Command::Reply => screen_only("reply", "the chat's reply prompt"),
        Command::Loop => screen_only("loop", "the loop screen"),
        Command::Goal => screen_only("goal", "the goal screen"),
        Command::ClearView => screen_only("cls", "the chat screen"),
        Command::Attach => screen_only("attach", "the chat screen"),

        Command::Advisor => later("advisor"),
        Command::Freeze => later("freeze"),
        Command::Profile => later("profile"),
        Command::Daemon => later("daemon"),
        Command::New => later("new"),
        Command::Compact => compact(chat, setup, rest).await,
        Command::Handoff => handoff(chat, rest).await,
        Command::Reload => later("reload"),
        Command::Clone => later("clone"),
        Command::Commit => later("commit"),
        Command::Export => later("export"),
        Command::Share => later("share"),
        Command::Rewind => later("rewind"),
        Command::Undo => match super::undo::text(chat, rest).await {
            Ok(text) => Outcome::Done(text),
            Err(error) => failed(error),
        },
        Command::Branch => later("branch"),
        Command::Receipt => later("receipt"),
        Command::Msg => later("msg"),
        Command::Agents => later("agents"),
        Command::Vibe => later("vibe"),
        Command::Fast => later("fast"),
        Command::Subagents => later("subagents"),
        Command::Plan => later("plan"),
        Command::Context => later("context"),
        Command::Dump => later("dump"),
    }
}

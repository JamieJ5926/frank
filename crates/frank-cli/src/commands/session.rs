//! `frank session cmd <id> '<line>'`: one chat slash line run on a daemon session with no terminal.
//! The daemon connection is `frank-daemon-control`'s `session_ctl`; the command table that parses the
//! line and runs it is the chat's `headless` module in `frank-chat`.

use std::process::ExitCode;

use anyhow::{Result, anyhow};
use frank_chat::commands::headless::{self, Outcome};
use frank_chat::remote::{ChatInner, Connect, Link};
use frank_daemon_control::daemon_out;
use frank_daemon_control::headless_resume;
use frank_daemon_control::session_ctl::{self, SendOptions};

use super::exit_code;

pub(crate) async fn cmd(id: &str, line: &str, trust_override: Option<bool>) -> ExitCode {
    exit_code(run(id, line, trust_override).await)
}

async fn run(id: &str, line: &str, trust_override: Option<bool>) -> Result<()> {
    let daemon = session_ctl::daemon(trust_override)?;
    let options = SendOptions {
        session: Some(id.to_owned()),
        ..SendOptions::default()
    };
    let open = headless_resume::open_request(&daemon.setup, trust_override, &options);
    let chat = ChatInner::connect_headless(
        Connect {
            socket: daemon.socket(),
            open,
        },
        headless::local(&daemon.setup),
        trust_override,
    )
    .await?;
    // A first mirror that failed without a cut returns a chat with its link down and the reason in its warnings.
    if matches!(chat.link(), Link::Down) {
        return Err(anyhow!(chat.take_warnings().join("\n")));
    }
    match headless::run_line(&chat, &daemon.setup, line).await {
        Outcome::Done(text) => session_ctl::wrote(daemon_out::line(text)),
        Outcome::Failed(text) | Outcome::Refused(text) => Err(anyhow!(text)),
    }
}

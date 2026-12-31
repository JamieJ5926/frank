// Source: none (new code)
//! `frank inbox`: each verb is one call on the running daemon, run by `frank_daemon_control::inbox_cmd`.

use std::process::ExitCode;

use frank_daemon_control::inbox_cmd::{self, Add};

use super::exit_code;
use crate::inbox_args::{InboxArgs, InboxCmd};

pub(crate) async fn run(args: &InboxArgs, trust_override: Option<bool>) -> ExitCode {
    let result = match &args.cmd {
        InboxCmd::Add(add) => {
            inbox_cmd::add(
                trust_override,
                &Add {
                    kind: &add.kind,
                    title: &add.title,
                    body: add.body.as_deref(),
                    options: &add.options,
                    default: add.default.as_deref(),
                    decide_by: add.decide_by,
                    urgent: add.urgent,
                    key: add.key.as_deref(),
                    project: add.project.as_deref(),
                    video: &add.video,
                    image: &add.image,
                    file: &add.file,
                    json: add.json,
                },
            )
            .await
        }
        InboxCmd::List { all, json } => inbox_cmd::list(trust_override, *all, *json).await,
        InboxCmd::Show { id, json } => inbox_cmd::show(trust_override, id, *json).await,
        InboxCmd::Answer { id, text, by } => {
            inbox_cmd::answer(trust_override, id, text, by.as_deref()).await
        }
        InboxCmd::Reopen { id } => inbox_cmd::reopen(trust_override, id).await,
        InboxCmd::Defer { id, duration } => inbox_cmd::defer(trust_override, id, *duration).await,
        InboxCmd::Dismiss { id } => inbox_cmd::dismiss(trust_override, id).await,
        InboxCmd::Open { id, index } => {
            inbox_cmd::open(trust_override, id, *index, frank_admin::share::open_with).await
        }
        InboxCmd::Remind { secs, text } => inbox_cmd::remind(trust_override, *secs, text).await,
    };
    exit_code(result)
}

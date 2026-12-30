// Source: none (new code)

use std::process::ExitCode;

use super::exit_code;
use crate::share_args::{ShareArgs, ShareCmd};

pub(crate) async fn run(args: &ShareArgs, trust_override: Option<bool>) -> ExitCode {
    exit_code(match &args.command {
        Some(ShareCmd::Open(open)) => frank_admin::share::open(&open.link, open.print).await,
        None => match args.session.as_deref() {
            Some(target) => {
                frank_admin::share::run(target, args.session_dir.as_deref(), trust_override).await
            }
            None => frank_admin::share::run("", args.session_dir.as_deref(), trust_override).await,
        },
    })
}

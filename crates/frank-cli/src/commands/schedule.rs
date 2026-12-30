//! `frank schedule`: inspect, add, remove and sync recurring lane schedules.

use std::process::ExitCode;

use crate::schedule_args::{ScheduleArgs, ScheduleVerb};

pub(crate) async fn run(args: &ScheduleArgs, trust_override: Option<bool>) -> ExitCode {
    match &args.verb {
        ScheduleVerb::Add {
            every,
            cron,
            id,
            spawn,
        } => {
            frank_commands::schedule_cmd::add(
                trust_override,
                *every,
                cron.clone(),
                id.clone(),
                &spawn.opts(),
            )
            .await
        }
        ScheduleVerb::List { json } => {
            frank_commands::schedule_cmd::list(trust_override, *json).await
        }
        ScheduleVerb::Remove { id, json } => {
            frank_commands::schedule_cmd::remove(trust_override, id, *json).await
        }
        ScheduleVerb::Sync {
            file,
            apply,
            replace,
            only,
        } => {
            let opts = frank_commands::schedule_cmd::SyncOpts {
                file,
                apply: *apply,
                replace: *replace,
                only,
            };
            frank_commands::schedule_cmd::sync(trust_override, &opts).await
        }
    }
}

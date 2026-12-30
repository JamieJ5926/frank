//! `frank lane services`: list the running `persist` services the daemons find, or stop one.

use std::io;
use std::process::ExitCode;
use std::time::Duration;

use frank_daemon_control::daemon_out;
use frank_rpc::client::{ClientError, UnixClient};
use frank_rpc::commands::{self, entries::Op, lane_services::ServiceRow};
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::protocol::{ServerMsg, lane_services_refusal};
use frank_settings::daemon::DaemonSettings;

use crate::lane_cmd::{call_failure, client_error_text, load_setup, reload_cut};
use crate::lane_out::LaneExit;

/// Why a daemon gave no answer.
enum Silent {
    Failed(ClientError),
    /// It did not answer the hello within the reattach wait.
    TimedOut(anyhow::Error),
}

impl Silent {
    fn text(&self) -> String {
        match self {
            Self::Failed(error) => client_error_text(error),
            Self::TimedOut(error) => format!("{error:#}"),
        }
    }

    /// Prints the failure and picks the exit code, as `frank lane list` does.
    fn report(self) -> ExitCode {
        match self {
            Self::Failed(error) => call_failure(error),
            Self::TimedOut(error) => {
                eprintln!("frank: {error:#}");
                LaneExit::Unavailable.into()
            }
        }
    }
}

/// `frank lane services`: list the running `persist` services, or with `stop` kill one. With
/// `daemon.lanesDir` set each daemon holds its own journals, so both are asked.
pub async fn services(trust_override: Option<bool>, stop: Option<&str>, json: bool) -> ExitCode {
    let setup = match load_setup(trust_override) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let daemon = setup.global_only.settings.get::<DaemonSettings>();
    let wait = daemon.reattach_wait();
    let resolve = |dir: &str| {
        DaemonPaths::resolve(dir, &setup.agent_dir).map_err(|error| {
            eprintln!("frank: daemon.dir: {error}");
            ExitCode::from(LaneExit::Usage)
        })
    };
    // The lane daemon first.
    let mut daemons = match resolve(daemon.lane_daemon_dir()) {
        Ok(lanes) => vec![lanes],
        Err(code) => return code,
    };
    if daemon.lanes_elsewhere() {
        match resolve(&daemon.dir) {
            Ok(root) if root != daemons[0] => daemons.push(root),
            Ok(_) => {}
            Err(code) => return code,
        }
    }

    let mut rows: Vec<ServiceRow> = Vec::new();
    // A stop goes to the daemon that lists the name, else to the first that answered, whose refusal
    // is then the answer.
    let mut holder = None;
    let mut answered = None;
    // One daemon takes a stop without being listed first.
    if stop.is_none() || daemons.len() > 1 {
        let mut silent: Vec<(&DaemonPaths, Silent)> = Vec::new();
        for paths in &daemons {
            match ask(paths, wait, None).await {
                Ok(listed) => {
                    answered.get_or_insert(paths);
                    for row in listed {
                        if stop.is_some_and(|wanted| {
                            wanted.split_once('/') == Some((row.owner.as_str(), row.name.as_str()))
                        }) {
                            holder.get_or_insert(paths);
                        }
                        // Two spellings of one folder reach one daemon twice.
                        if !rows.contains(&row) {
                            rows.push(row);
                        }
                    }
                }
                Err(why) => silent.push((paths, why)),
            }
        }
        for (paths, why) in silent {
            // With no daemon to show, the first one's failure is the command's.
            if answered.is_none() {
                return why.report();
            }
            eprintln!(
                "frank: the daemon at {} did not answer: {}",
                paths.dir().display(),
                why.text()
            );
        }
    }
    if let Some(wanted) = stop {
        let to = holder.or(answered).unwrap_or(&daemons[0]);
        rows = match ask(to, wait, Some(wanted)).await {
            Ok(stopped) => stopped,
            Err(why) => return why.report(),
        };
    }

    let written = if json {
        match serde_json::to_string(&rows) {
            Ok(text) => daemon_out::line(text),
            Err(error) => {
                eprintln!("frank: encode services: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else if let Some(wanted) = stop {
        daemon_out::line(format_args!("Stopped service {wanted}"))
    } else {
        print_services(&rows)
    };
    daemon_out::code(written, ExitCode::SUCCESS)
}

/// One daemon's answer. The dial rides out a reload; the op is sent once.
async fn ask(
    paths: &DaemonPaths,
    wait: Duration,
    stop: Option<&str>,
) -> Result<Vec<ServiceRow>, Silent> {
    let dialed = crate::held::retry_while_down(
        wait,
        |error| reload_cut(paths, error),
        || async {
            let mut client = UnixClient::connect(&paths.socket()).await?;
            let negotiated = client.hello().await?;
            Ok::<_, ClientError>((client, negotiated))
        },
    )
    .await;
    let (mut client, negotiated) = dialed.map_err(Silent::TimedOut)?.map_err(Silent::Failed)?;
    if let Some(message) = lane_services_refusal(negotiated.minor, &negotiated.capabilities) {
        return Err(Silent::Failed(ClientError::Daemon {
            code: None,
            message,
        }));
    }
    let op = Op::LaneServices(commands::lane_services::LaneServices {
        stop: stop.map(str::to_owned),
    });
    match client.call(op).await.map_err(Silent::Failed)? {
        ServerMsg::LaneServices { services, .. } => Ok(services),
        other => Err(Silent::Failed(ClientError::Protocol(format!(
            "unexpected reply {other:?}"
        )))),
    }
}

fn print_services(services: &[ServiceRow]) -> io::Result<()> {
    if services.is_empty() {
        return daemon_out::line("no running persist services");
    }
    for service in services {
        daemon_out::line(format_args!(
            "{}/{} pgid {} {}",
            service.owner, service.name, service.pgid, service.command
        ))?;
    }
    Ok(())
}

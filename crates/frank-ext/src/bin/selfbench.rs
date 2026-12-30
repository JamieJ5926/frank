#![allow(unused_crate_dependencies)]

use frank_ext::CommandReply;
use frank_ext::Extension;
use frank_ext::Host;
use frank_ext::Manifest;
use frank_ext::serve;
use serde_json::Value;
use std::fs::File;
use std::io::BufRead;
use std::io::BufReader;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Output;
use std::time::Instant;

const USAGE: &str = "usage: /selfbench <session> [--at N] [--model ID]";

struct Selfbench;

#[derive(Clone)]
struct Request {
    session: String,
    at: u64,
    model: Option<String>,
}

fn parse(args: &str) -> Option<Request> {
    let mut tokens = args.split_whitespace();
    let mut request = Request {
        session: tokens.next()?.to_owned(),
        at: 1,
        model: None,
    };
    while let Some(flag) = tokens.next() {
        let value = tokens.next()?;
        match flag {
            "--at" => request.at = value.parse().ok()?,
            "--model" => request.model = Some(value.to_owned()),
            _ => return None,
        }
    }
    Some(request)
}

fn frank_bin() -> String {
    std::env::var("FRANK_BIN").unwrap_or_else(|_| "frank".to_owned())
}

fn replay(frank: &str, request: &Request) -> std::io::Result<Output> {
    let mut command = Command::new(frank);
    command
        .arg("replay")
        .arg("--session")
        .arg(&request.session)
        .arg("--at")
        .arg(request.at.to_string());
    if let Some(model) = &request.model {
        command.arg("--model").arg(model);
    }
    command.output()
}

/// The `rep <source> <fork path>` line `frank replay` prints.
fn rep_line(stdout: &str) -> Option<&str> {
    stdout.lines().find(|line| line.starts_with("rep "))
}

fn fork_path(rep: &str) -> Option<&str> {
    rep.splitn(3, ' ').nth(2)
}

fn fork_cost(frank: &str, fork: &str) -> String {
    let first_line = File::open(fork)
        .ok()
        .and_then(|file| BufReader::new(file).lines().next())
        .and_then(Result::ok);
    let id = first_line
        .and_then(|line| serde_json::from_str::<Value>(&line).ok())
        .and_then(|json| json.get("id").and_then(Value::as_str).map(str::to_owned));
    let Some(id) = id else {
        return "unknown".to_owned();
    };
    let usage = Command::new(frank)
        .args(["usage", "--from-calls", "--session", &id, "--json"])
        .output();
    let Ok(usage) = usage else {
        return "unknown".to_owned();
    };
    serde_json::from_slice::<Value>(&usage.stdout)
        .ok()
        .and_then(|json| {
            json.pointer("/totals/cost_usd")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

fn first_stderr_line(stderr: &[u8]) -> Option<String> {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

fn exit_text(status: ExitStatus) -> String {
    status
        .code()
        .map(|code| code.to_string())
        .or_else(|| status.signal().map(|signal| format!("signal {signal}")))
        .unwrap_or_else(|| "unknown".to_owned())
}

fn text(text: String) -> CommandReply {
    CommandReply::Text { text }
}

impl Extension for Selfbench {
    fn manifest(&self) -> Manifest {
        Manifest::new("selfbench").command(
            "selfbench",
            "Replays a saved task and prints success, wall time and cost",
        )
    }

    async fn command(&self, _name: &str, args: &str, _host: Host) -> CommandReply {
        let Some(request) = parse(args) else {
            return text(USAGE.to_owned());
        };
        let frank = frank_bin();
        let started = Instant::now();
        let replayed = {
            let (frank, request) = (frank.clone(), request.clone());
            tokio::task::spawn_blocking(move || replay(&frank, &request)).await
        };
        let wall = format!("{:.1}", started.elapsed().as_secs_f64());
        let turn = format!("turn {} of {}", request.at, request.session);

        let output = match replayed
            .map_err(|error| error.to_string())
            .and_then(|run| run.map_err(|error| error.to_string()))
        {
            Ok(output) => output,
            Err(error) => {
                return text(format!(
                    "selfbench: failed (exit unknown) | wall {wall} s | cost unknown\n{turn}: {error}"
                ));
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let rep = rep_line(&stdout);
        let fork = rep.and_then(fork_path).map(str::to_owned);
        let cost = match &fork {
            Some(fork) => {
                let (frank, fork) = (frank.clone(), fork.clone());
                tokio::task::spawn_blocking(move || fork_cost(&frank, &fork))
                    .await
                    .unwrap_or_else(|_| "unknown".to_owned())
            }
            None => "unknown".to_owned(),
        };

        if output.status.success() && rep.is_some() {
            return text(format!(
                "selfbench: success | wall {wall} s | cost {cost}\n{turn}; fork {}",
                fork.as_deref().unwrap_or("none")
            ));
        }
        let exit = exit_text(output.status);
        let detail = first_stderr_line(&output.stderr)
            .map(|line| format!(": {line}"))
            .unwrap_or_default();
        text(format!(
            "selfbench: failed (exit {exit}) | wall {wall} s | cost {cost}\n{turn}{detail}"
        ))
    }
}

fn main() -> std::process::ExitCode {
    serve(Selfbench)
}

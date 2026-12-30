use anyhow::{Result, bail};

use super::{AddrCtx, Read, SchemeEntry};
use crate::jobs::{Kind, ServiceMode, command_excerpt};

pub const ENTRY: SchemeEntry = SchemeEntry {
    name: "proc",
    read: Read::Awaited(|ctx, rest| Box::pin(read(ctx, rest))),
    write: None,
    source: None,
};

/// Reads the session-owned background jobs and named services through `proc://`.
pub async fn read(ctx: &AddrCtx<'_>, rest: &str) -> Result<String> {
    let jobs = ctx
        .sources()?
        .jobs
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("proc:// requires a running tool session"))?;
    let id = rest.trim_matches('/');
    if id.is_empty() {
        let rows = jobs
            .summaries()
            .into_iter()
            .map(|job| {
                let state = if job.running { "running" } else { "finished" };
                format!(
                    "{} {} {} up {:.1}s — {}",
                    job.id,
                    kind_word(job.kind, job.mode),
                    state,
                    job.wall_secs,
                    command_excerpt(&job.command)
                )
            })
            .collect::<Vec<_>>();
        return Ok(if rows.is_empty() {
            "No background jobs or services.".to_owned()
        } else {
            rows.join("\n")
        });
    }
    if id == "." || id == ".." || id.contains('/') {
        bail!("invalid process id: {id}");
    }
    let summary = jobs
        .summaries()
        .into_iter()
        .find(|job| job.id == id)
        .ok_or_else(|| anyhow::anyhow!("background job or service not found: {id}"))?;
    let outcome = jobs.outcome(&summary.id).await?;
    let mut text = format!(
        "{} {} {} — {}",
        summary.id,
        kind_word(summary.kind, summary.mode),
        if outcome.running() {
            "running"
        } else {
            "finished"
        },
        command_excerpt(&summary.command)
    );
    if summary.kind == Kind::Service {
        text.push_str(&format!(
            "\nwrite proc://{id} sends stdin; write proc://{id}/kill stops it; \
             write proc://{id}/mode takes persist or session."
        ));
    }
    if !outcome.output.is_empty() {
        text.push('\n');
        text.push_str(&outcome.output);
    }
    Ok(text)
}

/// The word that tells a named service from a background job, with a service's lifecycle.
fn kind_word(kind: Kind, mode: Option<ServiceMode>) -> String {
    match kind {
        Kind::Job => "[job]".to_owned(),
        Kind::Service => format!(
            "[service {}]",
            mode.unwrap_or(ServiceMode::Session).as_str()
        ),
    }
}

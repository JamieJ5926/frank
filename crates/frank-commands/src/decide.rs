//! `frank decide`: prints the label a decision backend gives one message from the user, or how one
//! reply answers its message. The backend and its instructions come from `[decision]`; the scoring
//! lives in `frank_decision::tasks`, and the backend wrappers in `frank_runtime::runtime`.

use anyhow::{Result, bail};
use frank_archive::session_archive::{
    self,
    decision_calls::{self, DecisionCallRow},
};
use frank_decision::tasks;
use frank_loader::skills::{SkillLimits, SkillSource};
use frank_runtime::runtime::setup::Setup;
use frank_runtime::runtime::{
    TOOL_USE_ASK_TABLE, WorkAsk, classify_label, open_backend, open_principles_backend, work_ask,
};
use frank_settings::decision::DecisionSettings;
use frank_settings::judge::JudgeSettings;
use frank_settings::secrets::SecretsSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::tools::ToolsSettings;

/// Runs `call`, then prints one stderr line per `decision_calls` row it wrote: the label, or the
/// stage that failed, and the latency. The rows are read from the configured session archive, where
/// the backend writes them.
fn traced<T>(setup: &Setup, call: impl FnOnce() -> Result<T>) -> Result<T> {
    let (archive, before) = match (|| -> Result<(std::path::PathBuf, i64)> {
        let archive = configured_archive(setup)?;
        let before = decision_calls::last_id(&session_archive::open(
            &archive,
            decision_calls::WRITE_BUSY_TIMEOUT_MS,
        )?)
        .map_err(anyhow::Error::from)?;
        Ok((archive, before))
    })() {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("frank: the decision call's trace could not be read: {e}");
            return call();
        }
    };
    let value = call();
    let rows = session_archive::open(&archive, decision_calls::WRITE_BUSY_TIMEOUT_MS)
        .map_err(anyhow::Error::from)
        .and_then(|conn| decision_calls::since(&conn, before).map_err(anyhow::Error::from));
    match rows {
        Ok(rows) => {
            for row in &rows {
                eprintln!("{}", call_line(row));
            }
        }
        Err(error) => eprintln!("frank: the decision call's record could not be read: {error}"),
    }
    value
}

/// The session archive `sessionSearch.archivePath` names, where decision calls are recorded.
fn configured_archive(setup: &Setup) -> Result<std::path::PathBuf> {
    let search = setup.loaded.settings.get::<SessionSearchSettings>();
    Ok(session_archive::archive_path(&setup.agent_dir, search.archive_path.as_deref())?)
}

/// The stderr line for one decision call: its label, or its failed stage, and its latency.
fn call_line(row: &DecisionCallRow) -> String {
    match (&row.label, &row.error_class) {
        (Some(label), _) => format!("frank decide: label={label} latency_ms={}", row.latency_ms),
        (None, class) => format!(
            "frank decide: failed={} latency_ms={}",
            class.as_deref().unwrap_or("unknown"),
            row.latency_ms
        ),
    }
}

/// The lines `frank decide list --last N` prints: the newest `last` decision calls in the session
/// archive, one `decision_calls::line` each. The archive is the one the backend writes, found from
/// the same setting, so a call made by any process is listed here.
pub fn list(trust_override: Option<bool>, last: u32) -> Result<String> {
    let setup = Setup::load(trust_override)?;
    let archive = configured_archive(&setup)?;
    let conn = session_archive::open(&archive, decision_calls::WRITE_BUSY_TIMEOUT_MS)?;
    let rows = decision_calls::last(&conn, last)?;
    let mut lines = Vec::with_capacity(rows.len());
    for row in &rows {
        lines.push(decision_calls::line(row));
        // The input the model read, under the call it made: what the call was about.
        if let Some(excerpt) = row.excerpt.as_deref().filter(|excerpt| !excerpt.is_empty()) {
            lines.push(format!("  in: {excerpt}"));
        }
    }
    Ok(lines.join("\n"))
}

/// The label of `text`: `ask`, `acknowledgement`, `question`, `complaint`, `decision` or `other`.
pub fn classify(trust_override: Option<bool>, text: &str) -> Result<String> {
    let setup = Setup::load(trust_override)?;
    let decision = setup.loaded.settings.get::<DecisionSettings>();
    let secrets = setup.loaded.settings.get::<SecretsSettings>();
    let judge = setup.loaded.settings.get::<JudgeSettings>();
    let search = setup.loaded.settings.get::<SessionSearchSettings>();
    Ok(traced(&setup, || {
        classify_label(
            decision,
            secrets,
            search,
            judge,
            &setup.agent_dir,
            &setup.cwd,
            setup.loaded.settings.http_stream_event_max_bytes,
            text,
        )
    })?
    .to_owned())
}

/// The label of how `reply` answers `message`: `answers`, `ignores` or `partial`.
pub fn rate(trust_override: Option<bool>, message: &str, reply: &str) -> Result<String> {
    let setup = Setup::load(trust_override)?;
    let decision = setup.loaded.settings.get::<DecisionSettings>();
    let secrets = setup.loaded.settings.get::<SecretsSettings>();
    let judge = setup.loaded.settings.get::<JudgeSettings>();
    let search = setup.loaded.settings.get::<SessionSearchSettings>();
    Ok(traced(&setup, || {
        rate_label(
            decision,
            secrets,
            search,
            judge,
            &setup.agent_dir,
            &setup.cwd,
            setup.loaded.settings.http_stream_event_max_bytes,
            message,
            reply,
        )
    })?
    .to_owned())
}

/// The tool-use check's ask decision for `text`: the model reads the whole prompt, or with `keyword`
/// the word list alone. The word list bounds come from `tools.redirectMaxLines` and
/// `tools.redirectMaxWords`.
pub fn tool_use(trust_override: Option<bool>, text: &str, keyword: bool) -> Result<WorkAsk> {
    let setup = Setup::load(trust_override)?;
    let decision = setup.loaded.settings.get::<DecisionSettings>();
    let secrets = setup.loaded.settings.get::<SecretsSettings>();
    let judge = setup.loaded.settings.get::<JudgeSettings>();
    let tools = setup.loaded.settings.get::<ToolsSettings>();
    let search = setup.loaded.settings.get::<SessionSearchSettings>();
    traced(&setup, || {
        Ok(work_ask(
            decision,
            secrets,
            search,
            judge,
            &setup.agent_dir,
            &setup.cwd,
            setup.loaded.settings.http_stream_event_max_bytes,
            text,
            tools.redirect_max_lines,
            tools.redirect_max_words,
            keyword,
        ))
    })
}

/// The JSON lines `frank decide tool-use --table` prints: one object per `TOOL_USE_ASK_TABLE` row,
/// with the row's prompt and wanted answer, the word list's answer, the model's answer and the
/// model's backend error, if any.
pub fn tool_use_table(trust_override: Option<bool>) -> Result<Vec<String>> {
    let setup = Setup::load(trust_override)?;
    let decision = setup.loaded.settings.get::<DecisionSettings>();
    let secrets = setup.loaded.settings.get::<SecretsSettings>();
    let judge = setup.loaded.settings.get::<JudgeSettings>();
    let tools = setup.loaded.settings.get::<ToolsSettings>();
    let search = setup.loaded.settings.get::<SessionSearchSettings>();
    traced(&setup, || {
        TOOL_USE_ASK_TABLE
            .iter()
            .map(|&(prompt, want)| {
                let keyword = work_ask(
                    decision,
                    secrets,
                    search,
                    judge,
                    &setup.agent_dir,
                    &setup.cwd,
                    setup.loaded.settings.http_stream_event_max_bytes,
                    prompt,
                    tools.redirect_max_lines,
                    tools.redirect_max_words,
                    true,
                );
                let model = work_ask(
                    decision,
                    secrets,
                    search,
                    judge,
                    &setup.agent_dir,
                    &setup.cwd,
                    setup.loaded.settings.http_stream_event_max_bytes,
                    prompt,
                    tools.redirect_max_lines,
                    tools.redirect_max_words,
                    false,
                );
                Ok(serde_json::json!({
                    "prompt": prompt,
                    "want": want,
                    "keyword": keyword.asks,
                    "model": model.asks,
                    "backendError": model.backend_error,
                })
                .to_string())
            })
            .collect()
    })
}

/// The lines `frank decide principles` prints for `message`: `should <name>` per principle the
/// message should have loaded, with `missed` and `extra` lines when `named` or `reads` is given.
/// The principles are the `principle-*` skills in the agent skills directory, sorted by name.
pub fn principles(
    trust_override: Option<bool>,
    message: &str,
    named: Option<&str>,
    reads: Option<&str>,
) -> Result<String> {
    let setup = Setup::load(trust_override)?;
    let decision = setup.loaded.settings.get::<DecisionSettings>();
    let secrets = setup.loaded.settings.get::<SecretsSettings>();
    let judge = setup.loaded.settings.get::<JudgeSettings>();
    let sources = [SkillSource::Dir(
        setup.agent_dir.join(&setup.app.skills.dir_name),
    )];
    let limits = SkillLimits {
        name_max: setup.app.skills.max_name_length,
        description_max: setup.app.skills.max_description_length,
        file_bytes: setup.app.skills.max_file_bytes,
    };
    let (skills, diagnostics) = frank_loader::skills::load(&sources, &limits);
    if let Some(diagnostic) = diagnostics.first() {
        bail!("{}", diagnostic.message);
    }
    let mut skills: Vec<_> = skills
        .iter()
        .filter(|skill| skill.name.starts_with("principle-"))
        .collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    let leaves: Vec<tasks::PrincipleLeaf> = skills
        .iter()
        .map(|skill| tasks::PrincipleLeaf {
            name: &skill.name,
            description: &skill.description,
        })
        .collect();
    let search = setup.loaded.settings.get::<SessionSearchSettings>();
    traced(&setup, || {
        principles_lines(
            decision,
            secrets,
            search,
            judge,
            &setup.agent_dir,
            &setup.cwd,
            setup.loaded.settings.http_stream_event_max_bytes,
            message,
            named,
            reads,
            &leaves,
        )
    })
}

/// The lines `frank decide principles` prints for one message, joined by newlines.
pub fn principles_lines(
    decision: &DecisionSettings,
    secrets: &SecretsSettings,
    search: &SessionSearchSettings,
    judge: &JudgeSettings,
    agent_dir: &std::path::Path,
    cwd: &std::path::Path,
    stream_event_max_bytes: usize,
    message: &str,
    named: Option<&str>,
    reads: Option<&str>,
    leaves: &[tasks::PrincipleLeaf],
) -> anyhow::Result<String> {
    let backend = open_principles_backend(
        decision,
        secrets,
        search,
        agent_dir,
        cwd,
        stream_event_max_bytes,
        std::time::Duration::from_secs(judge.timeout_secs),
    )?;
    let yes = tasks::principles(
        &backend,
        &decision.principles_instructions,
        message,
        leaves,
        judge.threshold,
    )?;
    // What the caller does with the answer, on the row: the principles it names.
    if let Err(error) = backend.record_effect("named the principles the message should load") {
        eprintln!("frank: warning: the decision call's effect was not recorded: {error:#}");
    }
    Ok(tasks::principle_lines(leaves, &yes, named, reads).join("\n"))
}

/// The label `frank decide rate` prints for one reply to one message.
pub fn rate_label(
    decision: &DecisionSettings,
    secrets: &SecretsSettings,
    search: &SessionSearchSettings,
    judge: &JudgeSettings,
    agent_dir: &std::path::Path,
    cwd: &std::path::Path,
    stream_event_max_bytes: usize,
    message: &str,
    reply: &str,
) -> anyhow::Result<&'static str> {
    let backend = open_backend(
        decision,
        secrets,
        search,
        agent_dir,
        cwd,
        stream_event_max_bytes,
        std::time::Duration::from_secs(judge.timeout_secs),
    )?;
    let label = tasks::rate(&backend, &decision.rate_instructions, message, reply)?.label();
    // What the caller does with the answer, on the row: the rating its caller reads.
    if let Err(error) = backend.record_effect("rated how the reply answers the message") {
        eprintln!("frank: warning: the decision call's effect was not recorded: {error:#}");
    }
    Ok(label)
}

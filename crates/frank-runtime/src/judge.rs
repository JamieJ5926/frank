//! The acceptance judge: scores a report against its brief's `# Acceptance` bullets. `frank judge`
//! prints the verdicts; the settle judge records them as flag rows. The lexical check is code and
//! only chooses the question: a bullet whose command the report quotes with its output gets the
//! Decision question over the report excerpt around the quote, every other bullet gets the section
//! question over the whole report. A bullet passes when the judge's p_yes reaches
//! `judge.threshold`. Nothing here blocks or changes a lane.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use frank_archive::accounts;
use frank_judge::Mask;
use frank_judge::Judge;
use frank_settings::judge::{JudgeSettings, decision_judge};
use frank_settings::secrets::SecretsSettings;
use frank_tools_lanes::judge::{
    CatalogCheck, Unjudged, Verdict, cut_from_front, parse_acceptance, score_lines,
};
use frank_tools_web::semantic::RecordedJudge;

/// Scores the report against the brief's acceptance bullets, keeping `excerpt_chars` characters of
/// the report around each line's command for the judge. A brief with no bullets is not scored and
/// the judge is not called.
pub fn score(
    judge: &dyn Judge,
    brief: &str,
    report: &str,
    excerpt_chars: usize,
    lexical_coverage: f32,
) -> Result<Vec<Verdict>> {
    let (verdicts, unjudged) = score_lines(
        judge,
        &parse_acceptance(brief),
        report,
        excerpt_chars,
        lexical_coverage,
    );
    match unjudged.into_iter().next() {
        Some(first) => bail!("{}", first.error),
        None => Ok(verdicts),
    }
}

/// How many verdicts reach `threshold`.
pub fn passes(verdicts: &[Verdict], threshold: f32) -> usize {
    verdicts
        .iter()
        .filter(|verdict| verdict.pass(threshold))
        .count()
}

/// A settle's verdicts, the lines the judge errored on, and whether the report was cut to fit
/// `judge.max_state_chars`.
pub struct Settled {
    pub verdicts: Vec<Verdict>,
    pub unjudged: Vec<Unjudged>,
    pub cut: bool,
}

/// The session's masking rules as a judge mask: `None` when masking is off or masks nothing.
pub fn session_mask(
    config: &SecretsSettings,
    agent_dir: &Path,
    cwd: &Path,
) -> Result<Option<Mask>> {
    match crate::secrets::for_session(config, agent_dir, cwd)? {
        Some(secrets) if !secrets.is_disabled() => {
            let secrets = Arc::new(secrets);
            Ok(Some(Arc::new(move |text: &str| secrets.obfuscate(text))))
        }
        _ => Ok(None),
    }
}

/// Scores a settled lane's report with the decision judge. The report keeps its last
/// `judge.max_state_chars` characters. `None` when the brief has no acceptance bullets: no judge
/// is built and no key is read.
#[allow(clippy::too_many_arguments)]
pub fn score_settled(
    judge: &JudgeSettings,
    credentials: &JudgeSettings,
    secrets: &SecretsSettings,
    agent_dir: &Path,
    cwd: &Path,
    archive_path: Option<&str>,
    brief: &str,
    report: &str,
) -> Result<Option<Settled>> {
    let lines = parse_acceptance(brief);
    if lines.is_empty() {
        return Ok(None);
    }
    let (report, cut) = cut_from_front(report, judge.max_state_chars);
    let mask = session_mask(secrets, agent_dir, cwd)?;
    let jev = decision_judge(
        judge,
        credentials,
        Duration::from_secs(judge.timeout_secs),
        mask.clone(),
    )?;
    let (verdicts, unjudged) = score_lines(
        &RecordedJudge {
            agent_dir,
            archive_path,
            model: &judge.model,
            mask: mask.as_ref(),
            judge: &jev,
        },
        &lines,
        report,
        judge.excerpt_chars,
        judge.lexical_coverage,
    );
    Ok(Some(Settled {
        verdicts,
        unjudged,
        cut,
    }))
}

/// The flag-file rows for one settle: one tab-separated line per verdict, in the order time, lane,
/// label, sha, bullet, p_yes, pass, note. The sha is empty when `sha` is `None`. The note is the
/// route, `lexical` or `section`, with ` cut` appended when the report was cut. A line the judge
/// errored on gets a row with the word `ERR` and no p_yes; it is neither pass nor fail.
pub fn flag_rows(
    time: &str,
    lane: &str,
    label: &str,
    sha: Option<&str>,
    settled: &Settled,
    threshold: f32,
) -> Vec<String> {
    let cut = if settled.cut { " cut" } else { "" };
    let lane = tsv_cell(lane);
    let label = tsv_cell(label);
    let sha = sha.unwrap_or("");
    let bullet = |line: &str| -> String { tsv_cell(line).chars().take(160).collect() };
    let mut rows: Vec<String> = settled
        .verdicts
        .iter()
        .map(|verdict| {
            let word = if verdict.pass(threshold) {
                "PASS"
            } else {
                "FAIL"
            };
            let route = if verdict.lexical {
                "lexical"
            } else {
                "section"
            };
            format!(
                "{time}\t{lane}\t{label}\t{sha}\t{}\t{:.2}\t{word}\t{route}{cut}",
                bullet(&verdict.line),
                verdict.p_yes
            )
        })
        .collect();
    rows.extend(settled.unjudged.iter().map(|unjudged| {
        let error: String = unjudged
            .error
            .chars()
            .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
            .take(80)
            .collect();
        format!(
            "{time}\t{lane}\t{label}\t{sha}\t{}\t\tERR\tjudge error: {error}",
            bullet(&unjudged.line)
        )
    }));
    rows
}

/// A text cell of a TSV row: tabs and line breaks become spaces, so one cell stays one field.
fn tsv_cell(text: &str) -> String {
    text.chars()
        .map(|c| {
            if matches!(c, '\t' | '\n' | '\r') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// The check's row, or `None` when `judge.checkModel` is empty and the check is off. The row comes from
/// `catalog` when the caller holds the generation's, else from the catalog files, which are read only
/// when the check is on.
pub fn open_check(
    settings: &JudgeSettings,
    catalog: Option<&crate::generation::Catalog>,
    agent_dir: &Path,
    disabled: &[String],
    secrets: &SecretsSettings,
    cwd: &Path,
) -> Result<Option<CatalogCheck>> {
    if settings.check_model.is_empty() {
        return Ok(None);
    }
    let loaded;
    let catalog = match catalog {
        Some(catalog) => catalog,
        None => {
            loaded = crate::generation::Catalog::load(agent_dir)?;
            &loaded
        }
    };
    let row = catalog.find(&settings.check_model).context("judge.checkModel")?;
    accounts::refuse_if_off(&row, disabled)?;
    if row.credential_command.is_empty() {
        bail!(
            "judge.checkModel '{}' draws its key from accounts; the check needs a catalog row with its own credentialCommand",
            settings.check_model
        );
    }
    Ok(Some(CatalogCheck {
        row,
        timeout: Duration::from_secs(settings.timeout_secs.max(1)),
        secrets: crate::secrets::for_session(secrets, agent_dir, cwd)?,
    }))
}


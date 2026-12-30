//! Human and JSON rendering of a `SearchReport`.
//!
//! Lifted from `render_human` and `render_json` in
//! `crates/frank_find_not_invent/src/lib.rs` in earlier Frank (b134a9536).
use crate::curation::find::SearchReport;

const SNIPPET_MAX_CHARS: usize = 200;

pub fn render_human(report: &SearchReport) -> String {
    let mut lines = vec![
        format!("{} {}", report.contract, report.name),
        format!("class: {}", report.class.as_str()),
        format!("intent: {}", report.intent),
        "searches:".to_owned(),
    ];
    lines.extend(report.searches.iter().map(|search| format!("  {search}")));
    lines.push(format!("findings: {}", report.findings.len()));
    lines.extend(report.findings.iter().map(|finding| {
        format!(
            "{}  {}",
            finding.citation.anchor(),
            finding
                .citation
                .snippet
                .chars()
                .take(SNIPPET_MAX_CHARS)
                .collect::<String>()
        )
    }));
    lines.join("\n") + "\n"
}

pub fn render_json(report: &SearchReport) -> serde_json::Result<String> {
    serde_json::to_string_pretty(report)
}

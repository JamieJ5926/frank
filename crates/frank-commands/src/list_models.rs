//! `frank --list-models [PATTERN]`: the catalog rows, fuzzy-filtered by PATTERN, as a table of
//! provider, model, context window, max output, thinking and image support. It makes no model, network
//! or MCP call.
//! Source: pi packages/coding-agent/src/cli/list-models.ts@746d995

use std::cmp::Ordering;

use anyhow::Result;
use frank_ai::catalog::{self, ModelRow};
use frank_runtime::runtime::setup::Setup;
use frank_fmt::token_format::format_tokens;
use frank_theme::chat_theme::{self};
use frank_tui::fuzzy::fuzzy_filter;
use frank_tui::table::{self, Align};
use frank_types::InputModality;

const COLUMNS: usize = 6;
const HEADER: [&str; COLUMNS] = [
    "provider", "model", "context", "max-out", "thinking", "images",
];

/// Prints the header and one row per catalog model that matches `pattern`, sorted by provider then
/// id. A pattern that matches nothing prints one line and no table.
pub async fn run(trust_override: Option<bool>, pattern: Option<&str>) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let chat = setup.loaded.settings.get::<frank_settings::chat::ChatSettings>();
    let theme = chat_theme::theme_name(
        &setup.loaded.settings.theme,
        &chat.light_theme,
        &chat.dark_theme,
    );
    let look = chat_theme::resolve_chat(theme, &setup.agent_dir)
        .or_else(|_| chat_theme::default_look())?;
    let loaded = catalog::load_lenient(&setup.agent_dir)?;
    loaded.warn();
    let mut selected: Vec<&ModelRow> = loaded.rows.iter().collect();
    if let Some(pattern) = pattern {
        selected = fuzzy_filter(&selected, pattern, |row| {
            format!("{} {}", row.model.provider, row.model.id)
        });
        if selected.is_empty() {
            println!("No models matching \"{pattern}\"");
            return Ok(());
        }
    }
    selected.sort_by(|a, b| {
        locale_compare(&a.model.provider, &b.model.provider)
            .then_with(|| locale_compare(&a.model.id, &b.model.id))
    });
    let mut table = vec![HEADER.map(str::to_owned).to_vec()];
    table.extend(selected.iter().copied().map(|row| cells(row, &look)));
    for line in table::lines(&table, &[Align::Left; COLUMNS]) {
        println!("{line}");
    }
    Ok(())
}

/// Case-insensitive on letters, so `a-lower` sorts before `B-upper`, and a case-insensitive tie
/// puts the lowercase form first, so `a` sorts before `A`. This compares code points, not ICU
/// collation; see the `--list-models` bullet under `Deviations from pi` in docs/usage.md.
fn locale_compare(a: &str, b: &str) -> Ordering {
    a.chars()
        .flat_map(char::to_lowercase)
        .cmp(b.chars().flat_map(char::to_lowercase))
        .then_with(|| b.cmp(a))
}

fn cells(row: &ModelRow, look: &chat_theme::Look) -> Vec<String> {
    let model = &row.model;
    vec![
        model.provider.clone(),
        model.id.clone(),
        tokens_cell(model.context_window, look),
        tokens_cell(model.max_tokens, look),
        yes_no(model.reasoning).to_owned(),
        yes_no(model.input.contains(&InputModality::Image)).to_owned(),
    ]
}

fn tokens_cell(tokens: Option<u32>, look: &chat_theme::Look) -> String {
    tokens.map_or_else(
        || "-".to_owned(),
        |n| format_tokens(u64::from(n), &chat_theme::task_token_format(look)),
    )
}

fn yes_no(flag: bool) -> &'static str {
    if flag { "yes" } else { "no" }
}

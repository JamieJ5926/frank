//! v2's settings registry as old Frank's Settings tab rows, and an edit routed back through v2's
//! own writer: the `settings::save_scope` call `/settings` makes, on the chat's global settings
//! file. A key whose value is a table or a masked credential is published read-only, so the tab
//! never writes a shape its row cannot show.

use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use frank_config::meta::{Apply, SettingTy};
use frank_sidebar::{LiveRow, publish_settings, register_live_apply};
use frank_panel_wire::SettingView;

use super::super::Ui;

/// The rows last published. v2's listing reloads only when its own tab turns, so a saved value would
/// otherwise be overwritten by the stale document on the next paint, and the tab patches its own
/// cache with the value it just wrote.
static LAST: LazyLock<Mutex<Vec<LiveRow>>> = LazyLock::new(|| Mutex::new(Vec::new()));

pub(super) fn publish(ui: &Ui<'_>, ids: &[String]) {
    let Some(rows) = ui
        .document
        .as_ref()
        .and_then(|document| document.settings.as_ref())
    else {
        return;
    };
    let who = frank_settings::who_user("chat-settings", ui.chat.session_id().as_deref());
    register(ui.agent_dir, &who);
    let path = ui.agent_dir.join(frank_settings::FILE).display().to_string();
    let live = curated_rows(rows, ids, &path, true);
    let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if *last == live {
        return;
    }
    *last = live.clone();
    publish_settings(live);
}

/// The rows the Settings tab lists, in `ids` order: the registry row of each id, skipping an id with
/// no row. `editable` is the caller's answer for the whole tab; a credential or a non-scalar key is
/// never editable.
pub(crate) fn curated_rows(
    rows: &[SettingView],
    ids: &[String],
    path: &str,
    editable: bool,
) -> Vec<LiveRow> {
    ids.iter()
        .filter_map(|id| rows.iter().find(|row| row.id == *id))
        .map(|row| LiveRow {
            id: row.id.clone(),
            group: row.category.clone(),
            value: shown_value(row),
            source: row.source.label().into_owned(),
            path: path.to_owned(),
            editable: editable && !row.credential && scalar(row.id.as_str()),
            restart: frank_settings::lookup(row.id.as_str())
                .is_some_and(|meta| meta.apply == Apply::NewProcess),
            doc: row.doc.clone(),
            default: (!row.credential).then(|| row.default.clone()),
        })
        .collect()
}

/// The value a row shows. A list reads `["a","b"]`, the shape the mockup draws; the registry's value of a
/// list is its items joined by commas.
fn shown_value(row: &SettingView) -> String {
    match frank_settings::lookup(row.id.as_str()).map(|meta| meta.ty) {
        Some(SettingTy::List(_)) => {
            let items: Vec<String> = row
                .value
                .split(',')
                .filter(|item| !item.is_empty())
                .map(|item| format!("\"{item}\""))
                .collect();
            format!("[{}]", items.join(","))
        }
        _ => row.value.clone(),
    }
}

/// Registers the tab's live-apply hook, aimed at the global settings file as `Setup::load` resolves it
/// for this chat, and naming `who` as the maker of each write. A later registration replaces this one,
/// so each publish re-registers with the chat's current session. The tab calls it with a key id and
/// the typed text, and shows its result as the save status.
fn register(agent_dir: &Path, who: &str) {
    let file = agent_dir.join(frank_settings::FILE);
    let who = who.to_owned();
    register_live_apply(Arc::new(move |id, text| write(&file, id, text, &who)));
}

/// Whether a key holds one value the tab can edit as text.
fn scalar(id: &str) -> bool {
    match frank_settings::lookup(id).map(|meta| meta.ty) {
        Some(
            SettingTy::Bool | SettingTy::Int | SettingTy::Float | SettingTy::Str | SettingTy::Path,
        )
        | Some(SettingTy::Enum(_) | SettingTy::Themes) => true,
        Some(SettingTy::List(_) | SettingTy::Table(_)) | None => false,
    }
}

/// Writes one key into the global settings file through v2's writer. `save_scope` validates the
/// whole layer before it writes, so a value of the wrong type or outside an enum's set writes
/// nothing and its error is the status line.
fn write(file: &Path, id: &str, text: &str, who: &str) -> Result<String, String> {
    let Some(meta) = frank_settings::lookup(id) else {
        return Err(format!("{id} is not a settings key"));
    };
    let text = text.trim();
    let mut edit = frank_settings::Edit::new();
    match meta.ty {
        SettingTy::Bool => edit.set(
            meta.id,
            text.parse::<bool>()
                .map_err(|_| format!("{text:?} is not true or false"))?,
        ),
        SettingTy::Int => edit.set(
            meta.id,
            text.parse::<i64>()
                .map_err(|_| format!("{text:?} is not a whole number"))?,
        ),
        SettingTy::Float => edit.set(
            meta.id,
            text.parse::<f64>()
                .map_err(|_| format!("{text:?} is not a number"))?,
        ),
        SettingTy::Str | SettingTy::Path | SettingTy::Enum(_) | SettingTy::Themes => {
            edit.set(meta.id, text.to_owned())
        }
        SettingTy::List(_) | SettingTy::Table(_) => {
            return Err(format!("{id} holds a table: edit it in {}", file.display()));
        }
    }
    frank_settings::save_scope_by(file, &edit, who).map_err(|error| format!("{error:#}"))?;
    Ok(format!("{} set to {text}", meta.id))
}

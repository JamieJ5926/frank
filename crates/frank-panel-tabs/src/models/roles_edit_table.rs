//! Column widths, cell clipping and the role editor's state for the Models tab. Lifts old Frank
//! `ui/tabs/models_roles_edit_table.rs` (widths, ellipsis clipping) and its view's edit mode, cut to
//! the single Model column Frank v2 draws. The editor takes the chat keymap's commands, where Send
//! confirms and Interrupt cancels, as the chat's overlays do.

use std::sync::{Mutex, MutexGuard};

use frank_tui::utils::{truncate_plain, visible_width};
use frank_panel_wire::{CellOwner, FileRowKind, ModelRowView, ModelsInfo};

/// The model table's column widths in cells, header included. A cell wider than its column is cut
/// with an ellipsis, so a narrow panel never overflows a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Columns {
    pub provider: usize,
    pub model: usize,
    pub window: usize,
    pub usage: usize,
}

/// The widths the tab draws with, sized so the full table fits the default docked panel body of
/// 44 cells, which a file row and a model row with its token column both fill. The `WINDOW` and `TOKENS` headers need six cells
/// each. A narrower body clips each cell with an ellipsis in the painter's `clip_row`.
pub const COLUMNS: Columns = Columns {
    provider: 10,
    model: 14,
    window: 6,
    usage: 6,
};

/// The role table's ROLE and MODEL column widths. Look-changing floors: moving them changes the table. Not config unless the user asks.
pub const ROLE_COLUMN: usize = 12;
pub const ROLE_MODEL_COLUMN: usize = 20;

/// The file rows' columns: name, model, fallbacks, thinking and width. With the two-cell cursor
/// marker and the four one-cell gaps, a file row and its header are `BODY_COLUMNS` (44) cells. The
/// THINK column holds the longest level name (`minimal`, seven cells); all seven level names joined
/// need 37, which does not fit the body, so the strip draws only the current level.
pub const FILE_NAME_COLUMN: usize = 8;
pub const FILE_MODEL_COLUMN: usize = 10;
pub const FILE_FALLBACKS_COLUMN: usize = 8;
pub const FILE_THINKING_COLUMN: usize = 7;
pub const FILE_WIDTH_COLUMN: usize = 5;

/// The default docked panel body in cells, which every table row fits. A failed save wraps its text
/// to it so no cause is cut off.
pub const BODY_COLUMNS: usize = 44;

/// Width of the column the `HOME` marker sits in, so the model rows line up under the header.
pub const MARKER_COLUMN: usize = 4;

/// `text` cut to `width` cells, ending in `…` when anything was dropped.
pub fn clip(text: &str, width: usize) -> String {
    truncate_plain(text, width, "…")
}

/// `text` split into rows of at most `width` cells, breaking inside a word only when it is wider
/// than a row.
///
/// This is a second copy of text wrap because `wrap_text_with_ansi` changes newline and
/// empty-input behaviour, and the models error rows must keep this look. The owner row is in this
/// crate's owner table.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    for word in text.split_whitespace() {
        let mut word = word;
        loop {
            let gap = usize::from(!row.is_empty());
            if visible_width(&row) + gap + visible_width(word) <= width {
                if gap == 1 {
                    row.push(' ');
                }
                row.push_str(word);
                break;
            }
            if !row.is_empty() {
                rows.push(std::mem::take(&mut row));
                continue;
            }
            let mut used = 0;
            let mut cut = 0;
            for (at, ch) in word.char_indices() {
                let cells = visible_width(ch.encode_utf8(&mut [0u8; 4]));
                if used + cells > width && cut > 0 {
                    break;
                }
                used += cells;
                cut = at + ch.len_utf8();
            }
            rows.push(word[..cut].to_owned());
            word = &word[cut..];
            if word.is_empty() {
                break;
            }
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    rows
}

/// `text` clipped to `width` and padded on the right, so columns line up.
pub fn cell(text: &str, width: usize) -> String {
    let clipped = clip(text, width);
    let pad = width.saturating_sub(visible_width(&clipped));
    format!("{clipped}{}", " ".repeat(pad))
}

/// `text` clipped to `width` and padded on the left, for a right-aligned number.
pub fn number(text: &str, width: usize) -> String {
    let clipped = clip(text, width);
    let pad = width.saturating_sub(visible_width(&clipped));
    format!("{}{clipped}", " ".repeat(pad))
}

/// `provider/id`, the form a catalog pick is stored in.
pub fn catalog_value(row: &ModelRowView) -> String {
    format!("{}/{}", row.provider, row.id)
}

/// The Models tab's cursor and pick. The cursor walks one list: the `modelRoles` rows, then the
/// file rows. The pick walks the catalog while an edit is open.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Editor {
    pub cursor: usize,
    pub pick: usize,
    pub editing: bool,
    /// A save that failed, drawn under the table until the next edit opens.
    pub error: Option<String>,
}

impl Editor {
    pub const fn new() -> Self {
        Self {
            cursor: 0,
            pick: 0,
            editing: false,
            error: None,
        }
    }

    /// Keeps the cursor on a row of a list `count` rows long, so a list that shrank leaves the
    /// cursor on its last row.
    pub fn settle(&mut self, count: usize) {
        self.cursor = self.cursor.min(count.saturating_sub(1));
    }

    /// Opens the pick. A new edit replaces the last failure, so the error clears here.
    pub fn open(&mut self) {
        self.editing = true;
        self.error = None;
    }

    /// Drops the edit and keeps no draft, so a tab switch leaves nothing half applied.
    pub fn close(&mut self) {
        self.editing = false;
        self.pick = 0;
    }

    /// Walks the catalog pick, wrapping.
    pub fn step(&mut self, delta: isize, count: usize) {
        if count == 0 {
            self.pick = 0;
            return;
        }
        self.pick = (self.pick as isize + delta).rem_euclid(count as isize) as usize;
    }
}

/// The editor's state, one per process. The panel paints from it and the chat's key handler moves it.
/// old Frank kept its role view in a `Mutex` the same way; the alternative is threading a field
/// through `TabSource`, which every other tab would carry unused.
static EDITOR: Mutex<Editor> = Mutex::new(Editor::new());

pub fn editor() -> MutexGuard<'static, Editor> {
    EDITOR
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One command from the chat keymap. The chat maps its rebindable row and send keys onto these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Walks to the next row, or to the next catalog row while the pick is open.
    Next,
    /// Walks to the previous row, or to the previous catalog row while the pick is open.
    Prev,
    /// Opens the pick on the row's model, or on the open pick saves the row and closes it.
    Confirm,
    /// Closes an open pick and keeps nothing.
    Cancel,
}

/// A confirmed pick on a file row: the file that owns the value gets the new model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEdit {
    pub kind: FileRowKind,
    pub name: String,
    pub owner: CellOwner,
    pub model: String,
}

/// What one command did to the Models tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    /// The cursor moved, the pick opened or the pick closed. Repaint only.
    Moved,
    /// Confirm on the open pick over a `modelRoles` row: write this row through `frank_settings`.
    Save { role: String, model: String },
    /// Confirm on the open pick over a file row: write this value to the file that owns it.
    SaveFile(FileEdit),
    /// The cursor named no row when a pick was confirmed. Never reached through a settled cursor,
    /// so it names a broken invariant rather than a user error.
    Failed(String),
}

/// The Models tab's commands, which the chat's keymap supplies, so a rebound key moves the tab too.
/// Next and Prev walk the combined rows and move the pick. Confirm opens the pick on the row's
/// current model, and on the open pick it returns the write for that row. Cancel closes the pick
/// without writing. A tab switch calls `editor().close()`, so nothing half edited crosses tabs.
pub fn handle_key(models: &ModelsInfo, command: Command) -> Key {
    let mut editor = editor();
    let rows = models.roles.len() + models.files.len();
    editor.settle(rows);
    if editor.editing {
        match command {
            Command::Next => editor.step(1, models.models.len()),
            Command::Prev => editor.step(-1, models.models.len()),
            Command::Confirm => {
                let cursor = editor.cursor;
                let model = models.models.get(editor.pick).map(catalog_value);
                editor.close();
                return match model {
                    Some(model) => save(models, cursor, model),
                    None => Key::Moved,
                };
            }
            Command::Cancel => editor.close(),
        }
        return Key::Moved;
    }
    match command {
        Command::Next | Command::Prev => {
            if rows > 0 {
                let delta = if command == Command::Prev { -1 } else { 1 };
                editor.cursor = (editor.cursor as isize + delta).rem_euclid(rows as isize) as usize;
            }
        }
        Command::Confirm => {
            if rows == 0 {
                return Key::Moved;
            }
            let current = current_model(models, editor.cursor);
            editor.pick = current
                .and_then(|model| {
                    models
                        .models
                        .iter()
                        .position(|row| model == row.id || model == catalog_value(row))
                })
                .unwrap_or(0);
            editor.open();
        }
        Command::Cancel => {}
    }
    Key::Moved
}

/// The model the row under `cursor` holds now, from a `modelRoles` row or a file row.
fn current_model(models: &ModelsInfo, cursor: usize) -> Option<String> {
    if let Some(role) = models.roles.get(cursor) {
        return role.model.clone();
    }
    models
        .files
        .get(cursor - models.roles.len())
        .and_then(|row| row.model.as_ref())
        .map(|held| held.value.clone())
}

/// The write a confirmed pick makes: a `modelRoles` row, or the file that owns a file row's value.
fn save(models: &ModelsInfo, cursor: usize, model: String) -> Key {
    if let Some(role) = models.roles.get(cursor) {
        return Key::Save {
            role: role.role.clone(),
            model,
        };
    }
    let Some(row) = models.files.get(cursor - models.roles.len()) else {
        return Key::Failed(format!("no row at cursor {cursor}"));
    };
    let owner = row
        .model
        .as_ref()
        .map_or_else(|| default_owner(row.kind), |held| held.owner);
    Key::SaveFile(FileEdit {
        kind: row.kind,
        name: row.name.clone(),
        owner,
        model,
    })
}

/// The file a file row writes while it holds no value yet: a role's `role.toml`, a playbook's file.
fn default_owner(kind: FileRowKind) -> CellOwner {
    match kind {
        FileRowKind::Role => CellOwner::RoleToml,
        FileRowKind::Playbook => CellOwner::Playbook,
    }
}

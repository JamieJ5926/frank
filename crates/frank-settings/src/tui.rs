use super::*;

/// The terminal UI settings, from the `[tui]` settings table. The chat's own preferences are the
/// `[chat]` table; this one holds the keys that change how the chat takes keys.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TuiSettings {
    /// Vim modal editing of the chat input. Off starts every draft in Insert mode, where every
    /// printable key types.
    pub vim_mode: bool,
    /// Largest run of plain characters, in bytes, that arrives without bracketed paste and that the
    /// reader joins into one paste. `0` sends every key on its own.
    pub key_burst_max_bytes: usize,
    /// A paste with more lines than this collapses to a `+N lines` marker.
    pub paste_marker_lines: usize,
    /// A paste with more characters than this collapses to a `N chars` marker, and a typed burst
    /// longer than this becomes one paste.
    pub paste_marker_chars: usize,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "tui.vimMode",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Vim modal editing of the chat input. `false` types every printable key. `true` starts the draft in Insert mode, Escape moves to Normal mode, and the draft border names the mode: `INSERT`, `NORMAL` or `VISUAL`. Normal mode moves with `h` `j` `k` `l` `w` `b` `e` `0` `$`, edits with `i` `a` `I` `A` `o` `O` `x` `dd` `dw` `cw` `u` and puts with `p`, and `v` starts a Visual selection that `y` copies, `d` deletes and Escape cancels. A half-typed command and any Visual selection take Escape first; a quiet Normal mode hands it to the chat, so Escape still interrupts a running reply. `ctrl`-chords, `Enter` and `Tab` keep their binding in every mode, so `Enter` still sends from Normal mode. The keys are [Vim editing mode](usage.md#vim-editing-mode).",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tui.keyBurstMaxBytes",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "16777216",
        doc: "Largest run of plain characters, in bytes, that arrives without bracketed paste and that the reader joins into one paste. A run of more than `tui.pasteMarkerChars` characters (the paste marker size) becomes one paste; a shorter run is sent key by key as typed. A run ends once it holds this many bytes, and the next keys start another run. `0` sends every key on its own.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tui.pasteMarkerLines",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "10",
        doc: "A paste with more lines than this collapses to a `[paste #N +M lines]` marker in the draft. The full text is kept and sent with the message. `0` turns this axis off.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tui.pasteMarkerChars",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "1000",
        doc: "A paste with more characters than this collapses to a `[paste #N M chars]` marker in the draft. A typed burst longer than this becomes one paste, as `tui.keyBurstMaxBytes` describes. `0` turns the character marker off, so a burst stays key by key.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "tui.vimMode" => settings.get::<TuiSettings>().vim_mode.to_string(),
        "tui.keyBurstMaxBytes" => settings
            .get::<TuiSettings>()
            .key_burst_max_bytes
            .to_string(),
        "tui.pasteMarkerLines" => settings.get::<TuiSettings>().paste_marker_lines.to_string(),
        "tui.pasteMarkerChars" => settings.get::<TuiSettings>().paste_marker_chars.to_string(),
        _ => return None,
    })
}

impl Group for TuiSettings {
    type Doc = Settings;
    const KEY: &'static str = "tui";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Vim modal editing of the chat input. Escape leaves Insert mode for Normal; a quiet Normal mode's
# Escape still interrupts a running reply.
vimMode = false
# Largest run of plain characters, in bytes, that arrives without bracketed paste and that the reader
# joins into one paste. `0` sends every key on its own.
keyBurstMaxBytes = 16777216
# A paste with more lines than this collapses to a paste marker in the draft.
pasteMarkerLines = 10
# A paste with more characters than this collapses to a paste marker, and a typed burst longer than
# this becomes one paste.
pasteMarkerChars = 1000
"#;
}

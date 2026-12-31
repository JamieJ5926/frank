//! The Theme tab: the loaded look's colour slots, each with a swatch, its theme-file key, the
//! loaded value and what the colour paints.

use frank_tui::mermaid::ansi::ColorMode;
use frank_tui_chat::chat::palette::terminal_colour;

use crate::models::roles_edit_table::clip;

use super::*;

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed("theme"),
    title: Title::Themed(title),
    rows,
};

/// What a key does in the Theme tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabKey {
    /// Switches to the next theme file in `theme_names`.
    Next,
    /// Re-reads the selected theme file from disk.
    Reread,
}

/// What the Theme tab makes of the key `key`, or `None` when the tab does not take it.
pub fn tab_key(key: char) -> Option<TabKey> {
    match key {
        't' => Some(TabKey::Next),
        'r' => Some(TabKey::Reread),
        _ => None,
    }
}

/// One colour slot: the group heading it lists under, its theme-file key, what it paints, and how
/// to read its swatch colour and loaded value from the look.
struct Slot {
    group: &'static str,
    key: &'static str,
    paints: &'static str,
    read: fn(&Look, ColorMode) -> (Color, String),
}

/// A palette index's swatch and value text.
fn index(value: u8) -> (Color, String) {
    (Color::Indexed(value), value.to_string())
}

/// The colour slots the panel and chat draw with, in the order the Theme tab lists them, grouped
/// by what they colour. Every key is a real chat theme key (`assets/themes/default.toml`).
const SLOTS: &[Slot] = &[
    Slot {
        group: "text",
        key: "panelBody",
        paints: "body text, messages",
        read: |look, _| index(look.panel_body),
    },
    Slot {
        group: "text",
        key: "panelValue",
        paints: "names and strong values",
        read: |look, _| index(look.panel_value),
    },
    Slot {
        group: "text",
        key: "panelLabel",
        paints: "labels, secondary text",
        read: |look, _| index(look.panel_label),
    },
    Slot {
        group: "text",
        key: "panelTabDim",
        paints: "faint text, idle tabs, hints",
        read: |look, _| index(look.panel_tab_dim),
    },
    Slot {
        group: "chrome",
        key: "panelBg",
        paints: "panel background",
        read: |look, mode| {
            let colour = look.panel_bg;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "chrome",
        key: "panelTitle",
        paints: "section titles",
        read: |look, _| index(look.panel_title),
    },
    Slot {
        group: "chrome",
        key: "panelBorder",
        paints: "rules",
        read: |look, _| index(look.panel_border),
    },
    Slot {
        group: "chrome",
        key: "focusAccent",
        paints: "active tab mark, focused field",
        read: |look, _| index(look.focus_accent),
    },
    Slot {
        group: "chrome",
        key: "panelTabSelected",
        paints: "active tab name",
        read: |look, _| index(look.panel_tab_selected),
    },
    Slot {
        group: "chrome",
        key: "selectionBg",
        paints: "selected row background",
        read: |look, _| index(look.selection_bg),
    },
    Slot {
        group: "chrome",
        key: "selectionFg",
        paints: "selected row mark",
        read: |look, _| index(look.selection_fg),
    },
    Slot {
        group: "chrome",
        key: "panelKey",
        paints: "key hints",
        read: |look, mode| {
            let colour = look.panel_key;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "chrome",
        key: "panelEdited",
        paints: "edited-value marker",
        read: |look, mode| {
            let colour = look.panel_edited;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "status",
        key: "statusRequest",
        paints: "request sent, no token yet",
        read: |look, mode| {
            let colour = look.status_request;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "status",
        key: "statusStream",
        paints: "streaming a reply, tok/s",
        read: |look, mode| {
            let colour = look.status_stream;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "status",
        key: "statusTool",
        paints: "running a tool",
        read: |look, mode| {
            let colour = look.status_tool;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "status",
        key: "statusWait",
        paints: "waiting on children or a slot",
        read: |look, mode| {
            let colour = look.status_wait;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "status",
        key: "statusIdle",
        paints: "idle",
        read: |look, mode| {
            let colour = look.status_idle;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "status",
        key: "statusQueue",
        paints: "queued",
        read: |look, mode| {
            let colour = look.status_queue;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "status",
        key: "statusGate",
        paints: "in the gate",
        read: |look, mode| {
            let colour = look.status_gate;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "status",
        key: "statusDone",
        paints: "done",
        read: |look, mode| {
            let colour = look.status_done;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "status",
        key: "statusFail",
        paints: "failed, with the error word",
        read: |look, mode| {
            let colour = look.status_fail;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "status",
        key: "statusStall",
        paints: "stalled",
        read: |look, mode| {
            let colour = look.status_stall;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "role",
        key: "roleFrank",
        paints: "unit / lead seat",
        read: |look, _| index(look.role_frank),
    },
    Slot {
        group: "role",
        key: "rolePlanner",
        paints: "planner seat",
        read: |look, _| index(look.role_planner),
    },
    Slot {
        group: "role",
        key: "roleImplementer",
        paints: "implementer seat",
        read: |look, _| index(look.role_implementer),
    },
    Slot {
        group: "role",
        key: "roleExplorer",
        paints: "explorer seat",
        read: |look, _| index(look.role_explorer),
    },
    Slot {
        group: "role",
        key: "roleReviewer",
        paints: "reviewer seat",
        read: |look, _| index(look.role_reviewer),
    },
    Slot {
        group: "role",
        key: "roleDesigner",
        paints: "designer seat",
        read: |look, _| index(look.role_designer),
    },
    Slot {
        group: "role",
        key: "roleResearcher",
        paints: "researcher seat",
        read: |look, _| index(look.role_researcher),
    },
    Slot {
        group: "role",
        key: "roleWatcher",
        paints: "watcher and other seats",
        read: |look, _| index(look.role_watcher),
    },
    Slot {
        group: "meter",
        key: "meterOk",
        paints: "bar under 60%",
        read: |look, mode| {
            let colour = look.meter_ok;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "meter",
        key: "meterWarm",
        paints: "bar from 60%",
        read: |look, mode| {
            let colour = look.meter_warm;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "meter",
        key: "meterHot",
        paints: "bar from 85%",
        read: |look, mode| {
            let colour = look.meter_hot;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "meter",
        key: "meterCool",
        paints: "history graph, share bars",
        read: |look, mode| {
            let colour = look.meter_cool;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "meter",
        key: "meterRemainder",
        paints: "unfilled bar track",
        read: |look, mode| {
            let colour = look.meter_remainder;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "provider",
        key: "providerAnthropic",
        paints: "Claude accounts",
        read: |look, mode| {
            let colour = look.provider_anthropic;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "provider",
        key: "providerOpenai",
        paints: "ChatGPT / OpenAI accounts",
        read: |look, mode| {
            let colour = look.provider_openai;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "provider",
        key: "providerOpencode",
        paints: "OpenCode Go accounts",
        read: |look, mode| {
            let colour = look.provider_opencode;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "provider",
        key: "providerOpenrouter",
        paints: "OpenRouter balance",
        read: |look, mode| {
            let colour = look.provider_openrouter;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "device",
        key: "deviceLocal",
        paints: "this Mac",
        read: |look, mode| {
            let colour = look.device_local;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "device",
        key: "devicePeer1",
        paints: "first peer",
        read: |look, mode| {
            let colour = look.device_peer1;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
    Slot {
        group: "device",
        key: "devicePeer2",
        paints: "second peer",
        read: |look, mode| {
            let colour = look.device_peer2;
            (terminal_colour(colour, mode), format!("{colour:?}"))
        },
    },
];

fn title(_look: &PanelLook) -> String {
    "Theme".to_owned()
}

/// Cells a slot row gives its key.
const KEY_WIDTH: usize = 20;
/// Cells a slot row gives its loaded value.
const VALUE_WIDTH: usize = 10;

/// The Theme tab: a header line with the theme's name, the slot count and the `t` and `r` hints,
/// ruled out to the tab's width, the theme file on line 2, then one row per colour slot: its swatch,
/// key, loaded value (`unset` or `bad value` where the user file gives none) and what it paints.
pub fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    tab_rows(source, true)
}

/// The same rows for a host that binds neither `t` nor `r`: the header names the theme and the slot
/// count when they fit, else the theme's name, else neither.
pub fn rows_without_key_hints(source: &TabSource<'_>) -> Vec<Line<'static>> {
    tab_rows(source, false)
}

fn tab_rows(source: &TabSource<'_>, keys: bool) -> Vec<Line<'static>> {
    let TabSource {
        look,
        width,
        theme_path,
        theme_name,
        ..
    } = *source;
    let mode = ColorMode::Truecolor;
    let values: Vec<(Color, String)> = SLOTS
        .iter()
        .map(|slot| (slot.read)(&look.theme, mode))
        .collect();
    // The 4 is the swatch with a space on each side.
    let room = usize::from(width).saturating_sub(4 + KEY_WIDTH + VALUE_WIDTH);
    let body = Style::default().fg(Color::Indexed(look.theme.panel_body));
    let label = Style::default().fg(Color::Indexed(look.theme.panel_label));
    let value_style = Style::default().fg(Color::Indexed(look.theme.panel_value));
    let name = theme_name.unwrap_or("-");
    let counted = format!("{name} · {} slots", SLOTS.len());
    let fits = |summary: &str| "THEME".len() + 2 + summary.chars().count() <= usize::from(width);
    // The first of these that fits after "THEME" and its two spaces, widest first.
    let summary = if keys {
        [
            (counted.as_str(), "t switches file · r reads it again"),
            (counted.as_str(), "t switch · r reread"),
            (counted.as_str(), "t file · r read"),
            (name, "t switch · r reread"),
            (name, "t file · r read"),
        ]
        .into_iter()
        .map(|(head, hints)| format!("{head} · {hints}"))
        .find(|summary| fits(summary))
        .unwrap_or_else(|| "t file · r read".to_owned())
    } else {
        [counted.as_str(), name]
            .into_iter()
            .find(|summary| fits(summary))
            .unwrap_or_default()
            .to_owned()
    };
    let title = Style::default()
        .fg(Color::Indexed(look.theme.panel_title))
        .add_modifier(look.column_header_style);
    let border = Style::default().fg(Color::Indexed(look.theme.panel_border));
    let lead = "THEME".len() + 2 + summary.chars().count() + 1;
    let mut rows = vec![
        Line::from(vec![
            Span::styled("THEME", title),
            Span::styled("  ", body),
            Span::styled(summary, label),
            Span::styled(" ", body),
            Span::styled("─".repeat(usize::from(width).saturating_sub(lead)), border),
        ]),
        Line::styled(
            clip(
                &theme_path.map_or_else(|| "-".to_owned(), |path| path.display().to_string()),
                usize::from(width),
            ),
            label,
        ),
    ];
    let mut group = "";
    for (slot, (colour, value)) in SLOTS.iter().zip(values) {
        if slot.group != group {
            group = slot.group;
            rows.push(heading(look, group));
        }
        rows.push(Line::from(vec![
            Span::raw(" "),
            Span::styled("██", Style::default().fg(colour)),
            Span::raw(" "),
            Span::styled(format!("{:<KEY_WIDTH$}", slot.key), label),
            Span::styled(
                format!(
                    "{:<VALUE_WIDTH$}",
                    look.theme.slot_fault(slot.key).unwrap_or(&value)
                ),
                value_style,
            ),
            Span::styled(clip(slot.paints, room), body),
        ]));
    }
    rows
}

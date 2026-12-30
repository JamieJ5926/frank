use std::collections::{HashMap, HashSet};

use super::{FlatNode, Rgb, ToolCall, TreeEntry, TreeEntryKind, TreeList, TreeStyle, fill};
use crate::keybindings::{get_keybindings, key_text};
use crate::utils::{fill_template, truncate_to_width, visible_width};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

impl TreeList {
    /// The list rows: a window of the filtered entries, then the counter row. The window is the
    /// style's `height_percent` of `max_rows`, never fewer than `min_rows` and never more than
    /// `max_rows`, and never shorter than one row, so the cursor row always shows. A row wider than
    /// `width` ends in the style's `more_marker`, and the selected row's background runs to `width`.
    pub fn render_within(&self, width: usize, max_rows: usize) -> Vec<String> {
        let style = &self.style;
        let muted = style.colours.muted;
        if self.filtered.is_empty() {
            return vec![
                self.fit(
                    &paint(
                        muted,
                        &format!("{}{}", style.unselected_prefix, style.empty_text),
                    ),
                    width,
                    false,
                ),
                self.fit(
                    &paint(
                        muted,
                        &format!(
                            "{}{}{}",
                            style.unselected_prefix,
                            fill(&style.counter_template, &["0", "0"]),
                            style.status_label(self.filter)
                        ),
                    ),
                    width,
                    false,
                ),
            ];
        }

        let tree = VisibleTree::new(self);
        let max = (max_rows.saturating_mul(style.height_percent) / 100)
            .max(style.min_rows)
            .min(max_rows)
            .max(1);
        self.page.set(max);
        let start = self
            .selected
            .saturating_sub(max / 2)
            .min(self.filtered.len().saturating_sub(max));
        let end = (start + max).min(self.filtered.len());

        let mut lines = Vec::new();
        for position in start..end {
            let node = &self.flat[self.filtered[position]];
            let selected = position == self.selected;
            let row = self.row(node, selected, &tree);
            lines.push(self.fit(&row, width, selected));
        }
        lines.push(self.fit(
            &paint(
                muted,
                &format!(
                    "{}{}{}",
                    style.unselected_prefix,
                    fill(
                        &style.counter_template,
                        &[
                            &(self.selected + 1).to_string(),
                            &self.filtered.len().to_string()
                        ],
                    ),
                    style.status_label(self.filter)
                ),
            ),
            width,
            false,
        ));
        lines
    }

    /// `row` cut to `width` with the style's `more_marker` where it was cut. A selected row's
    /// marker keeps the selection background and the row is padded with it to `width`.
    fn fit(&self, row: &str, width: usize, selected: bool) -> String {
        let bg = self.style.colours.selected_bg.filter(|_| selected);
        let marker = paint_bg(bg, &self.style.more_marker);
        let cut = truncate_to_width(row, width, &marker, false);
        match bg {
            Some(_) => {
                let gap = width.saturating_sub(visible_width(&cut));
                format!("{cut}{}", paint_bg(bg, &" ".repeat(gap)))
            }
            None => cut,
        }
    }

    /// The title, key hints, search line and rule above the list. A row whose theme key is empty is left out.
    fn header(&self, width: usize) -> Vec<String> {
        let style = &self.style;
        let colours = &style.colours;
        let mut rows = Vec::new();
        if !style.title.is_empty() {
            let title = format!("\x1b[1m{}\x1b[22m", paint(colours.accent, &style.title));
            rows.push(self.fit(&format!("{}{title}", style.unselected_prefix), width, false));
        }
        if !style.help_template.is_empty() {
            let key = |id: &str| {
                get_keybindings()
                    .get_keys(id)
                    .first()
                    .map(|key| key_text(key))
                    .unwrap_or_default()
            };
            let help = fill_template(
                &style.help_template,
                &[
                    ("confirm", &key("tui.select.confirm")),
                    ("cancel", &key("tui.select.cancel")),
                    ("filter", &key("app.tree.filter.cycleForward")),
                    ("userOnly", &key("app.tree.filter.userOnly")),
                    ("label", &key("app.tree.editLabel")),
                ],
            );
            rows.push(self.fit(
                &paint(colours.muted, &format!("{}{help}", style.unselected_prefix)),
                width,
                false,
            ));
        }
        if !style.search_template.is_empty() {
            let search = fill_template(&style.search_template, &[("query", &self.query)]);
            rows.push(self.fit(
                &paint(colours.dim, &format!("{}{search}", style.unselected_prefix)),
                width,
                false,
            ));
        }
        if let Some(count) = width.checked_div(visible_width(&style.rule)) {
            let rule = style.rule.repeat(count);
            rows.push(self.fit(&paint(colours.dim, &rule), width, false));
        }
        rows
    }

    /// The whole tree screen as ratatui lines for `height` rows: the header, the list window and
    /// the counter, converted from the SGR-escaped strings the rows are built as. The header is left
    /// out when the window would then be shorter than `min_rows`.
    pub fn lines(&self, width: u16, height: usize) -> Vec<Line<'static>> {
        let width = usize::from(width);
        let room = height.saturating_sub(1);
        let mut rows = self.header(width);
        if rows.len() + self.style.min_rows > room {
            rows.clear();
        }
        let window = room - rows.len();
        rows.extend(self.render_within(width, window));
        rows.iter().map(|row| sgr_line(row)).collect()
    }

    fn row(&self, node: &FlatNode, selected: bool, tree: &VisibleTree<'_>) -> String {
        let style = &self.style;
        let colours = &style.colours;
        let id = node.entry.id.as_str();
        let folded = self.is_folded(id);

        let display_indent = if self.multiple_roots {
            node.indent.saturating_sub(1)
        } else {
            node.indent
        };
        let connector_shown = node.show_connector && !node.is_virtual_root_child;
        let connector_level = display_indent.checked_sub(1);

        let cursor = if selected {
            paint(colours.accent, &style.selected_prefix)
        } else {
            style.unselected_prefix.clone()
        };

        let mut prefix = String::new();
        for level in 0..display_indent {
            if let Some(gutter) = node.gutters.iter().find(|g| g.position == level) {
                prefix.push_str(if gutter.show {
                    &style.vertical
                } else {
                    &style.blank
                });
            } else if connector_shown && Some(level) == connector_level {
                let template = if node.is_last {
                    &style.last
                } else {
                    &style.branch
                };
                let fill = if folded {
                    &style.fold_closed
                } else if tree.is_foldable(id) {
                    &style.fold_open
                } else {
                    &style.connector_fill
                };
                prefix.push_str(&connector_cell(template, fill));
            } else {
                prefix.push_str(&style.blank);
            }
        }

        let mut body = paint(colours.dim, &prefix);
        if folded && !connector_shown {
            body.push_str(&paint(
                colours.accent,
                &format!("{}{}", style.fold_closed, style.folded_root_gap),
            ));
        }
        if self.active.contains(id) {
            body.push_str(&paint(colours.accent, &style.active_marker));
        }
        if let Some(label) = node.entry.label.as_ref().filter(|l| !l.is_empty()) {
            body.push_str(&paint(
                colours.warning,
                &fill(&style.label_template, &[label.as_str()]),
            ));
        }
        body.push_str(&display_text(style, &node.entry, selected));
        if selected {
            format!(
                "{}{}",
                paint_bg(colours.selected_bg, &cursor),
                paint_bg(colours.selected_bg, &body)
            )
        } else {
            format!("{cursor}{body}")
        }
    }
}

/// The connector template's fill cell is swapped for `fill`, so fold glyphs
/// and `connector_fill` land in the same cell and the rest of the template
/// (the branch glyph and the gap) is kept.
fn connector_cell(template: &str, fill: &str) -> String {
    let mut chars = template.chars();
    let head: String = chars.next().into_iter().collect();
    chars.next();
    format!("{head}{fill}{}", chars.as_str())
}

/// Visible-tree structure as pi's `recalculateVisualStructure` builds it:
/// every filtered node's nearest visible ancestor, and how many visible
/// children each visible node has.
struct VisibleTree<'a> {
    parent: HashMap<&'a str, Option<&'a str>>,
    child_count: HashMap<&'a str, usize>,
}

impl<'a> VisibleTree<'a> {
    fn new(list: &'a TreeList) -> Self {
        let by_id: HashMap<&str, &TreeEntry> = list
            .flat
            .iter()
            .map(|node| (node.entry.id.as_str(), &node.entry))
            .collect();
        let visible: HashSet<&str> = list
            .filtered
            .iter()
            .map(|&index| list.flat[index].entry.id.as_str())
            .collect();

        let mut parent = HashMap::new();
        let mut child_count: HashMap<&str, usize> = HashMap::new();
        for &index in &list.filtered {
            let entry = &list.flat[index].entry;
            let ancestor = nearest_visible_ancestor(entry, &by_id, &visible);
            if let Some(ancestor) = ancestor {
                *child_count.entry(ancestor).or_default() += 1;
            }
            parent.insert(entry.id.as_str(), ancestor);
        }
        Self {
            parent,
            child_count,
        }
    }

    /// pi `isFoldable`: has visible children, and is a root or sits under a
    /// branch point.
    fn is_foldable(&self, id: &str) -> bool {
        if !self.child_count.contains_key(id) {
            return false;
        }
        match self.parent.get(id).copied().flatten() {
            None => true,
            Some(parent) => self.child_count.get(parent).copied().unwrap_or(0) > 1,
        }
    }
}

fn nearest_visible_ancestor<'a>(
    entry: &'a TreeEntry,
    by_id: &HashMap<&'a str, &'a TreeEntry>,
    visible: &HashSet<&'a str>,
) -> Option<&'a str> {
    let mut current = entry.parent_id.as_deref();
    // Bounded by the entry count so a corrupt parent cycle cannot spin.
    for _ in 0..by_id.len() {
        let id = current?;
        if visible.contains(id) {
            return Some(id);
        }
        current = by_id.get(id)?.parent_id.as_deref();
    }
    None
}

/// One row's content text, one line (pi `getEntryDisplayText`, tree-selector.ts:773-860),
/// painted with the style's colours. The selected row is bold when the style says so.
fn display_text(style: &TreeStyle, entry: &TreeEntry, selected: bool) -> String {
    let c = &style.colours;
    let flatten = |s: &str| {
        let mut lines = s.lines().map(str::trim).filter(|line| {
            !line.is_empty() && !line.starts_with("```") && !line.starts_with("~~~")
        });
        if style.first_line_only {
            lines.next().unwrap_or_default().to_string()
        } else {
            lines.collect::<Vec<_>>().join(" ")
        }
    };
    let normalize = |s: &str| flatten(s).replace('\t', " ").trim().to_string();
    let capped = |s: &str| normalize(&s.chars().take(style.content_limit).collect::<String>());
    let text = normalize(&entry.text);
    let result = match &entry.kind {
        TreeEntryKind::User => format!(
            "{}{}",
            paint(c.accent, &style.user_prefix),
            capped(&entry.text)
        ),
        TreeEntryKind::Assistant
        | TreeEntryKind::AssistantAborted
        | TreeEntryKind::AssistantError(_) => {
            let body = capped(&entry.text);
            let tail = if !body.is_empty() {
                body
            } else if entry.kind == TreeEntryKind::AssistantAborted {
                paint(c.muted, &style.aborted_text)
            } else if let TreeEntryKind::AssistantError(message) = &entry.kind
                && !message.is_empty()
            {
                let shown: String = normalize(message).chars().take(style.error_limit).collect();
                paint(c.error, &shown)
            } else {
                paint(c.muted, &style.no_content_text)
            };
            format!("{}{tail}", paint(c.success, &style.assistant_prefix))
        }
        TreeEntryKind::ToolResult { tool, call } => {
            let shown = match call {
                Some(call) => tool_call_text(style, call),
                None => {
                    let name = if tool.is_empty() {
                        style.unnamed_tool.as_str()
                    } else {
                        tool.as_str()
                    };
                    fill(&style.tool_template, &[name])
                }
            };
            paint(c.muted, &shown)
        }
        TreeEntryKind::Bash => paint(c.dim, &fill(&style.bash_template, &[&text])),
        TreeEntryKind::Other(role) => paint(c.dim, &fill(&style.other_template, &[role])),
        TreeEntryKind::CustomMessage { custom_type } => format!(
            "{}{text}",
            paint(
                c.custom_message_label,
                &fill(&style.custom_message_template, &[custom_type])
            )
        ),
        TreeEntryKind::Compaction {
            tokens_before,
            handoff,
        } => {
            let thousands = ((tokens_before + 500) / 1000).to_string();
            let template: &str = if *handoff {
                &style.handoff_template
            } else {
                &style.compaction_template
            };
            paint(c.border_accent, &fill(template, &[&thousands]))
        }
        TreeEntryKind::BranchSummary => {
            format!("{}{text}", paint(c.warning, &style.branch_summary_template))
        }
        TreeEntryKind::ModelChange => paint(c.dim, &fill(&style.model_template, &[&text])),
        TreeEntryKind::ThinkingChange => paint(c.dim, &fill(&style.thinking_template, &[&text])),
        TreeEntryKind::Custom => paint(c.dim, &fill(&style.custom_template, &[&text])),
        TreeEntryKind::ContextEdit { omit } => {
            let template = if *omit {
                &style.context_omit_template
            } else {
                &style.context_replace_template
            };
            paint(c.dim, &fill(template, &[&text]))
        }
        TreeEntryKind::LabelEntry => {
            let label = if entry.text.is_empty() {
                style.cleared_label.as_str()
            } else {
                entry.text.as_str()
            };
            paint(c.dim, &fill(&style.label_entry_template, &[label]))
        }
        TreeEntryKind::SessionInfo => {
            let name = if !text.is_empty() {
                text.clone()
            } else if style.empty_title_italic {
                format!("\x1b[3m{}\x1b[23m", style.empty_title)
            } else {
                style.empty_title.clone()
            };
            paint(c.dim, &fill(&style.title_template, &[name.as_str()]))
        }
    };
    if selected && c.selected_bold {
        format!("\x1b[1m{result}\x1b[22m")
    } else {
        result
    }
}

/// pi `formatToolCall` (tree-selector.ts:946-1001).
fn tool_call_text(style: &TreeStyle, call: &ToolCall) -> String {
    let path_or = |default: &str| {
        shorten_path(
            style,
            call.path
                .as_deref()
                .filter(|p| !p.is_empty())
                .unwrap_or(default),
        )
    };
    let pattern = call.pattern.as_deref().unwrap_or("");
    match call.name.as_str() {
        "read" => {
            let mut shown = path_or("");
            if call.offset.is_some() || call.limit.is_some() {
                let start = call.offset.unwrap_or(1);
                shown.push_str(&format!("{}{start}", style.read_start_separator));
                if let Some(limit) = call.limit {
                    let end = (start + limit).saturating_sub(1);
                    if end != 0 {
                        shown.push_str(&format!("{}{end}", style.read_end_separator));
                    }
                }
            }
            fill(&style.tool_read_template, &[&shown])
        }
        "write" => fill(&style.tool_write_template, &[&path_or("")]),
        "edit" => fill(&style.tool_edit_template, &[&path_or("")]),
        "bash" => {
            let raw = call.command.as_deref().unwrap_or("");
            let cut: String = raw
                .replace(['\n', '\t'], " ")
                .trim()
                .chars()
                .take(style.bash_command_limit)
                .collect();
            let more = if raw.chars().count() > style.bash_command_limit {
                style.more_marker.as_str()
            } else {
                ""
            };
            fill(&style.tool_bash_template, &[&format!("{cut}{more}")])
        }
        "grep" => fill(
            &style.tool_grep_template,
            &[pattern, &path_or(&style.default_path)],
        ),
        "find" => fill(
            &style.tool_find_template,
            &[pattern, &path_or(&style.default_path)],
        ),
        "ls" => fill(&style.tool_ls_template, &[&path_or(&style.default_path)]),
        name => {
            let cut: String = call
                .args_json
                .chars()
                .take(style.custom_args_limit)
                .collect();
            let more = if call.args_json.chars().count() > style.custom_args_limit {
                style.more_marker.as_str()
            } else {
                ""
            };
            fill(
                &style.tool_custom_template,
                &[name, &format!("{cut}{more}")],
            )
        }
    }
}

/// pi `shortenPath`: a leading home directory becomes `~`.
fn shorten_path(style: &TreeStyle, path: &str) -> String {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    match path.strip_prefix(home.as_str()) {
        Some(rest) if !home.is_empty() => format!("{}{rest}", style.home_glyph),
        _ => path.to_string(),
    }
}

/// 24-bit foreground. Resets only the foreground, so an enclosing background survives.
fn paint(colour: Option<Rgb>, text: &str) -> String {
    match colour {
        Some([r, g, b]) if !text.is_empty() => format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[39m"),
        _ => text.to_string(),
    }
}

fn paint_bg(colour: Option<Rgb>, text: &str) -> String {
    match colour {
        Some([r, g, b]) if !text.is_empty() => format!("\x1b[48;2;{r};{g};{b}m{text}\x1b[49m"),
        _ => text.to_string(),
    }
}

/// Converts one SGR-escaped row to a styled line. Only the escapes `render` emits change the
/// style; any other escape is dropped and the text after it is kept.
fn sgr_line(row: &str) -> Line<'static> {
    let mut spans = Vec::new();
    let mut style = Style::default();
    let mut rest = row;
    while let Some(at) = rest.find('\x1b') {
        push_span(&mut spans, &rest[..at], style);
        rest = &rest[at + 1..];
        let Some(body) = rest.strip_prefix('[') else {
            continue;
        };
        let Some(end) = body.find(|c: char| ('\x40'..='\x7e').contains(&c)) else {
            break;
        };
        let (params, tail) = body.split_at(end);
        if tail.starts_with('m') {
            style = apply_sgr(style, params);
        }
        rest = &tail[1..];
    }
    push_span(&mut spans, rest, style);
    Line::from(spans)
}

fn push_span(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if !text.is_empty() {
        spans.push(Span::styled(text.to_string(), style));
    }
}

/// Applies one SGR sequence's parameters. Only the forms `render` emits change the style.
fn apply_sgr(style: Style, params: &str) -> Style {
    let parts: Vec<&str> = params.split(';').collect();
    match parts.as_slice() {
        ["38", "2", r, g, b] => rgb(r, g, b).map_or(style, |c| style.fg(c)),
        ["48", "2", r, g, b] => rgb(r, g, b).map_or(style, |c| style.bg(c)),
        [] | ["0"] | [""] => Style::default(),
        ["39"] => Style { fg: None, ..style },
        ["49"] => Style { bg: None, ..style },
        ["1"] => style.add_modifier(Modifier::BOLD),
        ["22"] => Style {
            add_modifier: style.add_modifier.difference(Modifier::BOLD),
            ..style
        },
        ["3"] => style.add_modifier(Modifier::ITALIC),
        ["23"] => Style {
            add_modifier: style.add_modifier.difference(Modifier::ITALIC),
            ..style
        },
        _ => style,
    }
}

fn rgb(r: &str, g: &str, b: &str) -> Option<Color> {
    Some(Color::Rgb(
        r.parse().ok()?,
        g.parse().ok()?,
        b.parse().ok()?,
    ))
}

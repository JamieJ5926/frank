//! Session tree list: flattening, filtering, folding, search and key handling.
//! Rendering lives in `render.rs`; this module has no frank-* dependencies.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use crate::keybindings::KeybindingsManager;
use crate::keys;

mod render;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    pub kind: TreeEntryKind,
    pub text: String,
    pub label: Option<String>,
}

/// One tool call as pi's `formatToolCall` reads it (tree-selector.ts:946-1001). The caller
/// resolves `path` from `path` or `file_path`; an empty value counts as absent.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolCall {
    pub name: String,
    pub path: Option<String>,
    pub offset: Option<u64>,
    pub limit: Option<u64>,
    pub command: Option<String>,
    pub pattern: Option<String>,
    /// The arguments as JSON text, shown (cut) for a tool pi has no form for.
    pub args_json: String,
}

/// What `text` holds depends on the kind: the message or summary text for `User`,
/// `Assistant*`, `BranchSummary`, `CustomMessage` and `Bash` (the command); the custom type
/// for `Custom`; the target id for `ContextEdit`; the label for `LabelEntry`; the name for
/// `SessionInfo`; the model id or thinking level for `ModelChange` and `ThinkingChange`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeEntryKind {
    User,
    Assistant,
    AssistantAborted,
    AssistantError(String),
    ToolResult {
        tool: String,
        call: Option<ToolCall>,
    },
    /// `handoff` marks a summary written for a fresh context, which draws through
    /// `handoff_template` instead of `compaction_template`.
    Compaction {
        tokens_before: u64,
        handoff: bool,
    },
    BranchSummary,
    CustomMessage {
        custom_type: String,
    },
    Bash,
    ModelChange,
    ThinkingChange,
    Custom,
    ContextEdit {
        omit: bool,
    },
    LabelEntry,
    SessionInfo,
    /// A message of a role pi has no row for, shown as `[role]`.
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterMode {
    Default,
    NoTools,
    UserOnly,
    LabeledOnly,
    All,
}

impl FilterMode {
    pub fn cycle_forward(self) -> Self {
        match self {
            Self::Default => Self::NoTools,
            Self::NoTools => Self::UserOnly,
            Self::UserOnly => Self::LabeledOnly,
            Self::LabeledOnly => Self::All,
            Self::All => Self::Default,
        }
    }

    pub fn cycle_backward(self) -> Self {
        match self {
            Self::Default => Self::All,
            Self::All => Self::LabeledOnly,
            Self::LabeledOnly => Self::UserOnly,
            Self::UserOnly => Self::NoTools,
            Self::NoTools => Self::Default,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "default" => Some(Self::Default),
            "noTools" | "no-tools" => Some(Self::NoTools),
            "user" | "user-only" => Some(Self::UserOnly),
            "labeled" | "labeled-only" => Some(Self::LabeledOnly),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// An sRGB colour, painted as 24-bit ANSI.
pub type Rgb = [u8; 3];

/// The colours pi's tree selector paints with. `None` leaves that text unpainted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeColours {
    pub accent: Option<Rgb>,
    pub success: Option<Rgb>,
    pub muted: Option<Rgb>,
    pub dim: Option<Rgb>,
    pub warning: Option<Rgb>,
    pub error: Option<Rgb>,
    pub custom_message_label: Option<Rgb>,
    pub border_accent: Option<Rgb>,
    pub selected_bg: Option<Rgb>,
    /// pi draws the selected row's text bold.
    pub selected_bold: bool,
}

impl TreeColours {
    pub fn none() -> Self {
        Self {
            accent: None,
            success: None,
            muted: None,
            dim: None,
            warning: None,
            error: None,
            custom_message_label: None,
            border_accent: None,
            selected_bg: None,
            selected_bold: false,
        }
    }
}

/// Every user-changeable look value, defaulting to pi 746d995. Templates fill
/// each `{}` in order from the values of their row (see `fill`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeStyle {
    pub branch: String,
    pub last: String,
    pub vertical: String,
    pub blank: String,
    pub connector_fill: String,
    pub active_marker: String,
    pub selected_prefix: String,
    pub unselected_prefix: String,
    pub fold_closed: String,
    pub fold_open: String,
    /// The blank after a folded root's fold glyph.
    pub folded_root_gap: String,
    pub empty_text: String,
    /// The list window is this percent of the rows the screen leaves for it.
    pub height_percent: usize,
    /// The list window is never shorter than this, and the header is left out below it.
    pub min_rows: usize,
    /// First row of the screen. Empty leaves the row out.
    pub title: String,
    /// The key hints row. `{confirm}`, `{cancel}`, `{filter}`, `{userOnly}` and `{label}` are the
    /// first key bound to those actions. Empty leaves the row out.
    pub help_template: String,
    /// The search row; `{query}` is the text typed so far. Empty leaves the row out.
    pub search_template: String,
    /// Repeated across the width under the header. Empty leaves the row out.
    pub rule: String,
    /// A multi-line entry shows its first non-blank line only. Otherwise its lines are joined
    /// with a space. Code fence lines are never shown.
    pub first_line_only: bool,
    pub user_prefix: String,
    pub assistant_prefix: String,
    pub no_content_text: String,
    /// Name shown for a tool result with no tool name.
    pub unnamed_tool: String,
    /// Tool name, for a tool result with no call.
    pub tool_template: String,
    pub tool_read_template: String,
    pub tool_write_template: String,
    pub tool_edit_template: String,
    pub tool_bash_template: String,
    /// Pattern, then path.
    pub tool_grep_template: String,
    /// Pattern, then path.
    pub tool_find_template: String,
    pub tool_ls_template: String,
    /// Tool name, then its cut JSON arguments.
    pub tool_custom_template: String,
    /// Path shown for grep, find and ls with no path.
    pub default_path: String,
    /// Between a read path and its first line, as in `src/lib.rs:10-29`.
    pub read_start_separator: String,
    /// Between a read range's first and last line.
    pub read_end_separator: String,
    /// Replaces a leading home directory in a shown path.
    pub home_glyph: String,
    /// Ends a cut bash command or JSON argument text.
    pub more_marker: String,
    pub bash_command_limit: usize,
    pub custom_args_limit: usize,
    /// Characters of user and assistant text kept (pi `extractContent`).
    pub content_limit: usize,
    /// Characters of an assistant error message kept.
    pub error_limit: usize,
    pub aborted_text: String,
    /// Tokens before the compaction, in thousands.
    pub compaction_template: String,
    /// Tokens before the handoff, in thousands.
    pub handoff_template: String,
    /// Summary text follows this.
    pub branch_summary_template: String,
    /// Custom type; the content follows this.
    pub custom_message_template: String,
    /// Command.
    pub bash_template: String,
    /// Model id.
    pub model_template: String,
    /// Thinking level.
    pub thinking_template: String,
    /// Custom type.
    pub custom_template: String,
    /// Target id.
    pub context_omit_template: String,
    /// Target id.
    pub context_replace_template: String,
    /// Label.
    pub label_entry_template: String,
    pub cleared_label: String,
    /// Session name.
    pub title_template: String,
    pub empty_title: String,
    /// Italicise the empty-title word, as pi does.
    pub empty_title_italic: bool,
    /// Role.
    pub other_template: String,
    /// Label.
    pub label_template: String,
    /// Selected position, then total.
    pub counter_template: String,
    pub status_default: String,
    pub status_no_tools: String,
    pub status_user: String,
    pub status_labeled: String,
    pub status_all: String,
    pub colours: TreeColours,
}

impl TreeStyle {
    /// pi's glyphs and text with no colour, for plain output and tests.
    pub fn plain() -> Self {
        Self {
            branch: "├─ ".into(),
            last: "└─ ".into(),
            vertical: "│  ".into(),
            blank: "   ".into(),
            connector_fill: "─".into(),
            active_marker: "• ".into(),
            selected_prefix: "› ".into(),
            unselected_prefix: "  ".into(),
            fold_closed: "⊞".into(),
            fold_open: "⊟".into(),
            folded_root_gap: " ".into(),
            empty_text: "No entries found".into(),
            height_percent: 100,
            min_rows: 5,
            title: "Session Tree".into(),
            help_template: "{confirm} select  {cancel} close  {filter} filter  {label} label"
                .into(),
            search_template: "Type to search: {query}".into(),
            rule: "─".into(),
            first_line_only: true,
            user_prefix: "user: ".into(),
            assistant_prefix: "assistant: ".into(),
            no_content_text: "(no content)".into(),
            unnamed_tool: "tool".into(),
            tool_template: "[{}]".into(),
            tool_read_template: "[read: {}]".into(),
            tool_write_template: "[write: {}]".into(),
            tool_edit_template: "[edit: {}]".into(),
            tool_bash_template: "[bash: {}]".into(),
            tool_grep_template: "[grep: /{}/ in {}]".into(),
            tool_find_template: "[find: {} in {}]".into(),
            tool_ls_template: "[ls: {}]".into(),
            tool_custom_template: "[{}: {}]".into(),
            default_path: ".".into(),
            read_start_separator: ":".into(),
            read_end_separator: "-".into(),
            home_glyph: "~".into(),
            more_marker: "...".into(),
            bash_command_limit: 50,
            custom_args_limit: 40,
            content_limit: 200,
            error_limit: 80,
            aborted_text: "(aborted)".into(),
            compaction_template: "[compaction: {}k tokens]".into(),
            handoff_template: "[handoff: {}k tokens]".into(),
            branch_summary_template: "[branch summary]: ".into(),
            custom_message_template: "[{}]: ".into(),
            bash_template: "[bash]: {}".into(),
            model_template: "[model: {}]".into(),
            thinking_template: "[thinking: {}]".into(),
            custom_template: "[custom: {}]".into(),
            context_omit_template: "[context omit: {}]".into(),
            context_replace_template: "[context replace: {}]".into(),
            label_entry_template: "[label: {}]".into(),
            cleared_label: "(cleared)".into(),
            title_template: "[title: {}]".into(),
            empty_title: "empty".into(),
            empty_title_italic: true,
            other_template: "[{}]".into(),
            label_template: "[{}] ".into(),
            counter_template: "({}/{})".into(),
            status_default: String::new(),
            status_no_tools: " [no-tools]".into(),
            status_user: " [user]".into(),
            status_labeled: " [labeled]".into(),
            status_all: " [all]".into(),
            colours: TreeColours::none(),
        }
    }

    /// The counter row's status suffix for `filter`.
    pub(super) fn status_label(&self, filter: FilterMode) -> &str {
        match filter {
            FilterMode::Default => &self.status_default,
            FilterMode::NoTools => &self.status_no_tools,
            FilterMode::UserOnly => &self.status_user,
            FilterMode::LabeledOnly => &self.status_labeled,
            FilterMode::All => &self.status_all,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeAction {
    Select(String),
    /// The label key on the selected row.
    EditLabel(String),
    Cancel,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GutterInfo {
    pub(super) position: usize,
    pub(super) show: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FlatNode {
    pub(super) entry: TreeEntry,
    pub(super) indent: usize,
    pub(super) show_connector: bool,
    pub(super) is_last: bool,
    pub(super) gutters: Vec<GutterInfo>,
    pub(super) is_virtual_root_child: bool,
}

#[derive(Debug, Clone)]
pub struct TreeList {
    pub(super) flat: Vec<FlatNode>,
    pub(super) filtered: Vec<usize>,
    pub(super) selected: usize,
    pub(super) filter: FilterMode,
    pub(super) query: String,
    pub(super) folded: HashSet<String>,
    pub(super) active: HashSet<String>,
    pub(super) multiple_roots: bool,
    pub(super) style: TreeStyle,
    pub(super) last_selected: Option<String>,
    /// Rows the last paint showed, which a page key moves by.
    pub(super) page: Cell<usize>,
}

/// Gutter placement of one node, produced by `place` and written onto `FlatNode`.
#[derive(Debug, Clone)]
struct Placement {
    indent: usize,
    show_connector: bool,
    is_last: bool,
    gutters: Vec<GutterInfo>,
    is_virtual_root_child: bool,
}

struct Frame {
    index: usize,
    indent: usize,
    branched: bool,
    is_last: bool,
    gutters: Vec<GutterInfo>,
    is_virtual_root_child: bool,
}

/// Visible-only tree over flat indices, recomputed from filter, search and fold state.
struct VisibleTree {
    /// Nearest visible strict ancestor of each flat index.
    ancestor: Vec<Option<usize>>,
    /// Visible children of each flat index, in flat order.
    children: Vec<Vec<usize>>,
    roots: Vec<usize>,
}

impl TreeList {
    pub fn new(
        entries: Vec<TreeEntry>,
        current_leaf_id: Option<String>,
        initial_selected_id: Option<&str>,
        filter: FilterMode,
        style: TreeStyle,
    ) -> Self {
        let count = entries.len();
        let (parent, leaf) = {
            let index_by_id: HashMap<&str, usize> = entries
                .iter()
                .enumerate()
                .map(|(i, entry)| (entry.id.as_str(), i))
                .collect();
            let parent: Vec<Option<usize>> = entries
                .iter()
                .enumerate()
                .map(|(i, entry)| {
                    entry
                        .parent_id
                        .as_deref()
                        .and_then(|p| index_by_id.get(p).copied())
                        .filter(|&p| p != i)
                })
                .collect();
            let leaf = current_leaf_id
                .as_deref()
                .and_then(|id| index_by_id.get(id).copied());
            (parent, leaf)
        };

        // Unknown or self parents make a root. Entries in a parent cycle are never reached from a root and drop out.
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); count];
        let mut roots = Vec::new();
        for (index, p) in parent.iter().enumerate() {
            match p {
                Some(p) => children[*p].push(index),
                None => roots.push(index),
            }
        }
        for kids in &mut children {
            kids.sort_by(|&a, &b| entries[a].timestamp.cmp(&entries[b].timestamp));
        }

        let mut reachable = vec![false; count];
        let mut preorder = Vec::with_capacity(count);
        let mut stack: Vec<usize> = roots.iter().rev().copied().collect();
        while let Some(index) = stack.pop() {
            reachable[index] = true;
            preorder.push(index);
            stack.extend(children[index].iter().rev().copied());
        }

        // Children before parents, so one reverse pass propagates "contains the leaf" up the tree.
        let mut contains_active = vec![false; count];
        if let Some(leaf) = leaf {
            contains_active[leaf] = true;
        }
        for &index in preorder.iter().rev() {
            if contains_active[index]
                && let Some(p) = parent[index]
            {
                contains_active[p] = true;
            }
        }

        let ordered_children: Vec<Vec<usize>> = children
            .iter()
            .map(|kids| prioritized(kids, &contains_active))
            .collect();
        let ordered_roots = prioritized(&roots, &contains_active);
        let placed = place(&ordered_roots, &ordered_children);

        let mut active = HashSet::new();
        let mut cursor = leaf.filter(|&leaf| reachable[leaf]);
        while let Some(index) = cursor {
            active.insert(entries[index].id.clone());
            cursor = parent[index];
        }

        let mut slots: Vec<Option<TreeEntry>> = entries.into_iter().map(Some).collect();
        let flat = placed
            .into_iter()
            .map(|(index, placement)| FlatNode {
                entry: slots[index].take().expect("placed entries are unique"),
                indent: placement.indent,
                show_connector: placement.show_connector,
                is_last: placement.is_last,
                gutters: placement.gutters,
                is_virtual_root_child: placement.is_virtual_root_child,
            })
            .collect();

        let mut tree = Self {
            flat,
            filtered: Vec::new(),
            selected: 0,
            filter,
            query: String::new(),
            folded: HashSet::new(),
            active,
            multiple_roots: false,
            style,
            last_selected: None,
            page: Cell::new(0),
        };
        tree.apply_filter();
        tree.selected =
            tree.nearest_visible_position(initial_selected_id.or(current_leaf_id.as_deref()));
        tree.remember_selected();
        tree
    }

    pub fn selected_id(&self) -> Option<&str> {
        self.filtered
            .get(self.selected)
            .map(|&index| self.flat[index].entry.id.as_str())
    }

    pub fn set_filter(&mut self, mode: FilterMode) {
        self.filter = mode;
        self.folded.clear();
        self.apply_filter();
    }

    pub fn set_search_query(&mut self, query: &str) {
        self.query = query.to_string();
        self.folded.clear();
        self.apply_filter();
    }

    /// The label the row `id` carries, `None` when it carries none.
    pub fn label_of(&self, id: &str) -> Option<&str> {
        self.flat
            .iter()
            .find(|node| node.entry.id == id)
            .and_then(|node| node.entry.label.as_deref())
    }

    pub fn is_folded(&self, id: &str) -> bool {
        self.folded.contains(id)
    }

    pub fn handle_key(&mut self, kb: &KeybindingsManager, data: &str) -> TreeAction {
        let len = self.filtered.len();
        if kb.matches(data, "tui.select.up") {
            self.selected = if self.selected == 0 {
                len.saturating_sub(1)
            } else {
                self.selected - 1
            };
        } else if kb.matches(data, "tui.select.down") {
            self.selected = if self.selected + 1 >= len {
                0
            } else {
                self.selected + 1
            };
        } else if kb.matches(data, "tui.select.pageUp") || kb.matches(data, "tui.editor.cursorLeft")
        {
            self.selected = self.selected.saturating_sub(self.page.get().max(1));
        } else if kb.matches(data, "tui.select.pageDown")
            || kb.matches(data, "tui.editor.cursorRight")
        {
            self.selected = (self.selected + self.page.get().max(1)).min(len.saturating_sub(1));
        } else if kb.matches(data, "app.tree.foldOrUp") {
            self.fold_or_up();
        } else if kb.matches(data, "app.tree.unfoldOrDown") {
            self.unfold_or_down();
        } else if kb.matches(data, "tui.select.confirm") {
            return match self.selected_id() {
                Some(id) => TreeAction::Select(id.to_string()),
                None => TreeAction::None,
            };
        } else if kb.matches(data, "tui.select.cancel") {
            if !self.query.is_empty() {
                self.set_search_query("");
                return TreeAction::None;
            }
            return TreeAction::Cancel;
        } else if self.query.is_empty() && kb.matches(data, "app.tree.editLabel") {
            return match self.selected_id() {
                Some(id) => TreeAction::EditLabel(id.to_string()),
                None => TreeAction::None,
            };
        } else if kb.matches(data, "app.tree.filter.default") {
            self.set_filter(FilterMode::Default);
        } else if kb.matches(data, "app.tree.filter.noTools") {
            self.toggle_filter(FilterMode::NoTools);
        } else if kb.matches(data, "app.tree.filter.userOnly") {
            self.toggle_filter(FilterMode::UserOnly);
        } else if kb.matches(data, "app.tree.filter.labeledOnly") {
            self.toggle_filter(FilterMode::LabeledOnly);
        } else if kb.matches(data, "app.tree.filter.all") {
            self.toggle_filter(FilterMode::All);
        } else if kb.matches(data, "app.tree.filter.cycleForward") {
            let next = self.filter.cycle_forward();
            self.set_filter(next);
        } else if kb.matches(data, "app.tree.filter.cycleBackward") {
            let next = self.filter.cycle_backward();
            self.set_filter(next);
        } else if kb.matches(data, "tui.editor.deleteCharBackward") {
            let mut query = self.query.clone();
            if query.pop().is_some() {
                self.set_search_query(&query);
            }
        } else if let Some(text) = printable_text(data) {
            let mut query = self.query.clone();
            query.push_str(&text);
            self.set_search_query(&query);
        }
        TreeAction::None
    }

    fn toggle_filter(&mut self, target: FilterMode) {
        let next = if self.filter == target {
            FilterMode::Default
        } else {
            target
        };
        self.set_filter(next);
    }

    fn selected_flat_index(&self) -> Option<usize> {
        self.filtered.get(self.selected).copied()
    }

    /// Remembers the selection so an empty result can hand the cursor back (pi lastSelectedId).
    fn remember_selected(&mut self) {
        if let Some(id) = self.selected_id().map(str::to_owned) {
            self.last_selected = Some(id);
        }
    }

    /// Recomputes the visible rows and gutters. Keeps the cursor on the previous id, or its nearest visible ancestor.
    fn apply_filter(&mut self) {
        self.remember_selected();
        let tree = self.visible_tree();
        let placed = place(&tree.roots, &tree.children);
        self.multiple_roots = tree.roots.len() > 1;
        self.filtered = placed.iter().map(|(index, _)| *index).collect();
        for (index, placement) in placed {
            let node = &mut self.flat[index];
            node.indent = placement.indent;
            node.show_connector = placement.show_connector;
            node.is_last = placement.is_last;
            node.gutters = placement.gutters;
            node.is_virtual_root_child = placement.is_virtual_root_child;
        }
        self.selected = match self.last_selected.as_deref() {
            Some(id) => self.nearest_visible_position(Some(id)),
            None => self.selected.min(self.filtered.len().saturating_sub(1)),
        };
        self.remember_selected();
    }

    fn nearest_visible_position(&self, id: Option<&str>) -> usize {
        let last = self.filtered.len().saturating_sub(1);
        let Some(id) = id else { return last };
        let Some(mut cursor) = self.flat.iter().position(|node| node.entry.id == id) else {
            return last;
        };
        let parent = self.flat_parents();
        let position: HashMap<usize, usize> = self
            .filtered
            .iter()
            .enumerate()
            .map(|(pos, &index)| (index, pos))
            .collect();
        loop {
            if let Some(&pos) = position.get(&cursor) {
                return pos;
            }
            match parent[cursor] {
                Some(p) => cursor = p,
                None => return last,
            }
        }
    }

    fn fold_or_up(&mut self) {
        let Some(current) = self.selected_flat_index() else {
            return;
        };
        let tree = self.visible_tree();
        let id = self.flat[current].entry.id.clone();
        if is_foldable(&tree, current) && !self.folded.contains(&id) {
            self.folded.insert(id);
            self.apply_filter();
            return;
        }
        self.selected = self.branch_segment_start(&tree, current, false);
    }

    fn unfold_or_down(&mut self) {
        let Some(current) = self.selected_flat_index() else {
            return;
        };
        let id = self.flat[current].entry.id.clone();
        if self.folded.remove(&id) {
            self.apply_filter();
            return;
        }
        let tree = self.visible_tree();
        self.selected = self.branch_segment_start(&tree, current, true);
    }

    /// Position to jump to for fold/unfold navigation: the next branch point going down, or the start of the segment going up.
    fn branch_segment_start(&self, tree: &VisibleTree, start: usize, down: bool) -> usize {
        let position: HashMap<usize, usize> = self
            .filtered
            .iter()
            .enumerate()
            .map(|(pos, &index)| (index, pos))
            .collect();
        let at = |index: usize| position.get(&index).copied().unwrap_or(self.selected);
        let mut current = start;
        if down {
            loop {
                let kids = &tree.children[current];
                match kids.len() {
                    0 => return at(current),
                    1 => current = kids[0],
                    _ => return at(kids[0]),
                }
            }
        }
        loop {
            let Some(parent) = tree.ancestor[current] else {
                return at(current);
            };
            if tree.children[parent].len() > 1 {
                let here = at(current);
                if here < self.selected {
                    return here;
                }
            }
            current = parent;
        }
    }

    fn flat_parents(&self) -> Vec<Option<usize>> {
        let index_by_id: HashMap<&str, usize> = self
            .flat
            .iter()
            .enumerate()
            .map(|(i, node)| (node.entry.id.as_str(), i))
            .collect();
        self.flat
            .iter()
            .enumerate()
            .map(|(i, node)| {
                node.entry
                    .parent_id
                    .as_deref()
                    .and_then(|p| index_by_id.get(p).copied())
                    .filter(|&p| p != i)
            })
            .collect()
    }

    /// The leaf is the deepest node of the active path: the only active node with no active child.
    fn leaf_index(&self, parent: &[Option<usize>]) -> Option<usize> {
        let mut has_active_child = vec![false; self.flat.len()];
        for (i, node) in self.flat.iter().enumerate() {
            if self.active.contains(&node.entry.id)
                && let Some(p) = parent[i]
            {
                has_active_child[p] = true;
            }
        }
        self.flat
            .iter()
            .enumerate()
            .find(|(i, node)| self.active.contains(&node.entry.id) && !has_active_child[*i])
            .map(|(i, _)| i)
    }

    fn visible_tree(&self) -> VisibleTree {
        let count = self.flat.len();
        let parent = self.flat_parents();
        let leaf = self.leaf_index(&parent);
        let tokens: Vec<String> = self
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();

        let mut hidden = vec![false; count];
        let mut visible = vec![false; count];
        let mut ancestor: Vec<Option<usize>> = vec![None; count];
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); count];
        let mut roots = Vec::new();
        for index in 0..count {
            let inside_fold = parent[index]
                .is_some_and(|p| hidden[p] || self.folded.contains(&self.flat[p].entry.id));
            hidden[index] = inside_fold;
            visible[index] = !inside_fold && self.passes(index, leaf == Some(index), &tokens);
            let above = parent[index].and_then(|p| if visible[p] { Some(p) } else { ancestor[p] });
            ancestor[index] = above;
            if visible[index] {
                match above {
                    Some(a) => children[a].push(index),
                    None => roots.push(index),
                }
            }
        }
        VisibleTree {
            ancestor,
            children,
            roots,
        }
    }

    fn passes(&self, index: usize, is_leaf: bool, tokens: &[String]) -> bool {
        let entry = &self.flat[index].entry;
        if !is_leaf && entry.kind == TreeEntryKind::Assistant && entry.text.trim().is_empty() {
            return false;
        }
        if !self.mode_admits(entry) {
            return false;
        }
        if tokens.is_empty() {
            return true;
        }
        let haystack = format!(
            "{} {} {}",
            kind_word(&entry.kind),
            entry.text,
            entry.label.as_deref().unwrap_or("")
        )
        .to_lowercase();
        tokens.iter().all(|token| haystack.contains(token.as_str()))
    }

    fn mode_admits(&self, entry: &TreeEntry) -> bool {
        let settings = matches!(
            entry.kind,
            TreeEntryKind::ModelChange
                | TreeEntryKind::ThinkingChange
                | TreeEntryKind::Custom
                | TreeEntryKind::ContextEdit { .. }
                | TreeEntryKind::LabelEntry
                | TreeEntryKind::SessionInfo
        );
        match self.filter {
            FilterMode::Default => !settings,
            FilterMode::NoTools => {
                !settings && !matches!(entry.kind, TreeEntryKind::ToolResult { .. })
            }
            FilterMode::UserOnly => entry.kind == TreeEntryKind::User,
            FilterMode::LabeledOnly => entry.label.is_some(),
            FilterMode::All => true,
        }
    }
}

fn kind_word(kind: &TreeEntryKind) -> &str {
    match kind {
        TreeEntryKind::User => "user",
        TreeEntryKind::Assistant => "assistant",
        TreeEntryKind::AssistantAborted | TreeEntryKind::AssistantError(_) => "assistant",
        TreeEntryKind::ToolResult { tool, .. } => tool.as_str(),
        TreeEntryKind::Compaction { handoff, .. } => {
            if *handoff {
                "handoff"
            } else {
                "compaction"
            }
        }
        TreeEntryKind::BranchSummary => "branch summary",
        TreeEntryKind::CustomMessage { custom_type } => custom_type.as_str(),
        TreeEntryKind::Bash => "bash",
        TreeEntryKind::ModelChange => "model",
        TreeEntryKind::ThinkingChange => "thinking",
        TreeEntryKind::Custom => "custom",
        TreeEntryKind::ContextEdit { .. } => "context",
        TreeEntryKind::LabelEntry => "label",
        TreeEntryKind::SessionInfo => "title",
        TreeEntryKind::Other(name) => name.as_str(),
    }
}

fn is_foldable(tree: &VisibleTree, index: usize) -> bool {
    if tree.children[index].is_empty() {
        return false;
    }
    match tree.ancestor[index] {
        None => true,
        Some(p) => tree.children[p].len() > 1,
    }
}

fn prioritized(indices: &[usize], contains_active: &[bool]) -> Vec<usize> {
    indices
        .iter()
        .copied()
        .filter(|&i| contains_active[i])
        .chain(indices.iter().copied().filter(|&i| !contains_active[i]))
        .collect()
}

/// Replaces each `{}` in `template` with the next of `values`, in order.
/// Values are not rescanned, and a missing value fills as empty.
fn fill(template: &str, values: &[&str]) -> String {
    let mut out = String::new();
    let mut rest = template;
    let mut values = values.iter();
    while let Some(at) = rest.find("{}") {
        out.push_str(&rest[..at]);
        out.push_str(values.next().copied().unwrap_or(""));
        rest = &rest[at + 2..];
    }
    out.push_str(rest);
    out
}

/// Kitty/modifyOtherKeys printables first, then a single raw printable byte.
fn printable_text(data: &str) -> Option<String> {
    keys::decode_printable_key(data).or_else(|| {
        let mut chars = data.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) if !c.is_control() => Some(c.to_string()),
            _ => None,
        }
    })
}

/// Assigns gutters over a tree given as roots and per-index children; returns preorder with placement.
fn place(roots: &[usize], children: &[Vec<usize>]) -> Vec<(usize, Placement)> {
    let multiple_roots = roots.len() > 1;
    let mut stack: Vec<Frame> = roots
        .iter()
        .enumerate()
        .rev()
        .map(|(i, &index)| Frame {
            index,
            indent: usize::from(multiple_roots),
            branched: multiple_roots,
            is_last: i + 1 == roots.len(),
            gutters: Vec::new(),
            is_virtual_root_child: multiple_roots,
        })
        .collect();

    let mut placed = Vec::new();
    while let Some(frame) = stack.pop() {
        let kids = &children[frame.index];
        let multiple_children = kids.len() > 1;
        let child_indent = if multiple_children || (frame.branched && frame.indent > 0) {
            frame.indent + 1
        } else {
            frame.indent
        };
        let child_gutters = if kids.is_empty() {
            Vec::new()
        } else {
            let mut gutters = frame.gutters.clone();
            if frame.branched && !frame.is_virtual_root_child {
                let display_indent = if multiple_roots {
                    frame.indent.saturating_sub(1)
                } else {
                    frame.indent
                };
                gutters.push(GutterInfo {
                    position: display_indent.saturating_sub(1),
                    show: !frame.is_last,
                });
            }
            gutters
        };

        placed.push((
            frame.index,
            Placement {
                indent: frame.indent,
                show_connector: frame.branched,
                is_last: frame.is_last,
                gutters: frame.gutters,
                is_virtual_root_child: frame.is_virtual_root_child,
            },
        ));

        for (i, &child) in kids.iter().enumerate().rev() {
            stack.push(Frame {
                index: child,
                indent: child_indent,
                branched: multiple_children,
                is_last: i + 1 == kids.len(),
                gutters: child_gutters.clone(),
                is_virtual_root_child: false,
            });
        }
    }
    placed
}

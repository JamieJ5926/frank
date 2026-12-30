//! The transcript and the approval prompt as TSP parts, for a terminal whose startup probe found
//! the native surface. `draw` calls `emit` in that case and paints no transcript rows. Startup opens
//! the surface with `o`; each draw sends one `f` frame of keyed ops against the last frame: `set` for changed
//! props and seg text, `text` append for grown text, `text` replace otherwise, `add` and `del` for children that come or go,
//! `focus` when the keys move, and `reveal` when the view scrolls. The whole loaded transcript is sent, because Tern scrolls
//! `main` itself and never tells the program. The open popup is a `list` node in the dock, above the composer: `dock.pop`
//! for slash commands, `dock.at` for `@` files.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};

use frank_tui::tsp;
use ratatui::text::Line;

use super::ask_picker::{batch_summary, question_leads};
use super::footer::{self, Segment};
use super::look::Look;
use super::model::{
    AskView, BusyPhase, CardBody, ChatScreen, Entry, LaneRow, LaneStatus, PastedImage, ToolCard,
    ToolStatus,
};
use super::panel::{self, PanelMode, PanelView};
use super::pending;
use super::screen::status_line;
use super::select_list::{SelectList, display_label};
use super::startup_card::{startup_max, startup_surface};
use super::tool_card;
use super::transcript::image_caption;

const SURFACE: &str = "s1";

/// The surface as the last `f` frame left it, with what the next draw needs to keep the nodes it reuses. `s` is that
/// frame's counter (0 before the first frame) and `roots` the region nodes it drew, `main` and `dock` (and `layer`), which
/// the next draw diffs against. Empty before the first frame.
static SENT: Mutex<Sent> = Mutex::new(Sent {
    s: 0,
    roots: Vec::new(),
    focus: None,
    top: None,
    revs: Vec::new(),
    base: 0,
    key: None,
    nodes: Vec::new(),
});

struct Sent {
    s: u64,
    roots: Vec<Arc<Node>>,
    /// The element the last frame that moved the focus put it on. `None` while no element holds it.
    focus: Option<&'static str>,
    /// The stable number of the entry the view was last revealed at, `None` while the view followed the end.
    top: Option<i64>,
    /// The revs the last draw saw, one per entry; empty when that draw had no revs for every entry.
    revs: Vec<u64>,
    /// The id base: an entry's stable number is its index less `base`, so an older page put in front keeps the ids of the
    /// entries after it. See `shift_base`.
    base: i64,
    /// What the cached nodes were built with, `None` before the first draw.
    key: Option<Key>,
    /// Each entry's node by entry index, with the rev it was built from. Only a draw with revs for every entry fills it.
    nodes: Vec<Option<(u64, Arc<Node>)>>,
}

/// The inputs every cached entry node depends on besides its own rev. A change to any of them drops the whole cache.
struct Key {
    look: Look,
    expanded_thinking: bool,
    expanded_bodies: bool,
    tool_busy: bool,
    base: i64,
}

/// The blob ids this process has stored in Tern's blob cache.
static STORED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// One TSP node. `props` is the body of its `p` object without the braces. `text` is the primary
/// text, set only on a markdown or text child; `p` then carries it as `"text"`.
struct Node {
    id: String,
    kind: &'static str,
    props: String,
    text: Option<String>,
    children: Vec<Arc<Node>>,
}

/// Writes the screen's parts to `out`: one `f` frame with the keyed ops that turn the surface's last tree into this one
/// (`send`). A draw that changes nothing sends nothing. The surface was opened at startup, after the chat entered the
/// terminal and, for a fullscreen chat, after it left the alternate screen (`startup::open_native_surface`).
/// ``look.native_surface_width`` is the `chat.nativeSurfaceWidth` Tern width the cards and composer take at most.
/// ``top`` is the entry at the top of the view when the view is scrolled up (its first painted row), `None` when it follows
/// the end; a change of it reveals that entry, or the end, in Tern's `main`, and an older page put in front reveals the
/// top again. ``pane`` is the frame's width in cells, which the startup block fits.
pub fn emit(
    screen: &ChatScreen<'_>,
    look: &Look,
    top: Option<usize>,
    pane: u16,
    out: &mut impl Write,
) -> io::Result<()> {
    store_blobs(screen, out)?;
    let mut sent = SENT.lock().unwrap_or_else(PoisonError::into_inner);
    let base_before = sent.base;
    prepare(&mut sent, screen, look);
    let base_moved = sent.base != base_before;
    let roots = tree(screen, look, &mut sent, pane);
    let mut ops = Vec::new();
    diff_children(SURFACE, &sent.roots, &roots, &mut ops);
    // The keys go where the chat says. Tern's focus is dropped by an op that deletes it, so it is sent again then.
    let target = focus_target(screen);
    let deletes_target =
        target.is_some_and(|id| ops.contains(&format!(r#"["del",{}]"#, json_string(id))));
    if target != sent.focus || deletes_target {
        ops.push(focus_op(target));
        sent.focus = target;
    }
    // A change of the view's top reveals the entry there. Back at the end, the last child of `main` is revealed. An older
    // page moves the base, so the top entry keeps its stable number: it is revealed again to hold the reader's place.
    let top = top.map(|index| stable_index(index, sent.base));
    if top != sent.top || (base_moved && top.is_some()) {
        match top {
            Some(index) => {
                let id = format!("main.m{index}");
                if has_node(&roots, &id) {
                    ops.push(format!(r#"["reveal",{},"start"]"#, json_string(&id)));
                }
            }
            None => {
                if let Some(last) = roots.first().and_then(|main| main.children.last()) {
                    ops.push(format!(r#"["reveal",{},"end"]"#, json_string(&last.id)));
                }
            }
        }
        sent.top = top;
    }
    if !ops.is_empty() {
        let s = sent.s + 1;
        out.write_all(&tsp::frame(
            "f",
            &format!(
                r#"{{"sf":"{}","s":{},"ops":[{}]}}"#,
                SURFACE,
                s,
                ops.join(",")
            ),
        ))?;
        out.flush()?;
        sent.s = s;
    }
    sent.roots = roots;
    Ok(())
}

/// The two `s` frames of Tern's stylesheets for surface `s1`. `aside` hides the prefs node's search box
/// (`.pf-search`), its `NN · Label` heading (`.pf-head`) and its empty state (`.pf-none`, the node holding "Nothing to set here").
/// `layout` centres the dock's `status` rows under the composer (their `max.w` bounds them) and gives the startup
/// card's wordmark text the mono face, keeps its rows as lines and clips extra width. Tern confines the selectors to the surface, and they match only a region's
/// descendants. The `.pf-*` and `.sf-*` classes are Tern's inner classes and may change between Tern versions; the
/// aside shot is pinned to Tern 0.9.13 (`tern --version`: `tern 0.9.13 (8c6dfbd)`), and the layout classes were
/// checked with `tern shot` on Tern 0.9.45. The wordmark selector is written three times so it outranks Tern's phone sheet
/// (`html.tn-phone .sf-main ...`), which sets the same props on the main column.
pub fn style() -> Vec<u8> {
    let mut frames = tsp::frame(
        "s",
        &format!(
            r#"{{"sf":"{SURFACE}","name":"aside","css":".pf-search{{display:none}}.pf-head{{display:none}}.pf-none{{display:none}}"}}"#
        ),
    );
    let layout = json_string(
        r#".sf-status{width:100%;margin-left:auto;margin-right:auto}[data-id="main.startup.t"][data-id="main.startup.t"][data-id="main.startup.t"]{font-family:var(--mono);white-space:pre;overflow:hidden}"#,
    );
    frames.extend(tsp::frame(
        "s",
        &format!(r#"{{"sf":"{SURFACE}","name":"layout","css":{layout}}}"#),
    ));
    frames
}

/// Brings the cache up to this draw. The id base moves first, when the entries the last draw started with have moved. Then
/// the cache is dropped when an input of its nodes changed, or when this draw has no revs for every entry (the nodes are
/// then built each time), and it is cut to the entries there are.
fn prepare(sent: &mut Sent, screen: &ChatScreen<'_>, look: &Look) {
    let revs = screen.entry_revs;
    let by_rev = revs.len() == screen.entries.len();
    if by_rev {
        shift_base(sent, revs);
    }
    let tool_busy = screen
        .busy
        .is_some_and(|busy| busy.phase == BusyPhase::Tool);
    let current = sent.key.as_ref().is_some_and(|key| {
        key.look == *look
            && key.expanded_thinking == screen.expanded_thinking
            && key.expanded_bodies == screen.expanded_bodies
            && key.tool_busy == tool_busy
            && key.base == sent.base
    });
    if !current {
        sent.key = Some(Key {
            look: look.clone(),
            expanded_thinking: screen.expanded_thinking,
            expanded_bodies: screen.expanded_bodies,
            tool_busy,
            base: sent.base,
        });
        sent.nodes.clear();
    }
    sent.revs.clear();
    if by_rev {
        sent.revs.extend_from_slice(revs);
        sent.nodes.truncate(screen.entries.len());
    } else {
        sent.nodes.clear();
    }
}

/// Moves the id base when the entries moved. A page of older entries put in front shifts every index, so the base moves
/// by how far the entry the last draw started with moved: the first of the last draw's first two revs found in the new revs,
/// at `p` where it was at `q`, adds `p - q`. Neither found resets the base to 0.
fn shift_base(sent: &mut Sent, revs: &[u64]) {
    let Some(first) = sent.revs.first() else {
        return;
    };
    if revs.first() == Some(first) {
        return;
    }
    let moved = sent
        .revs
        .iter()
        .take(2)
        .enumerate()
        .find_map(|(was, rev)| revs.iter().position(|now| now == rev).map(|now| (now, was)));
    sent.base = match moved {
        Some((now, was)) => sent.base + now as i64 - was as i64,
        None => 0,
    };
}

/// The stable number of entry `index`: its index less the id base. It keeps its id while older entries are put in front.
fn stable_index(index: usize, base: i64) -> i64 {
    index as i64 - base
}

/// Whether a node with `id` is in `nodes` or below them.
fn has_node(nodes: &[Arc<Node>], id: &str) -> bool {
    nodes
        .iter()
        .any(|node| node.id == id || has_node(&node.children, id))
}

/// The element the keys belong on: the open ask's answer editor, none while an ask shows its option list, else the composer
/// when it holds the keys.
fn focus_target(screen: &ChatScreen<'_>) -> Option<&'static str> {
    match &screen.ask {
        Some(view) if view.editor.is_some() => Some("dock.ask.ed"),
        Some(_) => None,
        None => screen.composer_focused.then_some("dock.ed"),
    }
}

/// The `focus` op that puts the keys on `target`, or on none.
fn focus_op(target: Option<&str>) -> String {
    match target {
        Some(id) => format!(r#"["focus",{}]"#, json_string(id)),
        None => r#"["focus",null]"#.to_owned(),
    }
}

/// Two nodes with the same id and kind, and the same text presence, can be diffed in place.
fn same_node(old: &Node, new: &Node) -> bool {
    old.kind == new.kind && old.text.is_some() == new.text.is_some()
}

/// The ops that turn the children `old` of `parent` into `new`, matched by id. A matched child (`same_node`) stays and
/// `diff_node` writes its change. A child only in `new` is added before the next matched child after it, or at the end of
/// the list when none follows, and the adds go out in `new`'s order. The anchor is always a child already on the surface,
/// never one added in the same frame, so a first frame (every child new) sends only null anchors, the appends Tern draws.
/// A child only in `old` is deleted. When the matched children come in a different order, all of them are deleted and
/// added again in `new`'s order. A matched child that is the same node (`Arc::ptr_eq`) is unchanged, so it is not diffed.
fn diff_children(parent: &str, old: &[Arc<Node>], new: &[Arc<Node>], ops: &mut Vec<String>) {
    let old_by_id: HashMap<&str, &Arc<Node>> = old
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    let kept: HashMap<&str, &Arc<Node>> = new
        .iter()
        .filter_map(|node| {
            let old_node = *old_by_id.get(node.id.as_str())?;
            same_node(old_node, node).then_some((node.id.as_str(), old_node))
        })
        .collect();
    let reordered = old
        .iter()
        .filter(|node| kept.contains_key(node.id.as_str()))
        .map(|node| &node.id)
        .ne(new
            .iter()
            .filter(|node| kept.contains_key(node.id.as_str()))
            .map(|node| &node.id));
    let kept = if reordered { HashMap::new() } else { kept };
    for node in old {
        if !kept.contains_key(node.id.as_str()) {
            ops.push(format!(r#"["del",{}]"#, json_string(&node.id)));
        }
    }
    let mut anchor: Option<&str> = None;
    let mut anchors = vec![None; new.len()];
    for (slot, node) in anchors.iter_mut().zip(new).rev() {
        *slot = anchor;
        if kept.contains_key(node.id.as_str()) {
            anchor = Some(node.id.as_str());
        }
    }
    for (node, before) in new.iter().zip(anchors) {
        match kept.get(node.id.as_str()) {
            Some(old_node) if !Arc::ptr_eq(old_node, node) => diff_node(old_node, node, ops),
            Some(_) => {}
            None => ops.push(add_op(parent, node, before)),
        }
    }
}

/// The prop names `props` carries at its top level, in order. `props` is a JSON object's body without its braces.
fn prop_names(props: &str) -> Vec<&str> {
    let bytes = props.as_bytes();
    let mut names = Vec::new();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            // A value string carries no names, and may hold braces or escaped quotes: skip to its closing quote,
            // honouring `\` escapes so `x\"` does not end the string early and misread later keys as removed.
            b'"' => {
                let mut end = i + 1;
                while end < bytes.len() {
                    match bytes[end] {
                        b'\\' => end += 1,
                        b'"' => break,
                        _ => {}
                    }
                    end += 1;
                }
                if depth == 0 && bytes.get(end + 1) == Some(&b':') {
                    names.push(&props[i + 1..end]);
                }
                i = end;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    names
}

/// The props body a `set` sends for `old` changed to `new`: the new props, plus an explicit `null` for each name the new
/// props drop. Tern removes a prop only on an explicit `null` (`documents.md`, frame ops), so a name left out would keep
/// its old value (a reply's `interrupted` once a normal reply takes the same `main.m{i}`).
fn merged_props(old: &Node, new: &Node) -> String {
    let mut props = new.props.clone();
    let now = prop_names(&new.props);
    for name in prop_names(&old.props) {
        if now.contains(&name) {
            continue;
        }
        if !props.is_empty() {
            props.push(',');
        }
        props.push_str(&format!(r#""{name}":null"#));
    }
    props
}

/// The ops that turn `old` into `new`, two nodes `same_node` accepts: one `set` with the props that changed and, on a
/// `seg`, its changed text (a `seg` takes text by `set`, since the `text` op works only on text, md, code, ansi, math, editor,
/// input, shimmer and el). Other kinds take a changed text as a `text` append when it only grew (a streamed token), else
/// a `text` replace. Then the children.
fn diff_node(old: &Node, new: &Node, ops: &mut Vec<String>) {
    let mut body = if old.props != new.props {
        merged_props(old, new)
    } else {
        String::new()
    };
    let mut text_op = None;
    match (&old.text, &new.text) {
        (Some(was), Some(now)) if was != now && new.kind == "seg" => {
            if !body.is_empty() {
                body.push(',');
            }
            body.push_str(&format!(r#""text":{}"#, json_string(now)));
        }
        (Some(was), Some(now)) if was != now => {
            text_op = Some(match now.strip_prefix(was.as_str()) {
                Some(added) => format!(
                    r#"["text",{},"append",{}]"#,
                    json_string(&new.id),
                    json_string(added)
                ),
                None => format!(
                    r#"["text",{},"replace",{}]"#,
                    json_string(&new.id),
                    json_string(now)
                ),
            });
        }
        _ => {}
    }
    if !body.is_empty() {
        ops.push(format!(r#"["set",{},{{{body}}}]"#, json_string(&new.id)));
    }
    ops.extend(text_op);
    diff_children(&new.id, &old.children, &new.children, ops);
}

/// The `add` op for `node` under `parent`, placed before the child `before` (end of the list when None), with its whole subtree.
fn add_op(parent: &str, node: &Node, before: Option<&str>) -> String {
    let mut body = String::new();
    node.write_json(&mut body);
    let before = before.map_or_else(|| "null".to_owned(), json_string);
    format!(
        r#"["add",{},{},{},{}]"#,
        json_string(&node.id),
        json_string(parent),
        before,
        body
    )
}

/// The surface's tree for one screen. Every loaded entry becomes a node, except the ones `rules_native::hidden` drops:
/// the parts of a turn, its thinking blocks, tool calls and assistant replies, are children of one `col` `reply` part,
/// `main.turn{n}`, which sits where its first child falls. `n` is the stable number of the user message preceding it, or of
/// that first grouped child when no user message precedes it. Standalone notices, errors, interrupts, messages and pointers
/// stay top-level cards. Under Tern's chat surface the user's message is a `prompt` part, each turn a `reply` part, and the
/// startup block a `welcome` part (`chatPart`). The `earlier` button sits at the top of `main` when older messages are not
/// loaded. The dock holds the open popup list, the open ask, then the composer, the editor node that carries the chat draft.
/// Each card, tool node, the approval node, the popup and the composer take `max.w` from `width`, the `chat.nativeSurfaceWidth`
/// setting. The startup block fits `pane` cells.
fn tree(screen: &ChatScreen<'_>, look: &Look, sent: &mut Sent, pane: u16) -> Vec<Arc<Node>> {
    let width = look.native_surface_width.as_str();
    let base = sent.base;
    let mut children: Vec<Arc<Node>> = Vec::new();
    // The empty chat's startup block (the wordmark) is one inset card above the entries; `style()`'s sheet keeps its
    // rows as lines (no wrap prop: Tern's own cut drops rows). Colours are not sent.
    if let Some(block) = &screen.startup {
        let surface = startup_surface(width, look.startup_lettering, pane);
        let lines =
            look.startup_lettering
                .lines(surface, usize::MAX, &block.header, &block.palette);
        let rows = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .map(|row| row.chars().filter(|c| !c.is_control()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        children.push(Arc::new(Node {
            id: "main.startup".to_owned(),
            kind: "card",
            props: format!(
                r#""key":"startup","variant":"bare","inset":true,"chatPart":"welcome",{max}"#,
                max = startup_max(surface)
            ),
            text: None,
            children: vec![Arc::new(Node {
                id: "main.startup.t".to_owned(),
                kind: "text",
                props: r#""key":"t""#.to_owned(),
                text: Some(rows),
                children: Vec::new(),
            })],
        }));
    }
    if screen.earlier {
        children.push(Arc::new(earlier_node()));
    }
    // Each grouped entry's turn id `n`: the index of the user message preceding it whether in the view or not, or
    // of its first grouped child when no user message precedes it, so the id stays stable as the view scrolls. A standalone
    // resets `base` to `None` below.
    let mut bases = vec![None; screen.entries.len()];
    let mut turn_base: Option<usize> = None;
    for (i, entry) in screen
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| !super::rules_native::hidden(entry, look))
    {
        match entry {
            Entry::User { .. } => turn_base = Some(i),
            Entry::Thinking { .. }
            | Entry::Tool(_)
            | Entry::Assistant { .. }
            | Entry::Handover { .. } => {
                let b = *turn_base.get_or_insert(i);
                bases[i] = Some(b);
            }
            _ => turn_base = None,
        }
    }
    // The open reply part, built here and closed into `children` when a standalone entry or the end comes.
    let mut turn: Option<Node> = None;
    for (i, entry) in screen.entries.iter().enumerate() {
        if super::rules_native::hidden(entry, look) {
            continue;
        }
        let Some(node) = entry_node(sent, screen, look, i, entry, width, base) else {
            continue;
        };
        let grouped = matches!(
            entry,
            Entry::Thinking { .. }
                | Entry::Tool(_)
                | Entry::Assistant { .. }
                | Entry::Handover { .. }
        );
        if grouped {
            let key = stable_index(bases[i].unwrap_or(i), base);
            let open = turn.get_or_insert_with(|| turn_node(key, width));
            if matches!(entry, Entry::Assistant { interrupted: true, .. }) {
                open.props = turn_props(width, true);
            }
            open.children.push(node);
        } else {
            // A standalone entry closes the turn, so a later tool or reply keeps transcript order instead of joining a turn above this node.
            close_turn(&mut turn, &mut children);
            children.push(node);
        }
    }
    close_turn(&mut turn, &mut children);
    if let Some(row) = screen.approval {
        let joined = row.body.join(" ");
        let target = if joined.is_empty() {
            row.tool_name.to_owned()
        } else {
            joined
        };
        let target = json_string(&target);
        children.push(Arc::new(Node {
            id: "main.approval".to_owned(),
            kind: "tool",
            props: format!(
                r#""key":"approval","name":{},"target":{target},"status":"ask","ask":{{"text":{target},"scopes":[{{"id":"once","label":"Once"}}]}},{max}"#,
                json_string(row.tool_name),
                max = max_w(width),
            ),
            text: None,
            children: Vec::new(),
        }));
    }
    let main_node = Node {
        id: "main".to_owned(),
        kind: "col",
        props: String::new(),
        text: None,
        children: hud_node(screen, look)
            .into_iter()
            .map(Arc::new)
            .chain(children)
            .collect(),
    };
    let dock_node = Node {
        id: "dock".to_owned(),
        kind: "col",
        props: String::new(),
        text: None,
        children: dock_children(screen, width, look)
            .into_iter()
            .map(Arc::new)
            .collect(),
    };
    let mut roots = vec![Arc::new(main_node), Arc::new(dock_node)];
    if let Some(view) = screen
        .panel
        .filter(|view| matches!(view.mode, PanelMode::Docked | PanelMode::Popup))
    {
        roots.push(Arc::new(layer_node(view)));
    }
    roots
}

/// Closes the open reply part into `children`, after the entries that came before it.
fn close_turn(turn: &mut Option<Node>, children: &mut Vec<Arc<Node>>) {
    if let Some(node) = turn.take() {
        children.push(Arc::new(node));
    }
}

/// The node of entry `i`, its card, part or tool node, the same node while its rev holds. A draw with revs for every entry
/// reads and fills `sent.nodes`; any other draw builds it. `None` when the entry draws nothing (hidden thinking with no label).
fn entry_node(
    sent: &mut Sent,
    screen: &ChatScreen<'_>,
    look: &Look,
    i: usize,
    entry: &Entry,
    width: &str,
    base: i64,
) -> Option<Arc<Node>> {
    let by_rev = screen.entry_revs.len() == screen.entries.len();
    let rev = by_rev.then(|| screen.entry_revs[i]);
    if let Some(rev) = rev
        && let Some(Some((cached, node))) = sent.nodes.get(i)
        && *cached == rev
    {
        return Some(node.clone());
    }
    let node = Arc::new(entry_build(
        screen,
        look,
        stable_index(i, base),
        entry,
        width,
    )?);
    if let Some(rev) = rev {
        if sent.nodes.len() <= i {
            sent.nodes.resize(i + 1, None);
        }
        sent.nodes[i] = Some((rev, node.clone()));
    }
    Some(node)
}

/// The node of an entry, keyed by its stable number `key`.
fn entry_build(
    screen: &ChatScreen<'_>,
    look: &Look,
    key: i64,
    entry: &Entry,
    width: &str,
) -> Option<Node> {
    Some(match entry {
        Entry::User { text, images, .. } => {
            let mut node = card(key, r#""tone":"user","chatPart":"prompt""#, text, width);
            node.children.extend(user_images(key, images));
            node
        }
        Entry::Assistant { text, .. } => assistant(key, text),
        Entry::Thinking {
            text, streaming, cut, ..
        } => {
            let body = thinking_text(text, look)?;
            let open = *streaming || *cut || screen.expanded_thinking;
            thought(key, body, *streaming, open, look, width)
        }
        Entry::Tool(tool) => tool_node(key, tool, screen, look, width),
        Entry::Error { text, count } => {
            let text = if *count > 1 {
                format!("{text} (x{count})")
            } else {
                text.clone()
            };
            card(key, r#""tone":"error""#, &text, width)
        }
        Entry::Notice(text) => card(key, r#""tone":"muted","chatPart":"notice""#, text, width),
        Entry::Handover {
            head,
            more,
            waits,
            full,
        } => {
            if screen.expanded_bodies && !full.is_empty() {
                let readable = Node {
                    id: format!("main.m{key}.full"),
                    kind: "md",
                    props: r#""key":"full""#.to_owned(),
                    text: Some(full.clone()),
                    children: Vec::new(),
                };
                Node {
                    id: format!("main.h{key}"),
                    kind: "col",
                    props: format!(r#""key":{key}"#),
                    text: None,
                    children: vec![Arc::new(readable)],
                }
            } else {
                let text = if *more == 0 {
                    head.clone()
                } else {
                    format!("{head} · {more} more")
                };
                let props = if *waits {
                    r#""chatPart":"notice""#
                } else {
                    r#""tone":"muted","chatPart":"notice""#
                };
                card(key, props, &text, width)
            }
        }
        Entry::Interrupt { head, body, closed } => {
            let (head, props) = match closed {
                Some(short) => (
                    if screen.expanded_bodies { head } else { short },
                    r#""tone":"muted","chatPart":"notice""#,
                ),
                None => (head, r#""tone":"muted""#),
            };
            card(
                key,
                props,
                &super::transcript::interrupt_text(head, body, look, screen.expanded_bodies),
                width,
            )
        }
        Entry::Message(message) => {
            let (head, tone) = match &message.badge {
                Some(badge) => (
                    format!("{} · {}", message.head, badge.word),
                    if badge.failed { "error" } else { "info" },
                ),
                None => (message.head.clone(), "info"),
            };
            let text = format!("{head}\n\n{}", message.body);
            card(key, &format!(r#""tone":"{tone}""#), &text, width)
        }
        Entry::AgentNotes(notes) => card(
            key,
            r#""tone":"muted""#,
            &super::transcript::agent_note_texts(notes, look, screen.expanded_bodies).join("\n\n"),
            width,
        ),
        Entry::Pointers(pointers) => {
            let text = pointers
                .iter()
                .map(|pointer| pointer.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            card(key, r#""tone":"muted""#, &text, width)
        }
    })
}

/// The `earlier` button that loads the older page: its click sends the `earlier` action (`tern docs elements/input`,
/// `actions`), which Frank answers by scrolling to the top and loading.
fn earlier_node() -> Node {
    Node {
        id: "main.earlier".to_owned(),
        kind: "button",
        props: r#""key":"earlier","text":"Load earlier messages","actions":{"click":"earlier"}"#
            .to_owned(),
        text: None,
        children: Vec::new(),
    }
}

/// The brand text of the aside: the panel's name, not the selected tab's.
const PANEL_NAME: &str = "Frank";

/// The docked panel (`PanelMode::Docked`, and `Popup` in the same column) as the surface's `layer` region, which holds
/// one `prefs` node. The spec's Aside docks a `prefs` node in a layer at the pane's right edge and reserves its width
/// (protocol/surfaces.md, Regions, Aside). Its pages are the tab titles with their icons, its page the selected tab. Its
/// children are the rows `PanelView.rows` holds, which Tern draws in the node's `.pf-extra`: the where-it-runs line as a
/// `status`, each other row as a text child, and a row in `open_rows` with an `action` control whose `act` is `agent:{n}`.
fn layer_node(view: &PanelView) -> Node {
    let cols = view.cols.max(view.min_cols);
    let width = format!("{cols}ch");
    let pages = view
        .titles
        .iter()
        .enumerate()
        .map(|(n, title)| {
            let icon =
                page_icon(title).map_or(String::new(), |icon| format!(r#","icon":"{icon}""#));
            format!(r#"{{"id":"t{n}","label":{}{icon}}}"#, json_string(title))
        })
        .collect::<Vec<_>>()
        .join(",");
    let mut rows = view.rows.iter().enumerate();
    let mut children: Vec<Arc<Node>> = Vec::new();
    if view.where_runs
        && let Some((_, line)) = rows.next()
    {
        children.push(Arc::new(status_bar(
            "panel.where",
            "where",
            &plain_line(line),
            &width,
        )));
    }
    children.extend(rows.map(|(n, row)| {
        let control = if view.open_rows.get(n).copied().unwrap_or(false) {
            format!(r#","control":{{"k":"action","act":"agent:{n}","label":"Open"}}"#)
        } else {
            String::new()
        };
        Arc::new(Node {
            id: format!("panel.rows.{n}"),
            kind: "text",
            props: format!(r#""key":{n}{control}"#),
            text: Some(plain_line(row)),
            children: Vec::new(),
        })
    }));
    let page = format!("t{}", view.tab);
    let title = json_string(PANEL_NAME);
    Node {
        id: "layer".to_owned(),
        kind: "col",
        props: String::new(),
        text: None,
        children: vec![Arc::new(Node {
            id: "panel".to_owned(),
            kind: "prefs",
            props: format!(
                r#""title":{title},"pages":[{pages}],"page":"{page}","sections":[{{"id":"agents","page":"{page}","rows":[]}}],{}"#,
                max_w(&width)
            ),
            text: None,
            children,
        })],
    }
}

/// The icon of an aside page, by its tab title, from Tern's icon table (`tern 0.9.13`). Every default tab of either panel
/// design has one, so no default page keeps Tern's slider. A title with no entry keeps Tern's default icon.
fn page_icon(title: &str) -> Option<&'static str> {
    Some(match title {
        "Home" => "grid",
        "Agents" => "users",
        "Inbox" | "Work" => "inbox",
        "Usage" => "activity",
        "Devices" => "server",
        "Models" | "Roles" => "cpu",
        "Extensions" => "puzzle",
        "Settings" | "Config" => "gear",
        "Theme" => "palette",
        "Todos" => "list-checks",
        "Hooks" => "wrench",
        "Sessions" => "folder",
        "Providers" => "cube",
        "Queue" => "clock",
        _ => return None,
    })
}

/// The minimised panel as a card at the transcript's top-right: the rows `panel::draw_hud` builds (the card title, the
/// tab row and summary, the inbox rows, the agent rows, the progress strip and the body), as text, cut to the card's size the
/// way the HUD cuts them. Tern has no float, so the card is a `row` justified to its end above the transcript.
fn hud_node(screen: &ChatScreen<'_>, look: &Look) -> Option<Node> {
    let view = screen.panel.filter(|view| view.mode == PanelMode::Strip)?;
    // None when the HUD draws no card: no rows (unless hudShowEmpty), or an attached frank panel with no decision open.
    let slot = panel::hud_slot(view, &look.panel, u16::MAX, u16::MAX)?;
    let inner = usize::from(slot.size.width).saturating_sub(2);
    let content = usize::from(slot.size.height).saturating_sub(2);
    let hidden = panel::hud_hidden_rows(view, look.panel.theme.panel_todo_card_max_rows, content);
    // The `…N more` row takes the card's last row, as in draw_hud.
    let content = content.saturating_sub(usize::from(hidden.is_some()));
    // The title is the card's first row but takes no content row: the terminal card draws it on
    // its border, so the body gets every content row. It is inserted before the children are built.
    let title = panel::hud_card_title(view);
    let mut rows: Vec<String> = Vec::new();
    if panel::hud_has_tab_row(view) {
        let tabs = view
            .hud_tabs
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let label = view
                    .hud_tab_titles
                    .get(i)
                    .map_or(id.as_str(), String::as_str);
                if i == view.hud_selected_tab {
                    format!("[{label}]")
                } else {
                    label.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("  ");
        rows.push(tabs);
        if let Some(summary) = &view.hud_summary {
            rows.push(summary.clone());
        }
    }
    // The inbox and agent lines share the cap draw_hud gives them, in the rows the tab and summary leave.
    let section = content
        .saturating_sub(rows.len())
        .min(panel::hud_section_cap(
            view,
            look.panel.theme.panel_todo_card_max_rows,
        ));
    let (inbox, _) = panel::hud_inbox_lines(view, look, inner, section);
    let inbox_rows = inbox.len().min(section);
    rows.extend(inbox.iter().take(inbox_rows).map(plain_line));
    let (agents, _) = panel::hud_agent_lines(view, look, inner, section - inbox_rows);
    rows.extend(agents.iter().take(section - inbox_rows).map(plain_line));
    if view.hud_progress_strip
        && let Some(strip) = &view.hud_strip_text
    {
        rows.push(strip.clone());
    }
    let room = content.saturating_sub(rows.len());
    let (body, _) = panel::body_window(view, room, inner, look, hidden.is_none());
    rows.extend(body.iter().map(plain_line));
    if let Some(hidden) = hidden {
        let more = panel::more_line(hidden, look);
        rows.push(plain_line(&panel::clip_row(
            more,
            inner,
            &look.theme.ellipsis,
        )));
    }
    if !title.is_empty() {
        rows.insert(0, title.to_owned());
    }
    let children = rows
        .into_iter()
        .enumerate()
        .map(|(n, text)| {
            Arc::new(Node {
                id: format!("hud.card.{n}"),
                kind: "text",
                props: format!(r#""key":"{n}""#),
                text: Some(text),
                children: Vec::new(),
            })
        })
        .collect();
    Some(Node {
        id: "hud".to_owned(),
        kind: "row",
        props: r#""key":"hud","justify":"end""#.to_owned(),
        text: None,
        children: vec![Arc::new(Node {
            id: "hud.card".to_owned(),
            kind: "card",
            props: format!(
                r#""key":"card",{}"#,
                max_w(&format!("{}ch", slot.size.width))
            ),
            text: None,
            children,
        })],
    })
}

/// A HUD row as text: its spans joined. Tern draws the card, so the row's colours are not sent.
fn plain_line(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// The dock column: the open popup list, then the queued rows (`pending_node`), the status row, the open ask, the composer, the footer's model segment, then the footer's other segments (`footer_node`). This is the rows path's order: the pending rows above the status, status between them and the ask, the ask above the input box.
/// Ask and popup do not open together.
fn dock_children(screen: &ChatScreen<'_>, width: &str, look: &Look) -> Vec<Node> {
    let mut dock: Vec<Node> = screen
        .popup
        .and_then(|list| popup_list(list, width, screen.popup_files))
        .into_iter()
        .collect();
    dock.extend(pending_node(screen, width, look));
    dock.extend(status_node(screen, width, look));
    if let Some(view) = &screen.ask {
        dock.extend(ask_nodes(view, width, look));
    }
    dock.push(composer(screen, width));
    dock.extend(model_node(screen, width, look));
    dock.extend(footer_node(screen, width, look));
    dock
}

/// The slash or `@` file popup as a `list` node above the composer (`dock.pop` or `dock.at`): the rows `SelectList::lines` draws, one `item` each
/// (an informing row with no value is `disabled`), the highlighted row selected, the typed query marked in the
/// names. A row's `detail` is its `SelectList` detail when it has one (the setting's current value), else its
/// hint and description joined. None when the popup draws no row. The header, the `(n/total)` row and the list
/// hint row are not sent.
fn popup_list(list: &SelectList, width: &str, files: bool) -> Option<Node> {
    let (id, key) = if files {
        ("dock.at", "at")
    } else {
        ("dock.pop", "pop")
    };
    let (rows, selected) = list.window_rows();
    if rows.is_empty() {
        return None;
    }
    let children = rows
        .iter()
        .enumerate()
        .map(|(n, row)| {
            let detail = list.detail(&row.value).map_or_else(
                || {
                    [row.hint.as_deref(), row.description.as_deref()]
                        .into_iter()
                        .flatten()
                        .filter(|text| !text.is_empty())
                        .collect::<Vec<_>>()
                        .join("  ")
                },
                str::to_owned,
            );
            Arc::new(Node {
                id: format!("{id}.{n}"),
                kind: "item",
                props: format!(
                    r#""key":"{n}","label":{},"detail":{},"disabled":{}"#,
                    json_string(display_label(row)),
                    json_string(&detail),
                    row.value.is_empty(),
                ),
                text: None,
                children: Vec::new(),
            })
        })
        .collect();
    Some(Node {
        id: id.to_owned(),
        kind: "list",
        props: format!(
            r#""key":"{key}","selected":"{id}.{selected}","filter":{},{max}"#,
            json_string(list.query()),
            max = max_w(width),
        ),
        text: None,
        children,
    })
}

/// The open ask as native nodes: a card `dock.ask.q` with the batch overview and focused question,
/// then the answer editor `dock.ask.ed` or the options (`ask_list`). The terminal-only FX preview is not sent.
fn ask_nodes(view: &AskView<'_>, width: &str, look: &Look) -> Vec<Node> {
    let (progress, count_prefix) = question_leads(view, look);
    let lead = if progress.is_empty() {
        String::new()
    } else {
        format!("{progress} ")
    };
    let text = format!("{lead}{count_prefix}{}", view.question);
    let mut children = Vec::new();
    if view.editor.is_none() {
        children.extend(batch_summary(view, look).enumerate().map(|(index, text)| {
            Arc::new(Node {
                id: format!("dock.ask.q.batch{index}"),
                kind: "text",
                props: format!(r#""key":"batch{index}""#),
                text: Some(text),
                children: Vec::new(),
            })
        }));
    }
    children.push(Arc::new(Node {
        id: "dock.ask.q.t".to_owned(),
        kind: "md",
        props: r#""key":"t""#.to_owned(),
        text: Some(text),
        children: Vec::new(),
    }));
    let question = Node {
        id: "dock.ask.q".to_owned(),
        kind: "card",
        props: format!(r#""key":"askq","tone":"info",{max}"#, max = max_w(width)),
        text: None,
        children,
    };
    let body = match view.editor {
        Some((lines, cursor)) => Some(Node {
            id: "dock.ask.ed".to_owned(),
            kind: "editor",
            props: format!(
                r#""key":"ask","text":{},"cursor":{},"sendable":false,{max}"#,
                json_string(&lines.join("\n")),
                cursor_offset(lines, cursor),
                max = max_w(width),
            ),
            text: None,
            children: Vec::new(),
        }),
        None => ask_list(view, width, look),
    };
    std::iter::once(question).chain(body).collect()
}

/// The options as a `list` `dock.ask` with the cursor option selected. A multi-select question adds the Done row
/// (`ask_done`, no box). Each `item` `dock.ask.{n}` reads `{n}. {box}{label}{recommended}` as the rows path does
/// (`ask_checked`/`ask_unchecked` box, `ask_recommended` suffix unless the label already ends with it); its `detail`
/// is the option's description. None when there is no option row.
fn ask_list(view: &AskView<'_>, width: &str, look: &Look) -> Option<Node> {
    let done = view
        .checked
        .is_some()
        .then_some(look.theme.ask_done.as_str());
    let rows: Vec<(&str, Option<&str>)> = view
        .options
        .iter()
        .map(|(label, description)| (label.as_str(), *description))
        .chain(done.map(|label| (label, None)))
        .collect();
    if rows.is_empty() {
        return None;
    }
    let children = rows
        .iter()
        .enumerate()
        .map(|(n, &(label, description))| {
            let boxed = view
                .checked
                .as_deref()
                .and_then(|checked| checked.get(n))
                .map_or(String::new(), |&on| {
                    let glyph = if on {
                        &look.theme.ask_checked
                    } else {
                        &look.theme.ask_unchecked
                    };
                    format!("{glyph} ")
                });
            let suffix =
                if view.recommended == Some(n) && !label.ends_with(&look.theme.ask_recommended) {
                    look.theme.ask_recommended.as_str()
                } else {
                    ""
                };
            Arc::new(Node {
                id: format!("dock.ask.{n}"),
                kind: "item",
                props: format!(
                    r#""key":"{n}","label":{},"detail":{}"#,
                    json_string(&format!("{}. {boxed}{label}{suffix}", n + 1)),
                    json_string(description.unwrap_or("")),
                ),
                text: None,
                children: Vec::new(),
            })
        })
        .collect();
    Some(Node {
        id: "dock.ask".to_owned(),
        kind: "list",
        props: format!(
            r#""key":"ask","selected":"dock.ask.{}",{max}"#,
            view.cursor.min(rows.len() - 1),
            max = max_w(width),
        ),
        text: None,
        children,
    })
}

/// The composer: the editor node `dock.ed` holding the chat draft, with `max.w` from `width`.
/// `sendable` is true only while the turn is idle, so Tern offers no send while a turn runs. With a Vim mode the node
/// carries the mode's label as `mode`, which turns Tern's native editing off.
fn composer(screen: &ChatScreen<'_>, width: &str) -> Node {
    let mode = screen
        .vim
        .as_ref()
        .map_or(String::new(), |vim| format!(r#","mode":{}"#, json_string(vim.mode.label())));
    Node {
        id: "dock.ed".to_owned(),
        kind: "editor",
        props: format!(
            r#""key":"ed","text":{},"cursor":{},"placeholder":"Message","sendable":{},{max}{mode}"#,
            json_string(&screen.input.join("\n")),
            cursor_offset(screen.input, screen.cursor),
            screen.busy.is_none(),
            max = max_w(width),
        ),
        text: None,
        children: Vec::new(),
    }
}

/// The `max` fragment of a node's `p`: `"max":{"w":<width>}`. Tern reads it only inside `p`; beside `p` it is
/// ignored (checked 2026-11-11 with a hand-written frame). The width is a Tern width
/// string from `chat.nativeSurfaceWidth`, passed through unchanged.
fn max_w(width: &str) -> String {
    format!(r#""max":{{"w":{}}}"#, json_string(width))
}

/// The UTF-16 offset of `cursor` (line, column in chars) in the draft's text joined with `\n`.
fn cursor_offset(lines: &[String], (line, column): (usize, usize)) -> usize {
    let before: usize = lines
        .iter()
        .take(line)
        .map(|text| text.encode_utf16().count() + 1)
        .sum();
    let within: usize = lines.get(line).map_or(0, |text| {
        text.chars().take(column).map(char::len_utf16).sum()
    });
    before + within
}

/// The queued steer and follow-up rows and their hint rows, the rows `pending::row_texts` gives, as one
/// `status` node `dock.pending` with a `seg` child per row, `max.w` inside its `p`. None when nothing is
/// queued, as the painter draws nothing then.
fn pending_node(screen: &ChatScreen<'_>, width: &str, look: &Look) -> Option<Node> {
    if screen.pending.steering.is_empty() && screen.pending.follow_up.is_empty() {
        return None;
    }
    let children = pending::row_texts(&screen.pending, look)
        .into_iter()
        .enumerate()
        .map(|(n, text)| {
            Arc::new(Node {
                id: format!("dock.pending.{n}"),
                kind: "seg",
                props: format!(r#""key":"{n}""#),
                text: Some(text),
                children: Vec::new(),
            })
        })
        .collect();
    Some(Node {
        id: "dock.pending".to_owned(),
        kind: "status",
        props: format!(r#""key":"pending",{max}"#, max = max_w(width)),
        text: None,
        children,
    })
}

/// The status row as a `status` node: the line `screen::status_line` draws, the busy row or the hint. It is
/// not cut to the frame width (Tern lays the text out); `max.w` still bounds it. None when the rows path draws no status row.
fn status_node(screen: &ChatScreen<'_>, width: &str, look: &Look) -> Option<Node> {
    let line = status_line(screen.busy, screen.hint, look, u16::MAX)?;
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    Some(status_bar("dock.status", "status", &text, width))
}

/// The footer's model segment as a `status` node, the string `footer::segment_text` gives the footer row. None when
/// the footer does not list the model segment or no model is set, as the footer row draws nothing then.
fn model_node(screen: &ChatScreen<'_>, width: &str, look: &Look) -> Option<Node> {
    if !look.footer.segments.contains(&Segment::Model) {
        return None;
    }
    let text: String = footer::segment_text(Segment::Model, &screen.footer, look)?
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    Some(status_bar("dock.model", "model", &text, width))
}

/// The footer's other segments as one `status` node `dock.footer`: a `seg` child per segment, in `chat.footer.segments`
/// order, each with the text `footer::segment_text` gives it, the way the footer row draws it. The model is `model_node`'s,
/// so it is skipped here and never sent twice. None when no other segment has text to show.
fn footer_node(screen: &ChatScreen<'_>, width: &str, look: &Look) -> Option<Node> {
    let children: Vec<Arc<Node>> = look
        .footer
        .segments
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, segment)| segment != Segment::Model)
        .filter_map(|(n, segment)| {
            let text: String = footer::segment_text(segment, &screen.footer, look)?
                .into_iter()
                .map(|(text, _)| text)
                .collect();
            (!text.is_empty()).then(|| {
                Arc::new(Node {
                    id: format!("dock.footer.{n}"),
                    kind: "seg",
                    props: format!(r#""key":"{n}""#),
                    text: Some(text),
                    children: Vec::new(),
                })
            })
        })
        .collect();
    (!children.is_empty()).then(|| Node {
        id: "dock.footer".to_owned(),
        kind: "status",
        props: format!(r#""key":"footer",{max}"#, max = max_w(width)),
        text: None,
        children,
    })
}

/// A `status` node holding one `seg` child with `text`, its `max.w` inside `p`.
fn status_bar(id: &str, key: &str, text: &str, width: &str) -> Node {
    Node {
        id: id.to_owned(),
        kind: "status",
        props: format!(r#""key":"{key}",{max}"#, max = max_w(width)),
        text: None,
        children: vec![Arc::new(Node {
            id: format!("{id}.t"),
            kind: "seg",
            props: r#""key":"t""#.to_owned(),
            text: Some(text.to_owned()),
            children: Vec::new(),
        })],
    }
}

/// A card with one markdown child; `props` is the card's own keys after `key`.
fn card(i: i64, props: &str, text: &str, width: &str) -> Node {
    Node {
        id: format!("main.m{i}"),
        kind: "card",
        props: format!(r#""key":{i},{props},{max}"#, max = max_w(width)),
        text: None,
        children: vec![Arc::new(md_child(i, text))],
    }
}

/// The `col` `reply` part `main.turn{key}` that holds one turn's thinking, tool and assistant children.
fn turn_node(key: i64, width: &str) -> Node {
    Node {
        id: format!("main.turn{key}"),
        kind: "col",
        props: turn_props(width, false),
        text: None,
        children: Vec::new(),
    }
}

/// The props of a turn's `reply` part: `"interrupted":true` when an assistant reply in it was cut by Escape. It takes `max.w`
/// from `width` as `card()` does.
fn turn_props(width: &str, interrupted: bool) -> String {
    let max = max_w(width);
    if interrupted {
        format!(r#""chatPart":"reply","interrupted":true,{max}"#)
    } else {
        format!(r#""chatPart":"reply",{max}"#)
    }
}

/// An assistant reply as a child of its turn: a `md` node `main.m{i}` holding the reply's text.
fn assistant(i: i64, text: &str) -> Node {
    Node {
        id: format!("main.m{i}"),
        kind: "md",
        props: format!(r#""key":{i}"#),
        text: Some(text.to_owned()),
        children: Vec::new(),
    }
}

/// The first line of `text`, cut to 120 characters: the header text a tool card shows as its `target` or `preview`.
fn header_text(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(120)
        .collect()
}

/// The markdown child of the entry `i`'s card, holding its text.
fn md_child(i: i64, text: &str) -> Node {
    Node {
        id: format!("main.m{i}.t"),
        kind: "md",
        props: r#""key":"t""#.to_owned(),
        text: Some(text.to_owned()),
        children: Vec::new(),
    }
}

/// The text a thinking block's section carries: its body, or with hidden thinking the hidden label. `None` when the block
/// is hidden and the hidden label is empty, so the block is skipped.
fn thinking_text<'a>(text: &'a str, look: &'a Look) -> Option<&'a str> {
    if look.hide_thinking {
        let label = look.theme.thinking_hidden_label.as_str();
        return (!label.is_empty()).then_some(label);
    }
    Some(text)
}

/// A thinking block as a `section` `thought` part. Shown, its head is the theme's thinking name over a collapsible body
/// `main.m{i}.t` holding `text`, collapsed only when not `open`, and it is `live` while streaming. With hidden thinking
/// the head is `text`, the hidden label, and there is no body.
fn thought(i: i64, text: &str, streaming: bool, open: bool, look: &Look, width: &str) -> Node {
    let max = max_w(width);
    if look.hide_thinking {
        return Node {
            id: format!("main.m{i}"),
            kind: "section",
            props: format!(
                r#""key":{i},"chatPart":"thought","head":{},{max}"#,
                json_string(text)
            ),
            text: None,
            children: Vec::new(),
        };
    }
    let live = if streaming { r#""live":true,"# } else { "" };
    let collapsed = if open { "" } else { r#""collapsed":true,"# };
    Node {
        id: format!("main.m{i}"),
        kind: "section",
        props: format!(
            r#""key":{i},"chatPart":"thought","head":{},"collapsible":true,{collapsed}{live}{max}"#,
            json_string(&look.theme.thinking_name),
        ),
        text: None,
        children: vec![Arc::new(md_child(i, text))],
    }
}

/// Stores the PNG of each pasted image on the screen in Tern's blob cache, ahead of the frame that names it.
/// The `b` frame carries the PNG as base64 and Tern keys it by its SHA-256, so each image is sent once per process:
/// a frame that carries its bytes again would resend a whole screenshot on every change.
fn store_blobs(screen: &ChatScreen<'_>, out: &mut impl Write) -> io::Result<()> {
    let mut stored = STORED.lock().unwrap_or_else(PoisonError::into_inner);
    for entry in screen.entries.iter() {
        let Entry::User { images, .. } = entry else {
            continue;
        };
        for image in images.iter().filter(|image| !image.blob_id.is_empty()) {
            if stored.contains(&image.blob_id) {
                continue;
            }
            out.write_all(&tsp::frame(
                "b",
                &format!("mime=image/png;{}", image.png_base64),
            ))?;
            stored.push(image.blob_id.clone());
        }
    }
    Ok(())
}

/// The images pasted into user message `i`, as children of its card, numbered from 0. Each image has a `text`
/// child `main.m{i}.i{n}.c` with the caption the rows path draws, then, when it has a blob id, an `image` child
/// `main.m{i}.i{n}` naming that blob. The image's `max.w` is the rows path's thumbnail width in columns
/// (`thumb_w`), so Tern draws the same width.
fn user_images(i: i64, images: &[PastedImage]) -> Vec<Arc<Node>> {
    let mut nodes = Vec::new();
    for (n, image) in images.iter().enumerate() {
        nodes.push(Arc::new(Node {
            id: format!("main.m{i}.i{n}.c"),
            kind: "text",
            props: format!(r#""key":"i{n}c""#),
            text: Some(image_caption(image)),
            children: Vec::new(),
        }));
        if !image.blob_id.is_empty() {
            nodes.push(Arc::new(Node {
                id: format!("main.m{i}.i{n}"),
                kind: "image",
                props: format!(
                    r#""key":"i{n}","blob":{},{max}"#,
                    json_string(&image.blob_id),
                    max = max_w(&format!("{}ch", image.thumb_w)),
                ),
                text: None,
                children: Vec::new(),
            }));
        }
    }
    nodes
}

/// The time the busy row writes in this look, for a hint that stands in for that row: the redesign row
/// steps up to minutes and hours, the classic row counts seconds.
pub fn busy_time(secs: u64, look: &Look) -> String {
    if look.redesign {
        footer::elapsed_text(secs, &look.footer)
    } else {
        format!("{secs}s")
    }
}

/// A tool call's node. A pending call is `running` while the turn's busy phase is the tool phase.
/// Its body is one `text` child `main.m{i}.b` holding the lines `tool_card::body_lines` gives; a card with
/// no body has no child. A `task` card has no text body: its children are one `agent` node per row
/// (`lane_node`), or, collapsed with more than one row, the one batch node `lane_batch_node` gives.
/// `expanded_bodies` is already on `screen`, so the Lanes arm reads it from there.
fn tool_node(i: i64, tool: &ToolCard, screen: &ChatScreen<'_>, look: &Look, width: &str) -> Node {
    let status = match tool.status {
        ToolStatus::Pending => {
            if screen
                .busy
                .is_some_and(|busy| busy.phase == BusyPhase::Tool)
            {
                "running"
            } else {
                "pending"
            }
        }
        ToolStatus::Ok => "done",
        ToolStatus::Failed => "error",
        ToolStatus::Cancelled => "cancelled",
    };
    let (children, preview) = match &tool.body {
        CardBody::Lanes(rows) if !screen.expanded_bodies && rows.len() > 1 => (
            vec![Arc::new(lane_batch_node(i, rows, look))],
            None,
        ),
        CardBody::Lanes(rows) => (
            rows.iter()
                .enumerate()
                .map(|(n, row)| Arc::new(lane_node(i, n, row, look, screen.expanded_bodies)))
                .collect::<Vec<Arc<Node>>>(),
            None,
        ),
        _ => {
            let body = tool_card::body_lines(tool, look, screen.expanded_bodies);
            let preview = body.first().map(|line| header_text(line));
            let children = if body.is_empty() {
                Vec::new()
            } else {
                vec![Arc::new(Node {
                    id: format!("main.m{i}.b"),
                    kind: "text",
                    props: r#""key":"b""#.to_owned(),
                    text: Some(body.join("\n")),
                    children: Vec::new(),
                })]
            };
            (children, preview)
        }
    };
    let preview = preview.map_or(String::new(), |line| {
        format!(r#","preview":{}"#, json_string(&line))
    });
    let target = json_string(&header_text(&tool.args));
    let max = max_w(width);
    Node {
        id: format!("main.m{i}"),
        kind: "tool",
        props: format!(
            r#""key":{i},"name":{},"target":{target},"status":"{status}","collapsible":true,"collapsed":true{preview},{max}"#,
            json_string(&tool.name),
        ),
        text: None,
        children,
    }
}

/// The one `agent` node a collapsed multi-child `task` card draws in place of a node per child: its
/// `text` child `main.m{i}.batch.t` holds the one summary line `tool_card::lane_summary` (and so
/// `tool_card::lane_rows`' collapsed arm) draws, so the two surfaces cannot drift. Named `batch` with
/// status `running` while any child runs, else `done`.
fn lane_batch_node(i: i64, rows: &[LaneRow], look: &Look) -> Node {
    let status = match rows.iter().map(|row| row.status).reduce(|acc, status| match (acc, status) {
        (LaneStatus::Running, _) | (_, LaneStatus::Running) => LaneStatus::Running,
        (LaneStatus::Failed, _) | (_, LaneStatus::Failed) => LaneStatus::Failed,
        (LaneStatus::Cancelled, _) | (_, LaneStatus::Cancelled) => LaneStatus::Cancelled,
        _ => LaneStatus::Done,
    }) {
        Some(LaneStatus::Running) => "running",
        Some(LaneStatus::Failed) => "failed",
        Some(LaneStatus::Cancelled) => "cancelled",
        _ => "done",
    };
    Node {
        id: format!("main.m{i}.batch"),
        kind: "agent",
        props: format!(r#""key":0,"name":"batch","status":"{status}""#),
        text: None,
        children: vec![Arc::new(Node {
            id: format!("main.m{i}.batch.t"),
            kind: "text",
            props: r#""key":"t""#.to_owned(),
            text: Some({
                let mut line = tool_card::lane_summary(rows, look);
                if let Some(hint) = rows.iter().find_map(|row| row.hint.as_deref())
                    && let Some(hint) = tool_card::lane_hint(hint, look)
                {
                    line.push_str(&look.theme.task_lane_separator);
                    line.push_str(&hint);
                }
                line
            }),
            children: Vec::new(),
        })],
    }
}

/// One child row of a `task` card: an `agent` node in the state its glyph shows (`running`, `done` or
/// `failed`). Its name is a short key built from the row's position, `l{n}`, whatever the child is
/// called: a lane name can be any length, so it goes in the `text` child `main.m{i}.l{n}.f` with the
/// facts, which Tern wraps, as `tool_card::lane_rows` draws it. Its `text` child `main.m{i}.l{n}.t`
/// holds what `tool_card::lane_rows` draws under the facts: the child's newest lines, then the brief
/// when the chat is expanded or the hint when it is not. A collapsed multi-child card never reaches
/// here: `lane_batch_node` stands in for the whole batch.
fn lane_node(i: i64, n: usize, row: &LaneRow, look: &Look, expanded: bool) -> Node {
    let status = match row.status {
        LaneStatus::Running => "running",
        LaneStatus::Done => "done",
        LaneStatus::Failed => "failed",
        LaneStatus::Cancelled => "cancelled",
    };
    let mut lines: Vec<String> = row.tail.iter().map(|line| tool_card::clean(line)).collect();
    if expanded {
        lines.extend(row.brief.iter().cloned());
    } else if let Some(hint) = row.hint.as_deref().and_then(|hint| tool_card::lane_hint(hint, look)) {
        lines.push(hint);
    }
    let mut children = vec![Arc::new(Node {
        id: format!("main.m{i}.l{n}.f"),
        kind: "text",
        props: r#""key":"f""#.to_owned(),
        text: Some(format!(
            "{}{}{}",
            row.name, look.theme.task_lane_separator, row.lead
        )),
        children: Vec::new(),
    })];
    if !lines.is_empty() {
        children.push(Arc::new(Node {
            id: format!("main.m{i}.l{n}.t"),
            kind: "text",
            props: r#""key":"t""#.to_owned(),
            text: Some(lines.join("\n")),
            children: Vec::new(),
        }));
    }
    Node {
        id: format!("main.m{i}.l{n}"),
        kind: "agent",
        props: format!(
            r#""key":{n},"name":{},"status":"{status}""#,
            json_string(&format!("l{n}")),
        ),
        text: None,
        children,
    }
}

impl Node {
    /// The `p` object: the props, plus `text` on a markdown child.
    fn p(&self) -> String {
        match &self.text {
            None => format!("{{{}}}", self.props),
            Some(text) => format!("{{{},\"text\":{}}}", self.props, json_string(text)),
        }
    }

    /// Writes the node as a TSP node object. `p` and `c` are written only when they are set.
    fn write_json(&self, out: &mut String) {
        let _ = write!(out, r#"{{"id":"{}","k":"{}""#, self.id, self.kind);
        if !self.props.is_empty() || self.text.is_some() {
            let _ = write!(out, r#","p":{}"#, self.p());
        }
        if !self.children.is_empty() {
            out.push_str(r#","c":["#);
            for (n, child) in self.children.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                child.write_json(out);
            }
            out.push(']');
        }
        out.push('}');
    }
}

/// A JSON string literal. Quote, backslash and control characters are escaped; every other
/// character is written as it is.
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

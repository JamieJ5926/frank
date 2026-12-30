//! Accessibility snapshots and reference resolution for one browser page.
//!
//! A prompt-facing `observe` returns a hierarchical, human- and model-readable accessibility tree
//! whose actionable nodes carry opaque `ref` tokens. Later calls (`click`, `type`, `fill`,
//! `press`) take one of those tokens instead of a CSS selector. This module owns only the token
//! bookkeeping: it parses the raw `Accessibility.getFullAXTree` payload and maps a token back to
//! the numeric backend DOM node id a caller then hands to `DOM.resolveNode`. It has no CDP or
//! transport dependency, so its behavior is fully exercisable from a JSON fixture.
//!
//! Tokens embed the page `incarnation`, the snapshot `generation`, and the node `ordinal`
//! (`e{ordinal}:g{generation}:i{incarnation}`). A token from another page fails the incarnation
//! check, and a token from a superseded snapshot fails the generation check, so a stale or
//! foreign reference can never resolve.
//!
//! Source: old Frank b134a9536, crates/frank_browser/src/accessibility.rs.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

/// Reference state for a single `CdpPage`.
///
/// `incarnation` must be unique per page (an in-process counter is enough) so that a token minted
/// for one page can always be told apart from a token minted for another. Every `observe` and
/// every `invalidate` advances the generation and drops the previous generation's tokens.
#[derive(Debug)]
pub(crate) struct RefState {
    incarnation: u64,
    generation: u64,
    /// The deepest AX level `observe` walks. The walk recurses once per level, so a deeper tree is
    /// refused rather than allowed to overflow the stack.
    max_depth: usize,
    /// Token -> backend DOM node id, valid only for the current generation.
    targets: HashMap<String, i64>,
}

impl RefState {
    pub(crate) fn new(incarnation: u64, max_depth: usize) -> Self {
        Self {
            incarnation,
            generation: 0,
            max_depth,
            targets: HashMap::new(),
        }
    }

    /// Drop every reference and advance the generation, so every token handed out so far
    /// resolves to a stale-reference error. Called when a navigation or a page-initiated document
    /// change makes prior snapshots meaningless.
    pub(crate) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.targets.clear();
    }

    /// Parse one `Accessibility.getFullAXTree` payload into a hierarchical tree and mint a fresh
    /// generation of reference tokens.
    ///
    /// Returns `{"name": <tab name>, "generation": <n>, "tree": <root>}`. Each emitted node
    /// carries `role`, `name`, `children`, and — only when the backend exposes a DOM node id — an
    /// opaque `ref`.
    pub(crate) fn observe(&mut self, raw: &Value, name: &str) -> Result<Value, String> {
        self.generation = self.generation.wrapping_add(1);
        self.targets.clear();

        let nodes = raw_nodes(raw)?;

        let mut by_id: HashMap<String, &Value> = HashMap::new();
        let mut referenced: HashSet<String> = HashSet::new();
        for &node in &nodes {
            if let Some(id) = node_id(node) {
                by_id.insert(id, node);
            }
            for child in child_ids(node) {
                referenced.insert(child);
            }
        }

        // Roots are the nodes no other node lists as a child; a node with no id can never be a
        // child, so it is a root too.
        let mut roots: Vec<&Value> = Vec::new();
        for &node in &nodes {
            match node_id(node) {
                Some(id) if referenced.contains(&id) => {}
                _ => roots.push(node),
            }
        }

        let mut ordinal = 0usize;
        let mut visited: HashSet<String> = HashSet::new();
        let mut top: Vec<Value> = Vec::new();
        for root in roots {
            self.emit(root, &by_id, &mut visited, &mut ordinal, &mut top, 0)?;
        }

        let tree = if top.len() == 1 {
            top.remove(0)
        } else {
            json!({"role": "root", "name": name, "children": top})
        };
        Ok(json!({"name": name, "generation": self.generation, "tree": tree}))
    }

    /// Resolve a reference token minted by [`observe`](Self::observe) back to the backend DOM node
    /// id it names.
    ///
    /// Rejects a malformed token, a token minted for another page (`incarnation` mismatch), and a
    /// token from a superseded snapshot (`generation` mismatch).
    pub(crate) fn resolve(&self, reference: &str) -> Result<i64, String> {
        if let Some((_, generation, incarnation)) = parse_token(reference) {
            if incarnation != self.incarnation {
                return Err(format!("reference {reference:?} belongs to another page"));
            }
            if generation != self.generation {
                return Err(format!(
                    "stale reference {reference:?}: observe the page again"
                ));
            }
            if let Some(id) = self.targets.get(reference) {
                return Ok(*id);
            }
        }
        Err(format!("unknown reference {reference:?}"))
    }

    /// Emit one AX node, hoisting the children of an ignored node to the nearest emitted ancestor
    /// so hidden wrappers never hide their content.
    fn emit(
        &mut self,
        node: &Value,
        by_id: &HashMap<String, &Value>,
        visited: &mut HashSet<String>,
        ordinal: &mut usize,
        out: &mut Vec<Value>,
        depth: usize,
    ) -> Result<(), String> {
        if depth > self.max_depth {
            return Err(format!(
                "accessibility tree is deeper than the {} level limit",
                self.max_depth
            ));
        }
        if let Some(id) = node_id(node)
            && !visited.insert(id)
        {
            return Ok(());
        }
        if node
            .get("ignored")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return self.emit_children(node, by_id, visited, ordinal, out, depth);
        }

        let mut object = Map::new();
        object.insert("role".to_owned(), Value::String(role_of(node)));
        object.insert("name".to_owned(), Value::String(name_of(node)));
        if let Some(backend) = backend_id(node) {
            let token = format!("e{}:g{}:i{}", *ordinal, self.generation, self.incarnation);
            *ordinal += 1;
            self.targets.insert(token.clone(), backend);
            object.insert("ref".to_owned(), Value::String(token));
        }
        let mut children = Vec::new();
        self.emit_children(node, by_id, visited, ordinal, &mut children, depth)?;
        object.insert("children".to_owned(), Value::Array(children));
        out.push(Value::Object(object));
        Ok(())
    }

    /// Emit the children of `node`, one level below it.
    fn emit_children(
        &mut self,
        node: &Value,
        by_id: &HashMap<String, &Value>,
        visited: &mut HashSet<String>,
        ordinal: &mut usize,
        out: &mut Vec<Value>,
        depth: usize,
    ) -> Result<(), String> {
        for child in child_ids(node) {
            if let Some(&child_node) = by_id.get(&child) {
                self.emit(child_node, by_id, visited, ordinal, out, depth + 1)?;
            }
        }
        Ok(())
    }
}

/// How many nodes of a snapshot tree carry a `ref`, so a caller can report the snapshot without
/// walking the tree itself.
pub(crate) fn actionable_count(tree: &Value) -> usize {
    let own = usize::from(tree.get("ref").is_some_and(Value::is_string));
    own + tree
        .get("children")
        .and_then(Value::as_array)
        .map(|children| children.iter().map(actionable_count).sum())
        .unwrap_or(0)
}

/// The node array of an `Accessibility.getFullAXTree` result, accepting either the
/// `{"nodes": [...]}` result object or the bare array.
fn raw_nodes(raw: &Value) -> Result<Vec<&Value>, String> {
    match raw {
        Value::Array(nodes) => Ok(nodes.iter().collect()),
        Value::Object(_) => raw
            .get("nodes")
            .and_then(Value::as_array)
            .map(|nodes| nodes.iter().collect())
            .ok_or_else(|| "accessibility snapshot has no nodes".to_owned()),
        _ => Err("accessibility snapshot is not an object".to_owned()),
    }
}

fn node_id(node: &Value) -> Option<String> {
    id_string(node.get("nodeId")?)
}

fn child_ids(node: &Value) -> Vec<String> {
    node.get("childIds")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(id_string).collect())
        .unwrap_or_default()
}

fn id_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn role_of(node: &Value) -> String {
    ax_value(node, "role").unwrap_or_default()
}

fn name_of(node: &Value) -> String {
    ax_value(node, "name").unwrap_or_default()
}

/// Read an `AXValue` field (`{"type": ..., "value": "..."}`), tolerating a plain string as well.
fn ax_value(node: &Value, key: &str) -> Option<String> {
    let value = node.get(key)?;
    value.as_str().map(str::to_owned).or_else(|| {
        value
            .get("value")
            .and_then(Value::as_str)
            .map(str::to_owned)
    })
}

/// The backend DOM node id that makes a node actionable; an AX node with none gets no `ref`.
fn backend_id(node: &Value) -> Option<i64> {
    node.get("backendDOMNodeId").and_then(Value::as_i64)
}

fn parse_token(token: &str) -> Option<(usize, u64, u64)> {
    let mut parts = token.split(':');
    let ordinal = parts.next()?.strip_prefix('e')?.parse::<usize>().ok()?;
    let generation = parts.next()?.strip_prefix('g')?.parse::<u64>().ok()?;
    let incarnation = parts.next()?.strip_prefix('i')?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((ordinal, generation, incarnation))
}


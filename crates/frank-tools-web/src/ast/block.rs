//! Source: donor repo crates/frank_ast/src/block.rs at b134a9536, lines 39-70
//! (first_content_column, node_start_line, node_content_end_line), 72-123 (block_range_at),
//! 125-214 (normalize_ranges, is_visible, collect_boundaries, enclosing_block_boundaries).

use std::collections::BTreeSet;

use tree_sitter::{Node, Point, TreeCursor};

use super::parse_tree;
use frank_ast::ast::language::Language;

/// Lines are 1-based. Returns the start and content-end line of the outermost named block that
/// starts on `line`, or `None` if no clean block starts there.
pub(crate) fn block_range_at(source: &str, lang: Language, line: u32) -> Option<(u32, u32)> {
    if line == 0 || source.is_empty() {
        return None;
    }
    let row = (line - 1) as usize;
    let col = first_content_column(source, row)?;
    let tree = parse_tree(source, lang).ok()?;
    let root = tree.root_node();
    let leaf =
        root.named_descendant_for_point_range(Point::new(row, col), Point::new(row, col + 1))?;
    if leaf.start_position().row != row {
        return None;
    }

    let mut node = leaf;
    while let Some(parent) = node.parent() {
        if parent.id() == root.id() || parent.start_position().row != row {
            break;
        }
        node = parent;
    }
    if node.has_error() {
        return None;
    }
    Some((node_start_line(node), node_content_end_line(node)))
}

/// Ranges are 1-based inclusive. Returns the sorted unique lines outside the visible
/// ranges where a block that straddles the visible region begins or ends. `None` when
/// the file does not parse cleanly.
pub(crate) fn enclosing_block_boundaries(
    source: &str,
    lang: Language,
    ranges: &[(u32, u32)],
) -> Option<Vec<u32>> {
    let merged = normalize_ranges(ranges);
    if source.is_empty() || merged.is_empty() {
        return Some(Vec::new());
    }
    let tree = parse_tree(source, lang).ok()?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut boundaries = BTreeSet::new();
    let mut cursor = root.walk();
    collect_boundaries(&mut cursor, &merged, &mut boundaries);
    Some(boundaries.into_iter().collect())
}

pub(crate) fn node_start_line(node: Node<'_>) -> u32 {
    node.start_position().row as u32 + 1
}

/// A node that ends at column 0 finished on the previous line.
pub(crate) fn node_content_end_line(node: Node<'_>) -> u32 {
    let end = node.end_position();
    if end.column == 0 && end.row > node.start_position().row {
        end.row as u32
    } else {
        end.row as u32 + 1
    }
}

fn first_content_column(source: &str, row: usize) -> Option<usize> {
    let line = source.split('\n').nth(row)?;
    line.char_indices()
        .find(|(_, ch)| !ch.is_whitespace())
        .map(|(index, _)| index)
}

fn normalize_ranges(ranges: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut sorted: Vec<(u32, u32)> = ranges
        .iter()
        .copied()
        .filter(|&(start, end)| start > 0 && end >= start)
        .collect();
    sorted.sort_unstable();

    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(sorted.len());
    for (start, end) in sorted {
        if let Some(last) = merged.last_mut()
            && start <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(end);
            continue;
        }
        merged.push((start, end));
    }
    merged
}

fn is_visible(merged: &[(u32, u32)], line: u32) -> bool {
    merged
        .binary_search_by(|&(start, end)| {
            if line < start {
                std::cmp::Ordering::Greater
            } else if line > end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

fn collect_boundaries(cursor: &mut TreeCursor<'_>, merged: &[(u32, u32)], out: &mut BTreeSet<u32>) {
    let node = cursor.node();
    if node.is_named() && node.parent().is_some() {
        let start = node_start_line(node);
        let end = node_content_end_line(node);
        if end > start {
            let start_visible = is_visible(merged, start);
            let end_visible = is_visible(merged, end);
            if start_visible != end_visible {
                out.insert(if start_visible { end } else { start });
            }
        }
    }
    if cursor.goto_first_child() {
        loop {
            collect_boundaries(cursor, merged, out);
            if !cursor.goto_next_sibling() {
                break;
            }
        }
        cursor.goto_parent();
    }
}

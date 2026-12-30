//! `tree_demo`: renders a fixed session tree through [`frank_tui::TreeList`].
//!
//! Usage: `tree_demo [--filter <name>]`, where `<name>` is one of `default`,
//! `noTools`, `user`, `labeled`, `all` (pi's `no-tools`, `user-only`, and
//! `labeled-only` also work).

#![allow(unused_crate_dependencies)]

use std::process::ExitCode;

use frank_tui::{FilterMode, TreeEntry, TreeEntryKind, TreeList, TreeStyle};

const USAGE: &str = "usage: tree_demo [--filter <default|noTools|user|labeled|all>]";

fn entry(
    id: &str,
    parent: Option<&str>,
    second: u32,
    kind: TreeEntryKind,
    text: &str,
) -> TreeEntry {
    TreeEntry {
        id: id.to_string(),
        parent_id: parent.map(str::to_string),
        timestamp: format!("2024-01-01T00:00:{second:02}.000Z"),
        kind,
        text: text.to_string(),
        label: None,
    }
}

fn fixture() -> Vec<TreeEntry> {
    vec![
        entry("u1", None, 1, TreeEntryKind::User, "first"),
        entry("a1", Some("u1"), 2, TreeEntryKind::Assistant, "answer"),
        entry("u2", Some("a1"), 3, TreeEntryKind::User, "second"),
        entry("u3", Some("a1"), 4, TreeEntryKind::User, "sibling"),
    ]
}

fn filter_from_args() -> Option<FilterMode> {
    let mut args = std::env::args().skip(1);
    let mut filter = FilterMode::Default;
    while let Some(arg) = args.next() {
        if arg != "--filter" {
            return None;
        }
        filter = FilterMode::from_name(&args.next()?)?;
    }
    Some(filter)
}

fn main() -> ExitCode {
    let Some(filter) = filter_from_args() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let list = TreeList::new(
        fixture(),
        Some("u2".to_string()),
        Some("u2"),
        filter,
        TreeStyle::plain(),
    );
    for row in list.render_within(100, usize::MAX) {
        println!("{row}");
    }
    ExitCode::SUCCESS
}

//! Agent tag colours: one colour per seat and per playbook name, drawn from one palette.

use std::collections::BTreeSet;

use ratatui::style::Color;

use super::agents::seat_role;

/// The grey a section or playbook-header guide keeps, as it always has.
pub(crate) const GUIDE_GREY: Color = Color::Indexed(240);

/// Eight bright cube colours, one per sibling, spread so no two neighbours share a hue; none is
/// `GUIDE_GREY` or the lead magenta `seat_color` returns.
pub(crate) const GUIDE_PALETTE: [Color; 8] = [
    Color::Indexed(81), Color::Indexed(214), Color::Indexed(82), Color::Indexed(213),
    Color::Indexed(51), Color::Indexed(220), Color::Indexed(105), Color::Indexed(141),
];

/// The guide colour of the lane at `sibling_index` among its siblings.
pub(crate) fn guide_color(sibling_index: usize) -> Color {
    GUIDE_PALETTE[sibling_index % GUIDE_PALETTE.len()]
}

/// The palette: 54 bright 256-colour cube entries, none a `state_color` value. Each seat owns one slot
/// of `SEAT_COLORS` (slots 0..29); each playbook without an owner seat owns one of `PLAYBOOK_COLORS` (slots 29..54).
const TAG_PALETTE: [Color; 54] = [
    Color::Indexed(104), Color::Indexed(105), Color::Indexed(110), Color::Indexed(111), Color::Indexed(115),
    Color::Indexed(116), Color::Indexed(117), Color::Indexed(120), Color::Indexed(121), Color::Indexed(122),
    Color::Indexed(123), Color::Indexed(140), Color::Indexed(141), Color::Indexed(145), Color::Indexed(146),
    Color::Indexed(147), Color::Indexed(150), Color::Indexed(151), Color::Indexed(152), Color::Indexed(153),
    Color::Indexed(156), Color::Indexed(157), Color::Indexed(158), Color::Indexed(159), Color::Indexed(175),
    Color::Indexed(176), Color::Indexed(180), Color::Indexed(181), Color::Indexed(182), Color::Indexed(183),
    Color::Indexed(186), Color::Indexed(187), Color::Indexed(188), Color::Indexed(189), Color::Indexed(192),
    Color::Indexed(193), Color::Indexed(194), Color::Indexed(195), Color::Indexed(210), Color::Indexed(211),
    Color::Indexed(212), Color::Indexed(213), Color::Indexed(216), Color::Indexed(217), Color::Indexed(218),
    Color::Indexed(219), Color::Indexed(222), Color::Indexed(223), Color::Indexed(224), Color::Indexed(225),
    Color::Indexed(228), Color::Indexed(229), Color::Indexed(230), Color::Indexed(231),
];

const SEAT_COLORS: &[(&str, usize)] = &[
    ("pot", 0), ("deep", 1), ("lead", 2), ("bug-fixer", 3), ("feature-builder", 4), ("refactorer", 5),
    ("perf-engineer", 6), ("rebaser", 7), ("evaluator", 8), ("explorer", 9), ("researcher", 10),
    ("diagnose", 12), ("implementer", 13), ("mechanical", 14), ("planner", 15),
    ("reviewer", 16), ("verifier", 17), ("lander", 18), ("babysitter", 19), ("capacity-keeper", 20),
    ("heartbeat", 21), ("janitor", 22), ("designer", 23), ("synthesizer", 24), ("watcher", 25),
    ("sonic", 26), ("task", 27), ("root", 28),
];

/// Each playbook's specialist owner seat: an owned playbook takes that seat's colour, so its header matches the seat tag.
const PLAYBOOK_OWNERS: &[(&str, &str)] = &[
    ("bug-fix", "bug-fixer"), ("feature", "feature-builder"), ("review", "reviewer"), ("landing", "lander"),
    ("perf-issue", "perf-engineer"), ("refactoring", "refactorer"), ("rebase-branch", "rebaser"),
    ("research", "researcher"), ("diagnose", "diagnose"), ("verify", "verifier"), ("eval", "evaluator"),
    ("orchestrate", "lead"), ("multi-phase-plan", "planner"),
];

const PLAYBOOK_COLORS: &[(&str, usize)] = &[
    ("authoring-a-skill", 29), ("autonomous-run", 30), ("hillclimb", 35), ("mass-pr-fixes", 38),
    ("overnight", 41), ("pause-safely", 42), ("pr-babysitter", 44), ("pr-factory", 45),
    ("prototype", 46), ("runtime-forensics", 50), ("session-pickup", 51), ("trace-forensics", 52),
    ("visual-parity", 53),
];

/// The project titles' palette: eight xterm-256 hues, none a `TAG_PALETTE`, `GUIDE_PALETTE`, `GUIDE_GREY` or lead
/// value, so a title never matches the seat or playbook heading drawn under it. `Indexed` so the light theme darkens them.
const PROJECT_PALETTE: [Color; 8] = [
    Color::Indexed(204), Color::Indexed(208), Color::Indexed(226), Color::Indexed(46),
    Color::Indexed(37), Color::Indexed(33), Color::Indexed(135), Color::Indexed(171),
];

/// FNV-1a 64 of `key`'s bytes: the same value on every run, so a name keeps its palette slot across restarts.
fn name_hash(key: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A table's colour for `key`; a key the table does not name gets a palette slot by FNV-1a hash of its bytes.
fn table_color(table: &[(&str, usize)], key: &str) -> Color {
    if let Some((_, slot)) = table.iter().find(|(name, _)| *name == key) {
        return TAG_PALETTE[*slot];
    }
    TAG_PALETTE[(name_hash(key) % TAG_PALETTE.len() as u64) as usize]
}

/// The first slot at or after `key`'s hash slot that `taken` leaves free, wrapping round; its hash slot when all are taken.
fn free_slot(key: &str, taken: &[bool]) -> usize {
    let slots = taken.len();
    let home = (name_hash(key) % slots as u64) as usize;
    (0..slots).map(|step| (home + step) % slots).find(|&slot| !taken[slot]).unwrap_or(home)
}

/// The title colour of project `key`, a project's full path, drawn from `PROJECT_PALETTE`. `listed` is the project paths the
/// Agents tree lists, `others` the ones the Sessions surface lists. `listed` resolves first, in sorted order: each name takes
/// its hash slot, else the next free slot, so a project both tabs list draws one colour on both. Then a name only `others`
/// holds takes a free slot among those no shared name holds, in sorted order: a project the Sessions tab does not list spends
/// no Sessions colour, and two names on one surface never share a colour while the palette has a spare.
pub(crate) fn project_colour(key: &str, listed: &BTreeSet<&str>, others: &BTreeSet<&str>) -> Color {
    let mut taken = [false; PROJECT_PALETTE.len()];
    let mut slots = Vec::with_capacity(listed.len());
    for &name in listed {
        let slot = free_slot(name, &taken);
        taken[slot] = true;
        slots.push((name, slot));
    }
    if let Some((_, slot)) = slots.iter().find(|(name, _)| *name == key) {
        return PROJECT_PALETTE[*slot];
    }
    let mut own = [false; PROJECT_PALETTE.len()];
    for &(name, slot) in &slots {
        if others.contains(name) {
            own[slot] = true;
        }
    }
    for &name in others.difference(listed) {
        let slot = free_slot(name, &own);
        if name == key {
            return PROJECT_PALETTE[slot];
        }
        own[slot] = true;
    }
    PROJECT_PALETTE[free_slot(key, &[false; PROJECT_PALETTE.len()])]
}

pub(crate) fn seat_color(seat: &str) -> Color {
    let role = seat_role(seat);
    // Bright magenta outside the shared palette, so the lead stands out and cannot collide with any hashed name.
    if role == "lead" {
        return Color::Indexed(201);
    }
    table_color(SEAT_COLORS, role)
}

pub(super) fn playbook_color(playbook: &str) -> Color {
    if let Some((_, owner)) = PLAYBOOK_OWNERS.iter().find(|(name, _)| *name == playbook) {
        return seat_color(owner);
    }
    table_color(PLAYBOOK_COLORS, playbook)
}


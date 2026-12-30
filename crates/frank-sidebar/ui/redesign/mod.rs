//! Docked tab bodies drawn with the mock design's own layout code.

use ratatui::Frame;
use ratatui::layout::Rect;

pub mod agents;
pub mod devices;
pub mod help;
pub mod roles;
pub mod sessions;
pub mod usage;
pub mod work;

/// Whether the docked redesign draws the tab `id` itself, with the strip and the rule above its body.
pub fn covers(id: &str) -> bool {
    matches!(id, "usage" | "inbox" | "agents" | "models" | "sessions" | "devices")
}

/// Paints the docked tab `id` into `area`: the strip on row 0, the rule under it on row 1 with the active
/// tab lit, then the tab's body from row 2 down. The docked redesign tabs draw no footer.
pub fn paint(frame: &mut Frame<'_>, area: Rect, id: &str, active: usize) {
    crate::ui::strip::render(frame, Rect { height: 1, ..area }, active);
    crate::mock_design::with_docked_theme(|th| {
        crate::mock_design::paint_screen_rule(frame.buffer_mut(), th, area, active);
    });
    paint_body(frame, body_area(area), id);
}

/// The rows of `area` under the strip and its rule.
pub fn body_area(area: Rect) -> Rect {
    let head = area.height.min(2);
    Rect { y: area.y.saturating_add(head), height: area.height - head, ..area }
}

/// Paints the body of the tab `id` into `area`, without the strip and the rule.
pub fn paint_body(frame: &mut Frame<'_>, area: Rect, id: &str) {
    match id {
        "usage" => usage::paint(frame, area),
        "inbox" => work::paint(frame, area),
        "agents" => super::lane_detail::draw_agents(frame, area, agents::paint_tree),
        "models" => roles::paint(frame, area),
        "sessions" => sessions::paint(frame, area),
        "devices" => devices::paint(frame, area),
        _ => {}
    }
}

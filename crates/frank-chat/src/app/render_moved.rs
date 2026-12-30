use super::CardFx;
use frank_settings::fx::FxPresetsSettings;
use frank_tui::fx::{CardLoop, FxEntry, FxPart, FxRunner, FxSurface, FxTargets};
use frank_tui_chat::chat::Viewport;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use std::time::{Duration, Instant};

/// The preview card's entry: the named preset's effect, length and easing. `None` when the preset
/// is unknown or names something the engine does not parse.
fn preview_entry(presets: &FxPresetsSettings, name: &str, colour: u8) -> Option<FxEntry> {
    let (effect, duration_ms, easing) = presets.get(name)?;
    Some(FxEntry {
        effect: effect.parse().ok()?,
        duration_ms,
        easing: easing.parse().ok()?,
        part: FxPart::Whole,
        looping: false,
        colour: Some(colour),
    })
}

/// Paints the effects over one frame: the surface runner over its targets, each pending tool card's
/// loop, and the ask picker's preview loop. A full frame and an effect-only frame both paint through it.
pub(super) fn paint_effects(
    buf: &mut Buffer,
    fx: &mut FxRunner,
    view: Option<&Viewport>,
    preview: Option<&str>,
    card: CardFx<'_>,
    pending: impl Fn(&str) -> bool,
) {
    let no_targets = FxTargets::new();
    fx.process(
        buf,
        view.map_or(&no_targets, |view| &view.fx),
        Instant::now(),
    );
    let tool_entry = fx.entry(FxSurface::ToolRunning);
    let rects = view
        .map(|view| view.pending_rects(tool_entry.part))
        .unwrap_or_default();
    paint_card_loops(
        card.loops,
        card.motion.then_some(tool_entry),
        card.frame,
        &rects,
        pending,
        buf,
        Instant::now(),
    );
    match view.and_then(|view| view.preview).zip(preview) {
        Some((area, preset)) if card.motion => {
            if card.preview.as_ref().is_none_or(|(name, _)| name != preset) {
                *card.preview = preview_entry(card.presets, preset, card.colour)
                    .and_then(|entry| CardLoop::start(entry, card.colour, card.frame))
                    .map(|loop_| (preset.to_owned(), loop_));
            }
            if let Some((_, loop_)) = card.preview.as_mut() {
                loop_.process(buf, area, Instant::now());
            }
        }
        None | Some(_) => *card.preview = None,
    }
}

/// Keeps one [`CardLoop`] per pending tool card and paints each over its card's rect. `entry` is the
/// `fx.toolRunning` entry, `None` while motion is off. A loop whose card is no longer pending is
/// dropped. A card with no rect this frame keeps its loop, which resumes when the card is on screen.
fn paint_card_loops(
    loops: &mut Vec<(String, CardLoop)>,
    entry: Option<FxEntry>,
    frame: Duration,
    rects: &[(String, Rect)],
    pending: impl Fn(&str) -> bool,
    buf: &mut Buffer,
    now: Instant,
) {
    let Some(entry) = entry else {
        loops.clear();
        return;
    };
    let Some(colour) = entry.colour else {
        loops.clear();
        return;
    };
    let repeat = entry.looping || entry.effect.loops();
    // A one-shot with no rect this frame is not processed, so its effect never
    // becomes done and the frame clock would stay armed. Drop it; it starts
    // again when the card is on screen.
    loops.retain(|(id, _)| {
        pending(id) && (repeat || rects.iter().any(|(rect_id, _)| rect_id == id))
    });
    for (id, _) in rects {
        if loops.iter().all(|(known, _)| known != id)
            && let Some(card) = CardLoop::start_repeating(entry, colour, frame, repeat)
        {
            loops.push((id.clone(), card));
        }
    }
    for (id, card) in loops.iter_mut() {
        if let Some((_, area)) = rects.iter().find(|(rect_id, _)| *rect_id == *id) {
            card.process(buf, *area, now);
        }
    }
}

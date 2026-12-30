//! `fx`: the chat's animations and the frame clock that drives them.
//!
//! tachyonfx runs each effect over a rectangle of the frame after the widgets drew. Every surface
//! (a new message, a finished tool, a panel opening and so on) has one [`FxEntry`], so an effect,
//! its length, its easing and its colour are all settings. Colour-only effects leave every
//! character of a frame as it was, so a frame's text does not depend on whether motion is on. The
//! effects that rewrite characters run only when a setting names them.
//! Each surface paints over one [`Place`], and the painter hands the runner this frame's
//! rect for it in an [`FxTargets`]; an effect triggered on a transcript entry or a tab remembers
//! which in [`FxRunner::anchors`]. Nothing here reads the clock on its own and nothing touches a
//! terminal: the runner is handed `now`. While an effect is live the loop arms one timer at
//! [`FxRunner::next_tick`]; once
//! none is live that deadline is `None`, so an idle chat with motion on wakes no more than an idle
//! chat with motion off.

use std::fmt;
use std::str::FromStr;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use tachyonfx::fx::{self, EvolveSymbolSet, RepeatMode};
use tachyonfx::pattern::{DissolvePattern, RadialPattern, WavePattern};
use tachyonfx::wave::{Oscillator, WaveLayer};
use tachyonfx::{Effect, EffectTimer, Interpolation, Motion};

mod easing;
pub use easing::Easing;
mod startup_effects;
mod startup_morph;
pub(crate) use startup_effects::{SEXT6_ROMAN, SEXT9_ROMAN};
use startup_effects::{glowsweep, letters_fall, typewriter};
use startup_morph::{hairline, morph};

/// Where an effect can play. The ids are the settings table keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FxSurface {
    /// The startup logo, its letter rows (`FxPlaces::startup`), painted while the chat opens.
    Startup,
    NewMessage,
    ToolDone,
    ToolFailed,
    ToolRunning,
    PanelOpen,
    PanelClose,
    PopupOpen,
    AskPicker,
    Error,
    /// The transcript entry a finished compaction lands on; `Compacting` covers the status row while
    /// the compaction runs.
    Compaction,
    ChildFinished,
    TabSwitch,
    FooterActivity,
    /// The top bar's usage bar whose percent changed; the anchor is the bar index.
    TopbarUsage,
    /// The status row while a compaction runs. `FxSurface::Compacting` loops until the chat stops
    /// it, which it does when the compaction ends; `Compaction` then plays on the transcript.
    Compacting,
    /// A row that appears in the side panel (the Agents tab). Nothing fires it until the panel's
    /// row builder does.
    NewRow,
}

const SURFACE_IDS: [&str; 17] = [
    "startup",
    "newMessage",
    "toolDone",
    "toolFailed",
    "toolRunning",
    "panelOpen",
    "panelClose",
    "popupOpen",
    "askPicker",
    "error",
    "compaction",
    "childFinished",
    "tabSwitch",
    "footerActivity",
    "topbarUsage",
    "compacting",
    "newRow",
];

/// What a surface paints over. The painter turns it into an [`FxTarget`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// The whole frame.
    Screen,
    /// One widget's rect: the popup list, the ask picker, the panel, the startup logo.
    Region,
    /// The transcript entry the app anchored the effect to. The surface's [`FxPart`] picks its rows.
    Entry,
    /// The title of the panel tab the app anchored the effect to.
    Tab,
    /// The rect is the drawn bar the anchor indexes, for `FxSurface::TopbarUsage`.
    TopbarBar,
}

const PLACES: [Place; 17] = [
    Place::Region,
    Place::Entry,
    Place::Entry,
    Place::Entry,
    Place::Entry,
    Place::Region,
    Place::Region,
    Place::Region,
    Place::Region,
    Place::Entry,
    Place::Entry,
    Place::Entry,
    Place::Tab,
    Place::Region,
    Place::TopbarBar,
    Place::Region,
    Place::Region,
];

impl FxSurface {
    /// Every surface, in `index` order.
    pub const ALL: [FxSurface; 17] = [
        Self::Startup,
        Self::NewMessage,
        Self::ToolDone,
        Self::ToolFailed,
        Self::ToolRunning,
        Self::PanelOpen,
        Self::PanelClose,
        Self::PopupOpen,
        Self::AskPicker,
        Self::Error,
        Self::Compaction,
        Self::ChildFinished,
        Self::TabSwitch,
        Self::FooterActivity,
        Self::TopbarUsage,
        Self::Compacting,
        Self::NewRow,
    ];

    /// The camelCase settings key: `fx.<id>.preset`.
    pub fn id(self) -> &'static str {
        SURFACE_IDS[self.index()]
    }

    /// The position in [`FxSurface::ALL`], which is also the slot in every per-surface table.
    pub fn index(self) -> usize {
        self as usize
    }

    /// Where the surface paints.
    pub fn place(self) -> Place {
        PLACES[self.index()]
    }
}

/// A name that is not one of the [`FxEffect`], [`Easing`] or [`FxPart`] spellings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownName(pub String);

impl fmt::Display for UnknownName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown name `{}`", self.0)
    }
}

impl std::error::Error for UnknownName {}

/// Which part of its transcript entry a surface paints: every row, the first row, or the rows under
/// it. Only [`Place::Entry`] surfaces read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FxPart {
    Whole,
    Header,
    Body,
}

const PART_NAMES: [(FxPart, &str); 3] = [
    (FxPart::Whole, "whole"),
    (FxPart::Header, "header"),
    (FxPart::Body, "body"),
];

impl FromStr for FxPart {
    type Err = UnknownName;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        PART_NAMES
            .iter()
            .find(|(_, name)| *name == s)
            .map(|(part, _)| *part)
            .ok_or_else(|| UnknownName(s.to_owned()))
    }
}

/// An effect a surface can play. `None` arms nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FxEffect {
    None,
    Fade,
    FadeIn,
    Flash,
    Darken,
    Saturate,
    HslShift,
    SweepIn,
    SweepOut,
    Pulse,
    Dissolve,
    Coalesce,
    SlideIn,
    SlideOut,
    Evolve,
    Bloom,
    Ignition,
    Ripple,
    Storm,
    Bootscan,
    /// A highlight band that slides left to right and back, forever until stopped.
    PingPongSlide,
    /// A top-to-bottom sweep that reveals the frame one row at a time.
    Scanline,
    /// A soft warm front sweeps the startup wordmark left to right, lighting its letters.
    Glowsweep,
    /// The startup letters fall into place one by one and flash warm as each lands.
    Drop,
    /// A block cursor types the startup wordmark, collapses into the rule row, and the rule draws out.
    Typewriter,
    /// The serif startup letters morph one by one from the italic cut to the roman cut. Block letters
    /// play the glow sweep.
    Morph,
    /// The serif startup letters' hairlines sketch in, then their thick strokes press in. Block
    /// letters play the glow sweep.
    Hairline,
}

const EFFECT_NAMES: [(FxEffect, &str); 27] = [
    (FxEffect::None, "none"),
    (FxEffect::Fade, "fade"),
    (FxEffect::FadeIn, "fadeIn"),
    (FxEffect::Flash, "flash"),
    (FxEffect::Darken, "darken"),
    (FxEffect::Saturate, "saturate"),
    (FxEffect::HslShift, "hslShift"),
    (FxEffect::SweepIn, "sweepIn"),
    (FxEffect::SweepOut, "sweepOut"),
    (FxEffect::Pulse, "pulse"),
    (FxEffect::Dissolve, "dissolve"),
    (FxEffect::Coalesce, "coalesce"),
    (FxEffect::SlideIn, "slideIn"),
    (FxEffect::SlideOut, "slideOut"),
    (FxEffect::Evolve, "evolve"),
    (FxEffect::Bloom, "bloom"),
    (FxEffect::Ignition, "ignition"),
    (FxEffect::Ripple, "ripple"),
    (FxEffect::Storm, "storm"),
    (FxEffect::Bootscan, "bootscan"),
    (FxEffect::PingPongSlide, "pingPongSlide"),
    (FxEffect::Scanline, "scanline"),
    (FxEffect::Glowsweep, "glowsweep"),
    (FxEffect::Drop, "drop"),
    (FxEffect::Typewriter, "typewriter"),
    (FxEffect::Morph, "morph"),
    (FxEffect::Hairline, "hairline"),
];

impl FxEffect {
    /// A shimmer and the ping-pong slide are meant to run until stopped; every other effect ends on
    /// its own.
    pub fn loops(self) -> bool {
        matches!(self, Self::HslShift | Self::PingPongSlide)
    }
}

impl FromStr for FxEffect {
    type Err = UnknownName;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        EFFECT_NAMES
            .iter()
            .find(|(_, name)| *name == s)
            .map(|(effect, _)| *effect)
            .ok_or_else(|| UnknownName(s.to_owned()))
    }
}

/// One surface's resolved settings: the effect, length and easing its preset names, the part of its
/// entry it paints, whether it loops, and the surface's theme colour. A `None` colour (the theme's
/// `"default"`) arms nothing, because the terminal's own colour blends wrongly through tachyonfx.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FxEntry {
    pub effect: FxEffect,
    pub duration_ms: u64,
    pub easing: Easing,
    pub part: FxPart,
    pub looping: bool,
    pub colour: Option<u8>,
}

impl FxEntry {
    const OFF: Self = Self {
        effect: FxEffect::None,
        duration_ms: 0,
        easing: Easing(Interpolation::Linear),
        part: FxPart::Whole,
        looping: false,
        colour: None,
    };
}

/// The animation settings: `panel.motion`, `panel.fxFrameMs` and the `fx` table.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FxConfig {
    /// Whether any effect plays. Off makes every trigger a no-op and stops the clock.
    pub motion: bool,
    /// Frame period while an effect is live, in milliseconds.
    pub frame_ms: u64,
    /// One entry per surface, in [`FxSurface::index`] order.
    pub entries: [FxEntry; 17],
}

impl FxConfig {
    /// The state before settings load: no effect and no clock. The shipped defaults live in the
    /// settings registry, not here.
    pub fn off() -> Self {
        Self {
            motion: false,
            frame_ms: 0,
            entries: [FxEntry::OFF; 17],
        }
    }

    pub fn entry(&self, surface: FxSurface) -> &FxEntry {
        &self.entries[surface.index()]
    }

    /// Clamped to 1 ms: an armed clock with a zero period would repaint without waiting.
    fn frame(&self) -> Duration {
        Duration::from_millis(self.frame_ms.max(1))
    }
}

/// Where a surface is on screen this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FxTarget {
    pub area: Rect,
    /// Sweeps and slides run left to right when set, right to left otherwise (a panel docked on
    /// the left reveals from its left edge).
    pub from_left: bool,
}

/// This frame's target for each surface, filled by the painter, and the colour a surface paints in
/// this frame when that is not the one its entry names. The painter rebuilds it every frame, so a
/// colour that stops being set stops applying with no reset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FxTargets {
    slots: [Option<FxTarget>; 17],
    colours: [Option<u8>; 17],
}

impl FxTargets {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, surface: FxSurface, target: FxTarget) {
        self.slots[surface.index()] = Some(target);
    }

    pub fn get(&self, surface: FxSurface) -> Option<FxTarget> {
        self.slots[surface.index()]
    }

    /// The colour `surface` paints in this frame, overriding its entry's colour.
    pub fn set_colour(&mut self, surface: FxSurface, colour: u8) {
        self.colours[surface.index()] = Some(colour);
    }

    pub fn colour(&self, surface: FxSurface) -> Option<u8> {
        self.colours[surface.index()]
    }
}

/// The anchor and part of each live surface, read back from the runner by the painter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FxAnchors {
    slots: [Option<FxLiveAt>; 17],
}

/// What a live surface paints over: the entry or tab it was triggered on, and the part of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FxLiveAt {
    anchor: Option<usize>,
    part: FxPart,
}

impl FxAnchors {
    pub fn get(&self, surface: FxSurface) -> Option<usize> {
        self.slots[surface.index()].and_then(|live| live.anchor)
    }

    /// The part a live surface paints. `Whole` when the surface is not live.
    pub fn part(&self, surface: FxSurface) -> FxPart {
        self.slots[surface.index()].map_or(FxPart::Whole, |live| live.part)
    }
}

/// How soft a sweep's edge is, in cells.
const SWEEP_GRADIENT: u16 = 8;
/// The softer edge of the start-up ignition sweep.
const IGNITION_GRADIENT: u16 = 12;
/// The width of the ping-pong slide's highlight band, in cells.
const SLIDE_BAND: u16 = 6;
/// A full turn of hue, so a shimmer ends where it began and loops without a jump.
const HUE_TURN: f32 = 360.0;
const FLASH_LIGHTEN: f32 = 0.6;
const DARKEN_BY: f32 = 0.5;
const SATURATE_BY: f32 = 0.6;
const STORM_FG_LIGHTEN: f32 = 0.5;
const STORM_BG_LIGHTEN: f32 = 0.2;
/// Each flash of a storm lasts this share of the entry's duration, and a storm flashes four times
/// (two ping-pongs), so the flashes fill half of it and the settle fills the rest.
const STORM_FLASH_SHARE: u32 = 8;
/// Spatial frequency of the ripple, per column and per row. Rows are about twice as tall as
/// columns are wide, so the row frequency is half.
const RIPPLE_KX: f32 = 0.25;
const RIPPLE_KY: f32 = 0.5;
fn timer(duration: Duration, easing: Easing) -> EffectTimer {
    EffectTimer::new(duration, easing.0)
}

/// Builds the tachyonfx effect for `entry`. The caller has checked that the entry arms something.
fn build(entry: &FxEntry, colour: u8, from_left: bool) -> Effect {
    let c = Color::Indexed(colour);
    let whole = Duration::from_millis(entry.duration_ms);
    let half = whole / 2;
    let full = timer(whole, entry.easing);
    let half_timer = timer(half, entry.easing);
    let motion = if from_left {
        Motion::LeftToRight
    } else {
        Motion::RightToLeft
    };
    match entry.effect {
        FxEffect::None => unreachable!("trigger arms no effect for none"),
        FxEffect::Fade => fx::fade_from_fg(c, full),
        FxEffect::FadeIn => fx::fade_from(c, c, full),
        FxEffect::Flash => fx::ping_pong(fx::lighten_fg(FLASH_LIGHTEN, half_timer)),
        FxEffect::Darken => fx::ping_pong(fx::darken(Some(DARKEN_BY), None, half_timer)),
        FxEffect::Saturate => fx::ping_pong(fx::saturate(Some(SATURATE_BY), None, half_timer)),
        FxEffect::HslShift => fx::repeating(fx::hsl_shift_fg([HUE_TURN, 0.0, 0.0], full)),
        FxEffect::SweepIn => fx::sweep_in(motion, SWEEP_GRADIENT, 0, c, full),
        FxEffect::SweepOut => fx::sweep_out(motion, SWEEP_GRADIENT, 0, c, full),
        FxEffect::Pulse => fx::repeat(fx::fade_from_fg(c, half_timer), RepeatMode::Times(2)),
        FxEffect::Dissolve => fx::dissolve(full),
        FxEffect::Coalesce => fx::coalesce(full),
        FxEffect::SlideIn => fx::slide_in(motion, SWEEP_GRADIENT, 0, c, full),
        FxEffect::SlideOut => fx::slide_out(motion, SWEEP_GRADIENT, 0, c, full),
        FxEffect::Evolve => fx::evolve_into((EvolveSymbolSet::Shaded, Style::new().fg(c)), full),
        FxEffect::Bloom => fx::fade_from(c, c, full).with_pattern(RadialPattern::center()),
        FxEffect::Ignition => fx::sweep_in(Motion::LeftToRight, IGNITION_GRADIENT, 0, c, full),
        FxEffect::Scanline => fx::sweep_in(Motion::UpToDown, SWEEP_GRADIENT, 0, c, full),
        FxEffect::Ripple => fx::fade_from(c, c, full).with_pattern(WavePattern::new(
            WaveLayer::new(Oscillator::sin(RIPPLE_KX, RIPPLE_KY, 0.0)),
        )),
        FxEffect::Storm => {
            let flash = timer(whole / STORM_FLASH_SHARE, entry.easing);
            fx::sequence(&[
                fx::repeat(
                    fx::ping_pong(fx::lighten(
                        Some(STORM_FG_LIGHTEN),
                        Some(STORM_BG_LIGHTEN),
                        flash,
                    )),
                    RepeatMode::Times(2),
                ),
                fx::fade_from_fg(c, timer(whole - half, entry.easing)),
            ])
        }
        FxEffect::Bootscan => fx::evolve_from((EvolveSymbolSet::Shaded, Style::new().fg(c)), full)
            .with_pattern(DissolvePattern::new()),
        FxEffect::PingPongSlide => fx::repeating(fx::ping_pong(fx::slide_in(
            Motion::LeftToRight,
            SLIDE_BAND,
            0,
            c,
            half_timer,
        ))),
        FxEffect::Glowsweep => glowsweep(c, whole, entry.easing.0),
        FxEffect::Drop => letters_fall(c, whole, entry.easing.0),
        FxEffect::Typewriter => typewriter(c, whole, entry.easing.0),
        FxEffect::Morph => morph(c, whole, entry.easing.0),
        FxEffect::Hairline => hairline(c, whole, entry.easing.0),
    }
}

/// One live effect.
#[derive(Clone, Debug)]
struct Live {
    surface: FxSurface,
    anchor: Option<usize>,
    entry: FxEntry,
    colour: u8,
    /// Built on the first frame the surface has a target, because the sweep direction is only known
    /// then.
    effect: Option<Effect>,
    /// The `now` the effect last ran at, starting at the trigger. A frame with no target leaves
    /// it, so the effect catches up when the target returns.
    last: Instant,
    /// When a finite effect expires by wall clock. `None` loops until `stop`.
    ends: Option<Instant>,
}

/// The live effects, at most one per surface, and the animation settings.
#[derive(Clone, Debug)]
pub struct FxRunner {
    live: Vec<Live>,
    config: FxConfig,
    /// The panel's rect the last time it was open.
    panel_target: Option<FxTarget>,
}

impl Default for FxRunner {
    fn default() -> Self {
        Self::new(FxConfig::off())
    }
}

impl FxRunner {
    /// A runner with no live effects and the given settings.
    pub fn new(config: FxConfig) -> Self {
        Self {
            live: Vec::new(),
            config,
            panel_target: None,
        }
    }

    /// Replaces the settings. Motion off drops every live effect and the remembered panel rect.
    /// Motion on keeps live effects running as built and applies the new colours, length and
    /// easing on their next trigger.
    pub fn set_config(&mut self, config: FxConfig) {
        if !config.motion {
            self.clear();
        }
        self.config = config;
    }

    /// `surface`'s settings entry, copied out so a caller can build its own [`CardLoop`] from it.
    pub fn entry(&self, surface: FxSurface) -> FxEntry {
        *self.config.entry(surface)
    }

    /// Drops every live effect and the remembered panel rect; the settings stay.
    pub fn clear(&mut self) {
        self.live.clear();
        self.panel_target = None;
    }

    /// Starts `surface`'s effect now, or restarts it when it is already live. No-op with motion
    /// off, no effect, no colour or a zero duration, so none of them can leave an effect that never
    /// ends.
    pub fn trigger(&mut self, surface: FxSurface) {
        self.trigger_on(surface, None);
    }

    /// [`FxRunner::trigger`] with the transcript entry or tab the effect belongs on. The painter
    /// reads it back through [`FxRunner::anchors`].
    pub fn trigger_on(&mut self, surface: FxSurface, anchor: Option<usize>) {
        self.trigger_at(surface, anchor, Instant::now());
    }

    fn trigger_at(&mut self, surface: FxSurface, anchor: Option<usize>, now: Instant) {
        let entry = *self.config.entry(surface);
        let Some(colour) = entry.colour else { return };
        if !self.config.motion || entry.effect == FxEffect::None || entry.duration_ms == 0 {
            return;
        }
        let live = Live {
            surface,
            anchor,
            entry,
            colour,
            effect: None,
            last: now,
            ends: (!entry.effect.loops()).then(|| now + Duration::from_millis(entry.duration_ms)),
        };
        match self.live.iter_mut().find(|slot| slot.surface == surface) {
            Some(slot) => *slot = live,
            None => self.live.push(live),
        }
    }

    /// Ends `surface`'s effect, which is how a looping one stops.
    pub fn stop(&mut self, surface: FxSurface) {
        self.live.retain(|slot| slot.surface != surface);
    }

    /// The anchor and part each live surface was triggered with.
    pub fn anchors(&self) -> FxAnchors {
        let mut anchors = FxAnchors::default();
        for slot in &self.live {
            anchors.slots[slot.surface.index()] = Some(FxLiveAt {
                anchor: slot.anchor,
                part: slot.entry.part,
            });
        }
        anchors
    }

    /// When the loop should paint next: one frame from `now` while an effect is live, never past
    /// the earliest finite end. `None` when nothing is live, which arms no timer. A looping effect
    /// whose time is up starts again here, as a fresh slot on the same surface.
    pub fn next_tick(&mut self, now: Instant) -> Option<Instant> {
        for slot in &mut self.live {
            if slot.entry.looping && slot.ends.is_some_and(|end| end <= now) {
                slot.effect = None;
                slot.last = now;
                slot.ends = Some(now + Duration::from_millis(slot.entry.duration_ms));
            }
        }
        self.live
            .retain(|slot| slot.ends.is_none_or(|end| end > now));
        if self.live.is_empty() {
            return None;
        }
        let frame = self.config.frame();
        let step = self
            .live
            .iter()
            .filter_map(|slot| slot.ends)
            .min()
            .map_or(frame, |end| frame.min(end - now));
        Some(now + step)
    }

    /// Runs every live effect over its surface's area. Call after the widgets drew. A surface with
    /// no target this frame paints nothing. The panel rect is remembered while the panel is open,
    /// and a closing panel plays over it because a closed panel has no rect of its own.
    pub fn process(&mut self, buf: &mut Buffer, targets: &FxTargets, now: Instant) {
        if let Some(open) = targets.get(FxSurface::PanelOpen) {
            self.panel_target = Some(open);
        }
        let closing = self.panel_target;
        for slot in &mut self.live {
            let target = targets
                .get(slot.surface)
                .or_else(|| closing.filter(|_| slot.surface == FxSurface::PanelClose));
            let Some(target) = target else { continue };
            let dt = now.saturating_duration_since(slot.last);
            slot.last = now;
            let colour = targets.colour(slot.surface).unwrap_or(slot.colour);
            let effect = slot
                .effect
                .get_or_insert_with(|| build(&slot.entry, colour, target.from_left));
            if !effect.done() {
                effect.process(dt, buf, target.area);
            }
        }
    }
}

/// One preset looping over a rect the caller owns, such as a preview card. It runs outside the
/// [`FxRunner`]: the card has no surface, and it restarts its effect itself each time the effect
/// is done or its duration has passed.
#[derive(Debug)]
pub struct CardLoop {
    entry: FxEntry,
    colour: u8,
    frame: Duration,
    effect: Effect,
    /// The `now` the effect last ran at; `None` before the first [`CardLoop::process`].
    last: Option<Instant>,
    /// When the current pass ends by wall clock; `None` before the first [`CardLoop::process`].
    ends: Option<Instant>,
    /// Whether the effect starts again when it ends. A loop that does not repeat plays once.
    repeat: bool,
}

impl CardLoop {
    /// A repeating loop of `entry` in `colour`, one frame apart. `None` when the entry arms nothing.
    pub fn start(entry: FxEntry, colour: u8, frame: Duration) -> Option<Self> {
        Self::start_repeating(entry, colour, frame, true)
    }

    /// [`CardLoop::start`] with the repeat chosen: with `repeat` false the effect plays once and then
    /// stays still. `None` when the entry arms nothing.
    pub fn start_repeating(
        entry: FxEntry,
        colour: u8,
        frame: Duration,
        repeat: bool,
    ) -> Option<Self> {
        if entry.effect == FxEffect::None || entry.duration_ms == 0 {
            return None;
        }
        Some(Self {
            effect: build(&entry, colour, true),
            entry,
            colour,
            frame,
            last: None,
            ends: None,
            repeat,
        })
    }

    /// Runs the effect over `area` at `now`. A repeating loop rebuilds the effect when it is done or
    /// the entry's duration has passed, and starts again from the top.
    pub fn process(&mut self, buf: &mut Buffer, area: Rect, now: Instant) {
        let duration = Duration::from_millis(self.entry.duration_ms);
        let dt = now.saturating_duration_since(self.last.unwrap_or(now));
        self.last = Some(now);
        if self.repeat {
            let ends = *self.ends.get_or_insert(now + duration);
            if self.effect.done() || now >= ends {
                self.effect = build(&self.entry, self.colour, true);
                self.ends = Some(now + duration);
            }
        }
        if !self.effect.done() {
            self.effect.process(dt, buf, area);
        }
    }

    /// Whether a loop that does not repeat has played its one pass. Such a loop paints nothing and
    /// needs no frame.
    pub fn is_done(&self) -> bool {
        !self.repeat && self.effect.done()
    }

    /// When the loop should paint next: one frame after `now`.
    pub fn next_tick(&self, now: Instant) -> Instant {
        now + self.frame
    }
}

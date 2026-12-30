//! The tone and status vocabulary the panel tabs share: how a state reads, and which glyph and
//! word a session phase or a lane status draws.

use frank_tui_chat::chat::PanelLook;
use frank_types::LaneState;
use frank_panel_wire::SessionPhase;

/// How a state reads: healthy, in flight or needing attention. The colours are the Devices
/// meters' `panel_meter_ok`, `panel_meter_warm` and `panel_meter_hot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Warn,
    Fail,
}

pub fn tone_colour(look: &PanelLook, tone: Tone) -> u8 {
    match tone {
        Tone::Ok => look.theme.panel_meter_ok,
        Tone::Warn => look.theme.panel_meter_warm,
        Tone::Fail => look.theme.panel_meter_hot,
    }
}

/// The session phase as the Session and Sessions tabs and the agent rows say it.
pub fn phase_word(look: &PanelLook, phase: SessionPhase) -> &str {
    match phase {
        SessionPhase::Idle | SessionPhase::Unloaded => &look.theme.panel_state_idle,
        SessionPhase::Reading => &look.theme.panel_state_reading,
        SessionPhase::Generating | SessionPhase::Running => &look.theme.panel_state_generating,
        SessionPhase::Queued | SessionPhase::AwaitingApproval | SessionPhase::WaitingOnAsk => {
            &look.theme.panel_state_queued
        }
        SessionPhase::Error => &look.theme.panel_state_error,
        SessionPhase::CutOff => &look.theme.panel_state_cut_off,
        SessionPhase::Unknown => &look.theme.panel_state_unknown,
    }
}

pub fn phase_tone(phase: SessionPhase) -> Option<Tone> {
    match phase {
        SessionPhase::Idle | SessionPhase::Unloaded | SessionPhase::Unknown => Some(Tone::Ok),
        SessionPhase::Reading
        | SessionPhase::Generating
        | SessionPhase::Running
        | SessionPhase::Queued
        | SessionPhase::AwaitingApproval
        | SessionPhase::WaitingOnAsk
        | SessionPhase::CutOff => Some(Tone::Warn),
        SessionPhase::Error => Some(Tone::Fail),
    }
}

/// The status a background job, a `task` child or a lane reports, as the Jobs, Subagents and Lanes
/// tabs show it: one glyph per status, in the theme's `panelLaneGlyph*`.
pub fn status_glyph(look: &PanelLook, status: LaneState) -> &str {
    match status {
        LaneState::Running => &look.theme.panel_lane_glyph_running,
        LaneState::Completed => &look.theme.panel_lane_glyph_completed,
        LaneState::Failed => &look.theme.panel_lane_glyph_failed,
        LaneState::Cancelled => &look.theme.panel_lane_glyph_cancelled,
        LaneState::Budget => &look.theme.panel_lane_glyph_budget,
        LaneState::Unknown => &look.theme.panel_lane_glyph_unknown,
    }
}

pub fn status_tone(status: LaneState) -> Option<Tone> {
    match status {
        LaneState::Running | LaneState::Cancelled => Some(Tone::Warn),
        LaneState::Budget => Some(Tone::Warn),
        LaneState::Completed => Some(Tone::Ok),
        LaneState::Failed => Some(Tone::Fail),
        LaneState::Unknown => None,
    }
}

/// A state word led by its status glyph.
pub fn glyph_word(look: &PanelLook, status: LaneState, word: &str) -> String {
    let glyph = status_glyph(look, status);
    if word.is_empty() {
        glyph.to_owned()
    } else {
        format!("{glyph} {word}")
    }
}

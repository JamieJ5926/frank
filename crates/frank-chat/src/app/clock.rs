use frank_settings::chat::ChatSettings;
use frank_tui::stream_buffer::StreamBuffer;
use frank_tui_chat::chat::{BusyPhase, Look};
use std::time::{Duration, Instant};

/// One second: the git watch's stat cadence, the activity poll's floor, and the numerator of a frame
/// period (`frame_period` divides it by `chat.redrawFps`).
pub(in crate::app) const ONE_SECOND: Duration = Duration::from_secs(1);

/// The frame clock: one tick per `period`, the first a period from now. A tick missed behind a
/// slow frame is skipped, not caught up, since a tick means "draw if dirty", not a step of work.
/// jcode `app/run_shell.rs` `redraw_timer`.
pub(in crate::app) fn frame_timer(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}
/// The paced reveal of a streaming reply from `chat.smoothStreaming` and `chat.reveal*`, `None` while
/// it is off or the chat is static.
pub(crate) fn paced_reveal(chat: &ChatSettings, static_spinner: bool) -> Option<StreamBuffer> {
    // Motion off shows each delta as it arrives: a paced reveal is an animation.
    (chat.smooth_streaming && !static_spinner).then(|| {
        StreamBuffer::new(
            chat.reveal_base_cps,
            chat.reveal_backlog_gain,
            chat.reveal_max_cps,
            Duration::from_millis(chat.reveal_max_step_ms),
        )
    })
}
/// The shortest time between two frames: `chat.redrawFps`.
pub(crate) fn frame_period(chat: &ChatSettings) -> Duration {
    ONE_SECOND / u32::try_from(chat.redraw_fps.max(1)).unwrap_or(u32::MAX)
}
/// Whether the chat animates. `panel.motion` off makes it static, and every arming and frame reads this one check.
pub(in crate::app) fn animated(look: &Look) -> bool {
    !look.static_spinner
}
/// The spinner clock's period: the spinner interval while animated, else `static_tick`.
pub(in crate::app) fn spinner_tick(look: &Look, static_tick: Duration) -> Duration {
    if animated(look) {
        Duration::from_millis(look.theme.spinner_interval_ms)
    } else {
        static_tick
    }
}
/// The idle activity wake's period: footer.activityIntervalMs while animated. Static, it is `static_tick`: the glyph holds frame 0, but the label still rotates on a render.
pub(in crate::app) fn activity_period(look: &Look, static_tick: Duration) -> Duration {
    if animated(look) {
        Duration::from_millis(look.theme.footer.activity_interval_ms)
    } else {
        static_tick
    }
}
/// The activity segment's frame clock: one tick per footer.activityIntervalMs.
pub(in crate::app) fn activity_timer(look: &Look) -> tokio::time::Interval {
    frame_timer(Duration::from_millis(
        look.theme.footer.activity_interval_ms,
    ))
}
/// The activity frame's deadline after one pass: armed the first pass the segment draws, kept until it fires, cleared once nothing draws. Other arms waking the loop do not move it.
pub(in crate::app) fn activity_deadline(
    due: Option<Instant>,
    active: bool,
    period: Duration,
) -> Option<Instant> {
    match (active, due) {
        (false, _) => None,
        (true, Some(due)) => Some(due),
        (true, None) => Some(Instant::now() + period),
    }
}
/// Resolves at `deadline`, or never when there is none, so a select arm waits only while armed.
pub(in crate::app) async fn due_at(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}
/// The spinner frame of `phase` at `elapsed`: one step per that phase's interval, cycling through its frames.
pub(crate) fn phase_frame(elapsed: Duration, look: &Look, phase: BusyPhase) -> usize {
    if !animated(look) {
        return 0;
    }
    let spinner = look.busy_spinners.for_phase(phase);
    let step = elapsed.as_millis() / u128::from(spinner.interval_ms);
    step as usize % spinner.frames.len()
}

/// The frame of the starting row, which draws in the thinking phase.
pub(in crate::app) fn spinner_frame(elapsed: Duration, look: &Look) -> usize {
    phase_frame(elapsed, look, BusyPhase::Thinking)
}


//! The `@` file lookup off the UI thread. A keystroke that needs a file scan stores the job in
//! `Overlay::Scanning` and starts it on a worker thread; the answer comes back on a channel the
//! chat loop selects on and is drawn only if the draft still reads as it did when the job began.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use frank_tui::autocomplete::{AutocompleteSuggestions, DeferredSuggestions};
use tokio::sync::mpsc;

use super::input::starts_command;
use super::{ChatState, InputBuffer, Overlay};

/// A finished scan: the generation that started it and what it found.
#[derive(Debug)]
pub struct ScanDone {
    pub generation: u64,
    pub found: Option<AutocompleteSuggestions>,
}

/// The scan bookkeeping of a chat: the generation counter, the flag the running job stops on and
/// the channel its answer returns on.
#[derive(Debug, Default)]
pub struct Scan {
    generation: u64,
    cancel: Option<Arc<AtomicBool>>,
    sink: Option<mpsc::UnboundedSender<ScanDone>>,
}

impl Scan {
    /// Stops the running job, if any. Its answer is dropped when it arrives.
    pub fn cancel(&mut self) {
        if let Some(flag) = self.cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

impl ChatState {
    /// Routes scan answers to `sink`. With no sink a scan runs inline, as a test or a headless
    /// caller wants.
    pub fn set_scan_sink(&mut self, sink: mpsc::UnboundedSender<ScanDone>) {
        self.scan.sink = Some(sink);
    }

    /// Starts `job` and closes the popup until its answer arrives.
    pub(super) fn begin_scan(
        &mut self,
        input: &InputBuffer,
        job: DeferredSuggestions,
        max_visible: usize,
        drawer: bool,
    ) {
        self.scan.cancel();
        self.scan.generation += 1;
        let generation = self.scan.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.scan.cancel = Some(Arc::clone(&cancel));
        let Some(sink) = self.scan.sink.clone() else {
            let found = job(&cancel);
            self.show_completions(found, starts_command(input), max_visible, drawer);
            return;
        };
        self.overlay = Overlay::Scanning {
            generation,
            lines: input.lines().to_vec(),
            cursor: input.byte_cursor(),
            drawer,
        };
        std::thread::spawn(move || {
            let found = job(&cancel);
            let _ = sink.send(ScanDone { generation, found });
        });
    }

    /// Draws a finished scan, unless a newer keystroke, Escape or another overlay has replaced it
    /// since it began.
    pub fn finish_scan(&mut self, done: ScanDone, max_visible: usize) {
        let Overlay::Scanning {
            generation,
            lines,
            cursor,
            drawer,
        } = &self.overlay
        else {
            return;
        };
        let (generation, lines, cursor, drawer) = (*generation, lines.clone(), *cursor, *drawer);
        // The answer validates against the buffer it was started for, not always the main input:
        // after a focus toggle the drawer's draft is the one that must still read as it did.
        let buffer = if drawer { &self.side.draft } else { &self.input };
        if generation != done.generation {
            return;
        }
        // Stale for this buffer (it moved on, or focus left it): the scan is over either way, so
        // clear `Scanning` instead of stranding it until some later key happens to refresh it
        // (an earlier issue). Cancel the job too, as the branch did.
        if lines.as_slice() != buffer.lines() || cursor != buffer.byte_cursor() {
            self.scan.cancel();
            self.overlay = Overlay::Closed;
            return;
        }
        let command = starts_command(buffer);
        self.overlay = Overlay::Closed;
        self.show_completions(done.found, command, max_visible, drawer);
    }

    /// Escape on a scan that has not answered: stops it and keeps the popup closed.
    pub fn cancel_scan(&mut self) -> bool {
        if !matches!(self.overlay, Overlay::Scanning { .. }) {
            return false;
        }
        self.scan.cancel();
        self.overlay = Overlay::Closed;
        true
    }
}

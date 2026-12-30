//! The serve loop's panel publish, run as its own task. The task captures the inputs on the serve
//! thread and waits for the `frank-panel-writer` thread to build and send the document.

use std::cell::Cell;
use std::rc::Rc;

use crate::Daemon;

/// Runs one panel publish as a task on this thread, so the serve loop's arm only starts it. A tick
/// that finds a publish still running is skipped; the next tick publishes the newer state.
pub(crate) fn spawn_publish(daemon: &Rc<Daemon>, running: &Rc<Cell<bool>>) {
    if running.replace(true) {
        return;
    }
    // Clears the flag when the publish ends, or when it panics and its task unwinds.
    struct Running(Rc<Cell<bool>>);
    impl Drop for Running {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }
    let daemon = Rc::clone(daemon);
    let guard = Running(Rc::clone(running));
    crate::slow_step::spawn_named("panel_task_publish", async move {
        let _guard = guard;
        daemon.publish_panel().await;
    });
}

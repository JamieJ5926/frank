use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use crate::attachment_chips::Pending;

thread_local! {
    static QUEUED: RefCell<VecDeque<Queued>> = const { RefCell::new(VecDeque::new()) };
}

/// A held follow-up and the attachment chips that go out with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Queued {
    pub text: String,
    pub held: Pending,
}

/// Hold a follow-up typed while the turn runs; it is sent after the turn ends.
pub fn push_queued(text: String, held: Pending) {
    QUEUED.with(|queued| queued.borrow_mut().push_back(Queued { text, held }));
}

/// Remove every held follow-up, oldest first: texts joined by a blank line,
/// chips appended in order.
fn take_all_queued() -> Option<Queued> {
    QUEUED.with(|queued| {
        let mut held = queued.borrow_mut();
        if held.is_empty() {
            return None;
        }
        let mut out = Queued::default();
        let mut texts = Vec::new();
        for item in held.drain(..) {
            if !item.text.is_empty() {
                texts.push(item.text);
            }
            out.held.append(item.held);
        }
        out.text = texts.join("\n\n");
        Some(out)
    })
}
thread_local! {
    static WAS_RUNNING: Cell<bool> = const { Cell::new(false) };
}

/// Record the turn's running state; on the running -> idle edge, return every
/// held follow-up joined into one message so the caller can dispatch it.
pub fn turn_ended(running: bool) -> Option<Queued> {
    let was_running = WAS_RUNNING.with(|cell| cell.replace(running));
    if was_running && !running { take_all_queued() } else { None }
}
/// Empty the held follow-ups. Restore replaces the queue rather than appending.
pub fn clear_queued() {
    QUEUED.with(|queued| queued.borrow_mut().clear());
}
/// Number of held follow-ups.
pub fn queued_len() -> usize {
    QUEUED.with(|queued| queued.borrow().len())
}

/// Clone of the held follow-ups in queue order, oldest first.
pub fn queued_texts() -> Vec<String> {
    QUEUED.with(|queued| queued.borrow().iter().map(|item| item.text.clone()).collect())
}

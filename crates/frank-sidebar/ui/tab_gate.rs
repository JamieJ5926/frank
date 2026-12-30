use std::sync::{Condvar, Mutex, OnceLock};

#[derive(Default)]
struct Visibility {
    tab: Option<String>,
}

fn state() -> &'static (Mutex<Visibility>, Condvar) {
    static STATE: OnceLock<(Mutex<Visibility>, Condvar)> = OnceLock::new();
    STATE.get_or_init(|| (Mutex::new(Visibility::default()), Condvar::new()))
}

/// Set the sole tab whose background loader may run; `None` closes the panel.
/// Static titles and extension titles share this slot, compared by string.
pub fn set_visible(tab: Option<impl AsRef<str>>) {
    let tab = tab.as_ref().map(AsRef::as_ref);
    let (lock, changed) = state();
    let mut visibility = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if visibility.tab.as_deref() != tab {
        visibility.tab = tab.map(str::to_owned);
        changed.notify_all();
    }
}

pub fn is_visible(tab: &str) -> bool {
    let (lock, _) = state();
    lock.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .tab
        .as_deref()
        == Some(tab)
}

/// Park without polling until this tab becomes the active visible tab.
pub fn wait_visible(tab: &str) {
    let (lock, changed) = state();
    let mut visibility = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    while visibility.tab.as_deref() != Some(tab) {
        visibility = changed
            .wait(visibility)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}
pub fn wait_any_visible(tabs: &[&str]) {
    let (lock, changed) = state();
    let mut visibility = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    while !visibility
        .tab
        .as_deref()
        .is_some_and(|tab| tabs.contains(&tab))
    {
        visibility = changed
            .wait(visibility)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}


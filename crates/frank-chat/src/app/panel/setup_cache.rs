//! The settings and rules a side panel publish reads, held between publishes. The input stamp walk
//! that tells whether they are stale reads every settings file, so it runs on a blocking thread.

use std::cell::{OnceCell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use frank_panel_wire::RuleView;
use frank_runtime::generation::{InputStamp, StampCache};
use frank_runtime::panel;
use frank_runtime::runtime::setup::{Setup, load_rules};
use frank_settings::daemon::DaemonSettings;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::state::session_listings_landed;

/// The settings and rule views a publish reads, with the inputs they were read from.
pub(in crate::app) struct PanelSetup {
    trust_override: Option<bool>,
    cwd: PathBuf,
    stamp: InputStamp,
    /// Walks the inputs at most once per `daemon.generationStampTtlMs`. Its lock is held across a
    /// walk, so after the first stamp only the walking thread calls it.
    stamps: Arc<StampCache>,
    pub(in crate::app) setup: Arc<Setup>,
    pub(super) rules: Vec<RuleView>,
    /// Each role's saved fallbacks, filled by the first Roles publish that reads this entry. The
    /// role folders are stamp inputs, so an edit to one replaces the entry.
    pub(in crate::app) role_chains: OnceCell<BTreeMap<String, Vec<String>>>,
    /// The walk in flight or the last one that ran.
    walk: RefCell<Option<JoinHandle<()>>>,
    /// Set by a walk whose stamp differs from `stamp`.
    stale: Arc<AtomicBool>,
}

thread_local! {
    /// The last setup a publish loaded. A publish runs every feed message, and re-reading the settings,
    /// the rules and their files on each one stalls the loop, so it is reused while its inputs are
    /// unchanged. Only a read that succeeded is kept; an error is re-read by the next publish.
    static PANEL_SETUP: RefCell<Option<Rc<PanelSetup>>> = const { RefCell::new(None) };
}

/// Signalled by a walk that found the held setup stale; a signal with no waiter is kept.
static SETUP_STALE: Notify = Notify::const_new();

/// Set when that signal is taken, until the next pull of the Models rows takes it.
static STALE_LANDED: AtomicBool = AtomicBool::new(false);

/// Waits until a publish would draw something no other event announces: the first session list, a
/// daemon probe's answer, or settings a background walk found changed.
pub(in crate::app) async fn publish_inputs_landed() {
    tokio::select! {
        () = session_listings_landed() => {}
        () = crate::app::sidebar_feed::sessions::probe_answered() => {}
        () = SETUP_STALE.notified() => STALE_LANDED.store(true, Ordering::Release),
    }
}

/// Whether a walk's stale signal landed since the last call. Rows pulled from the held setup are
/// due again then, however recent their pull was.
pub(super) fn take_stale_landed() -> bool {
    STALE_LANDED.swap(false, Ordering::AcqRel)
}

impl PanelSetup {
    /// Whether the inputs still match the held stamp, as far as is known. Inside a runtime the walk
    /// runs on a blocking thread, one at a time, and a change it finds signals `SETUP_STALE`; with
    /// no runtime it runs here.
    fn fresh(&self) -> bool {
        if self.stale.load(Ordering::Acquire) {
            return false;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return self.stamps.stamp(&self.setup) == self.stamp;
        };
        let mut walk = self.walk.borrow_mut();
        if walk.as_ref().is_none_or(JoinHandle::is_finished) {
            let (stamps, setup) = (self.stamps.clone(), self.setup.clone());
            let (stale, stamp) = (self.stale.clone(), self.stamp);
            *walk = Some(runtime.spawn_blocking(move || {
                if stamps.stamp(&setup) != stamp {
                    stale.store(true, Ordering::Release);
                    SETUP_STALE.notify_one();
                }
            }));
        }
        true
    }
}

/// Marks the held setup stale, so the next publish reads what a save just wrote without waiting
/// for a walk. The entry stays: its input list is what that read stamps before it loads.
pub(in crate::app) fn drop_panel_setup() {
    PANEL_SETUP.with(|slot| {
        if let Some(held) = slot.borrow().as_ref() {
            held.stale.store(true, Ordering::Release);
        }
    });
}

/// The cached setup while its trust and working directory match and no walk has found its input
/// stamp moved, else a fresh `Setup::load` whose rules are read and kept. `Setup::load` has process
/// effects, so it runs on the calling thread and each real reload runs it. The stamp is taken before
/// the load, so an edit made during the load or the rules read reads as newer. Its input list comes
/// from the replaced entry; with none for this trust and directory, from one `Setup::read_in` first.
/// A load whose input list differs from that one stamps differently, so the next walk reloads once.
/// A file edit reloads at the publish that follows the walk that sees it; a changed trust override or
/// working directory reloads at once.
pub(in crate::app) fn panel_setup(
    agent_dir: &Path,
    trust_override: Option<bool>,
) -> Result<Rc<PanelSetup>> {
    let cwd = std::env::current_dir()?;
    let replaced = PANEL_SETUP
        .with(|slot| slot.borrow().clone())
        .filter(|held| held.trust_override == trust_override && held.cwd == cwd);
    let probe = match replaced {
        Some(held) if held.fresh() => return Ok(held),
        Some(held) => held.setup.clone(),
        None => Arc::new(Setup::read_in(cwd.clone(), trust_override)?),
    };
    let ttl = probe
        .global_only
        .settings
        .get::<DaemonSettings>()
        .generation_stamp_ttl_ms;
    let stamps = Arc::new(StampCache::new(Duration::from_millis(ttl)));
    let stamp = stamps.stamp(&probe);
    let setup = Arc::new(Setup::load(trust_override)?);
    let mut warnings = Vec::new();
    let project_config = setup.project_config();
    let rules = panel::rule_views(&load_rules(
        agent_dir,
        project_config.as_deref(),
        &mut warnings,
    ));
    let held = Rc::new(PanelSetup {
        trust_override,
        cwd,
        stamp,
        stamps,
        setup,
        rules,
        role_chains: OnceCell::new(),
        walk: RefCell::new(None),
        stale: Arc::default(),
    });
    PANEL_SETUP.with(|slot| *slot.borrow_mut() = Some(held.clone()));
    Ok(held)
}

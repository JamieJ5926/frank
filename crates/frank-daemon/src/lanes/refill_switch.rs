//! The refill pool's `lanes.refill` switch and `lanes.refillTarget` cap: a top-up pass re-reads those
//! two keys from the settings files at its start, so turning the pool on or off, or moving its target,
//! counts without a restart. The other pool keys stay the daemon's start-time values. A file
//! that does not load leaves the switch off and keeps the target it had.

use std::cell::Cell;
use std::sync::Arc;
use std::time::SystemTime;

use frank_runtime::generation::{Generation, reread_setup, settings_files_stamp};
use frank_runtime::runtime::setup::Setup;
use frank_settings::lanes::LanesSettings;

/// The held `lanes.refill` and `lanes.refillTarget` values and the settings-file stamp they were read
/// at. `on` and `target` answer with no I/O; `refresh` reads both directly from the settings files on
/// a blocking thread at the start of a top-up pass.
pub(crate) struct RefillSwitch {
    setup: Arc<Setup>,
    seen: Cell<Option<(SystemTime, SystemTime)>>,
    on: Cell<bool>,
    target: Cell<u32>,
}

/// The error a settings file that does not load gives: the pool launches nothing until it loads.
const LOAD_ERROR: &str = "the settings file could not be loaded, so the pool launches nothing until it loads";

impl RefillSwitch {
    pub(crate) fn new(base: Arc<Generation>) -> Self {
        let setup = Arc::clone(&base.setup);
        let lanes = setup.global_only.settings.get::<LanesSettings>();
        let on = lanes.refill;
        let target = lanes.refill_target;
        Self {
            setup,
            seen: Cell::new(None),
            on: Cell::new(on),
            target: Cell::new(target),
        }
    }

    /// The held switch value, with no I/O.
    pub(crate) fn on(&self) -> bool {
        self.on.get()
    }

    /// The held `lanes.refillTarget`, with no I/O.
    pub(crate) fn target(&self) -> u32 {
        self.target.get()
    }

    /// Re-read `lanes.refill` and `lanes.refillTarget` from the settings files. The stamp is taken before the read; when it
    /// matches the last successful read the held values stand, otherwise the settings files are read
    /// again with the selected profile and the run overrides laid over them, and both keys are taken
    /// from that result. A load error leaves the switch off and the target as it was until the file loads.
    pub(crate) async fn refresh(&self) -> Result<bool, String> {
        let setup = Arc::clone(&self.setup);
        let seen = self.seen.get();
        let held = (self.on.get(), self.target.get());
        let joined = tokio::task::spawn_blocking(move || {
            let now = settings_files_stamp(&setup);
            if seen == Some(now) {
                return (Some(now), Ok(held));
            }
            match reread_setup(&setup) {
                Ok(reread) => {
                    let lanes = reread.global_only.settings.get::<LanesSettings>();
                    (Some(now), Ok((lanes.refill, lanes.refill_target)))
                }
                Err(error) => (None, Err(format!("{LOAD_ERROR}: {error:#}"))),
            }
        })
        .await;
        match joined {
            Ok((stamp, result)) => {
                self.seen.set(stamp);
                match result {
                    Ok((on, target)) => {
                        self.on.set(on);
                        self.target.set(target);
                        Ok(on)
                    }
                    Err(error) => {
                        self.on.set(false);
                        Err(error)
                    }
                }
            }
            Err(error) => {
                self.seen.set(None);
                self.on.set(false);
                Err(format!("{LOAD_ERROR} ({error})"))
            }
        }
    }
}

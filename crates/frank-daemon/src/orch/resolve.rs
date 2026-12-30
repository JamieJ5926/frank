//! Seat and model resolution for a spawn.
//!
//! Precedence: an explicit model beats the seat's first model candidate, which beats the
//! caller's default. An unknown seat is refused, never defaulted. The model resolved here is what
//! a lane row shows until the lane's chat builds, which then resolves by `frank_loader::models`
//! (profile and playbook included) and writes the row back. Seats come from
//! `frank_loader`; this module adds no second model source.
//!
//! A live resolver holds one config generation and rebuilds it when its input stamp moved, before
//! each resolve, so a seat file, a role's `skills.toml` or a `modelRoles` row written under a running
//! daemon reaches the next spawn without a restart.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use frank_runtime::generation::{
    Generation, InputStamp, SpawnInputs, StampCache, input_stamp, reload,
};
use frank_loader::models;
use frank_settings::daemon::DaemonSettings;

use crate::orch::registry::SpawnError;

/// Where the resolved model came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedOrigin {
    Explicit,
    AgentFile,
    Default,
}

/// A spawn request before resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveRequest {
    pub seat: String,
    pub model: Option<String>,
}

/// A seat and model fixed for one lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLane {
    pub seat: String,
    pub model: String,
    pub origin: ResolvedOrigin,
}

/// The generation a live resolver holds, the stamp it was built at, and the inputs read from it.
struct Live {
    generation: Arc<Generation>,
    stamp: InputStamp,
    inputs: SpawnInputs,
    stamps: Arc<StampCache>,
}

/// Resolves spawn requests against the seats, from the generation the resolver holds.
pub struct Resolver {
    held: RefCell<Live>,
}

impl Resolver {
    /// A resolver that holds `generation` and rebuilds it from its files when an input changes, so an
    /// edit made while the daemon runs reaches the next spawn as it reaches a daemon that starts after
    /// it.
    pub fn live(generation: &Generation, stamp: InputStamp) -> anyhow::Result<Self> {
        let ttl = generation
            .setup
            .global_only
            .settings
            .get::<DaemonSettings>()
            .generation_stamp_ttl_ms;
        Ok(Self {
            held: RefCell::new(Live {
                generation: Arc::new(generation.clone()),
                stamp,
                inputs: SpawnInputs::of(generation)?,
                stamps: StampCache::shared(Duration::from_millis(ttl)),
            }),
        })
    }

    /// The generation the resolver holds, rebuilt first when an input moved since it was built.
    pub fn generation(&self) -> Option<Arc<Generation>> {
        let mut live = self.held.borrow_mut();
        let now = live.stamps.stamp(&live.generation.setup);
        if live.stamp != now {
            rebuild(&mut live, now);
        }
        Some(Arc::clone(&live.generation))
    }

    /// The loader's reason `seat` was skipped, when the seat's folder failed to load. `None` for a
    /// seat the loader loaded, or one it never saw.
    pub fn skip_reason(&self, seat: &str) -> Option<String> {
        let _ = self.generation();
        let live = self.held.borrow();
        live.inputs.seats.skip_reason(seat).map(str::to_owned)
    }

    /// The delegation level `seat` runs at: its `delegation` frontmatter, else the
    /// `prompt.delegation` default from the held generation's settings. `None` when the seat is
    /// not loaded.
    pub fn seat_delegation(&self, seat: &str) -> Option<frank_types::Delegation> {
        let _ = self.generation();
        let live = self.held.borrow();
        let default = live
            .generation
            .setup
            .loaded
            .settings
            .get::<frank_settings::prompt::PromptSettings>()
            .default_level();
        live.inputs
            .seats
            .seats
            .iter()
            .find(|row| row.name == seat)
            .map(|row| row.delegation.unwrap_or(default))
    }

    /// The seat's model list with each `@role` entry expanded, in order: the rows a lane on the seat
    /// can run on. Empty when the seat is not loaded.
    pub fn seat_rows(&self, seat: &str) -> Vec<String> {
        let _ = self.generation();
        let live = self.held.borrow();
        let inputs = &live.inputs;
        inputs
            .seats
            .seats
            .iter()
            .find(|row| row.name == seat)
            .map(|row| {
                row.models
                    .iter()
                    .filter_map(|entry| models::expand_alias(entry, &inputs.model_roles))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The generation the resolver holds, the stamp it was built at and the process's stamp cache, for a refresh
    /// that checks the inputs on a blocking thread.
    pub fn live_source(&self) -> Option<(Arc<Generation>, InputStamp, Arc<StampCache>)> {
        let live = self.held.borrow();
        Some((
            Arc::clone(&live.generation),
            live.stamp,
            Arc::clone(&live.stamps),
        ))
    }

    /// Installs `next`, rebuilt from `source` by `reload_if_moved`, when `source` is still the generation
    /// held. A refresh that finished after a spawn already rebuilt the held generation is dropped.
    pub fn install(&self, source: &Arc<Generation>, next: Arc<Generation>, stamp: InputStamp) {
        let mut live = self.held.borrow_mut();
        if Arc::ptr_eq(&live.generation, source) {
            adopt(&mut live, next, stamp);
        }
    }

    /// The names of the seats the loader last loaded, the names a spawn of this daemon can resolve. It does not
    /// check the input stamp, so `frank daemon status` never reloads on the event loop: a refresh started by
    /// `LaneRuntime::refresh_seat_names` installs a moved generation, and `resolve` checks the stamp on each spawn.
    pub fn seat_names(&self) -> Vec<String> {
        let live = self.held.borrow();
        live.inputs
            .seats
            .seats
            .iter()
            .map(|row| row.name.clone())
            .collect()
    }

    /// The approval mode this daemon's held generation loads, for `Op::Status`: a live daemon
    /// answers its loaded mode. Status never walks the
    /// config trees and never triggers a synchronous reload on the serve loop: it reads the held
    /// generation as `seat_names` does, so its freshness comes from the `refresh_seat_names` tick
    /// installing a moved generation off-thread and from `generation()` on the spawn paths.
    pub fn placed_settings(&self) -> Option<frank_types::ApprovalMode> {
        let live = self.held.borrow();
        Some(
            live.generation
                .setup
                .loaded
                .settings
                .get::<frank_settings::tools::ToolsSettings>()
                .approval_mode,
        )
    }

    /// The anthropic account labels this daemon's held generation carries: labels only. Like
    /// `placed_settings`, status reads the held generation without walking or reloading.
    pub fn anthropic_accounts(&self) -> Vec<String> {
        let live = self.held.borrow();
        live.generation
            .accounts
            .accounts
            .iter()
            .filter(|account| account.provider == "anthropic")
            .map(|account| account.label.clone())
            .collect()
    }

    /// `Ok(None)` when the seat is not loaded. `Err(NoDefaultModel)` when the seat falls back to the
    /// default and no default model is set; the error carries the no-credential line.
    pub fn resolve(&self, request: &ResolveRequest) -> Result<Option<ResolvedLane>, SpawnError> {
        let _ = self.generation();
        let live = self.held.borrow();
        let inputs = &live.inputs;
        let Some(seat) = inputs
            .seats
            .seats
            .iter()
            .find(|seat| seat.name == request.seat)
        else {
            return Ok(None);
        };
        if let Some(model) = &request.model {
            return Ok(Some(ResolvedLane {
                seat: seat.name.clone(),
                model: models::expand_alias(model, &inputs.model_roles)
                    .unwrap_or_else(|| model.clone()),
                origin: ResolvedOrigin::Explicit,
            }));
        }
        let first = seat
            .models
            .iter()
            .find_map(|entry| models::expand_alias(entry, &inputs.model_roles));
        if let Some(model) = first {
            return Ok(Some(ResolvedLane {
                seat: seat.name.clone(),
                model,
                origin: ResolvedOrigin::AgentFile,
            }));
        }
        if inputs.default_model.is_empty() {
            let text =
                match frank_runtime::runtime::no_credential(
                    &live.generation.setup.agent_dir,
                    None,
                    &live.generation.setup.person_disabled_providers,
                ) {
                    Ok(text) => text,
                    Err(error) => format!("{error:#}"),
                };
            return Err(SpawnError::NoDefaultModel(text));
        }
        Ok(Some(ResolvedLane {
            seat: seat.name.clone(),
            model: inputs.default_model.clone(),
            origin: ResolvedOrigin::Default,
        }))
    }
}

/// Rebuilds `live` from its files and stamps it `now`, the stamp read before the reload so an edit
/// made during it reads as newer on the next call. A default model that no longer resolves keeps
/// the previous one.
fn rebuild(live: &mut Live, now: InputStamp) {
    let next = Arc::new(reload(&live.generation).0);
    adopt(live, next, now);
}

/// The blocking half of a refresh: reads `source`'s input stamp through `stamps`, the process's cache, and
/// when it moved since `held` reloads `source`. A stamp inside the cache's TTL is the last walk's, so a
/// seat-refresh tick, a spawn and the panel's settings check share one walk. The panel's settings
/// check runs right after the stamp is taken, so it applies an edit on the tick that walked, with or
/// without a panel open. It reads files and may load settings, so it runs on a blocking thread; the
/// result goes to `Resolver::install`.
pub fn reload_if_moved(
    source: &Generation,
    held: InputStamp,
    stamps: &StampCache,
) -> Option<(Arc<Generation>, InputStamp)> {
    let now = stamps.stamp(&source.setup);
    crate::panel_reads::apply_process_edits();
    (now != held).then(|| (Arc::new(reload(source).0), now))
}

/// The generation's current input stamp, read from its files.
pub fn input_stamp_of(source: &Generation) -> InputStamp {
    input_stamp(&source.setup)
}

/// Like `reload_if_moved`, keeping the reload outcome so a caller that cannot proceed on kept
/// surfaces (a failed file load) can fail with that error instead of reading old values. `now` is the
/// caller's already-fresh stamp, so the inputs are not walked again here.
pub fn reload_if_moved_gen(
    source: &Generation,
    held: InputStamp,
    now: InputStamp,
) -> Option<(Arc<Generation>, frank_runtime::generation::ReloadOutcome)> {
    (now != held).then(|| {
        let (next, outcome) = reload(source);
        (Arc::new(next), outcome)
    })
}

/// Holds `next` as the live generation, stamped `now`. A default model that no longer resolves keeps
/// the previous one.
fn adopt(live: &mut Live, next: Arc<Generation>, now: InputStamp) {
    let default_model = SpawnInputs::of(&next).map_or_else(
        |_| live.inputs.default_model.clone(),
        |fresh| fresh.default_model,
    );
    live.inputs = SpawnInputs {
        seats: Arc::clone(&next.seats),
        model_roles: next.settings().model_roles.clone(),
        default_model,
    };
    live.generation = next;
    live.stamps.reconcile(&live.generation.setup, now);
    live.stamp = now;
}

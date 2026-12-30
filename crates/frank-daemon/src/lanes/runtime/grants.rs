//! What a spawn's tree carries for each seat: the model grants a person set, and the routes the machine
//! that placed the tree resolved. Both are inherited, and the spawn request wins.

use frank_lanes::children::{LaneSpawn, RoleRoute};
use frank_runtime::generation::{Generation, SpawnInputs};
use frank_runtime::runtime::{launch_level, launch_models};
use std::cell::LazyCell;
use std::collections::BTreeMap;

use super::LaneRuntime;
use super::step::canonical;

/// The per-seat model grants this spawn's tree carries: the parent row's grants with the
/// request's own overlaid on top (the request wins per seat).
pub(super) fn model_grants(runtime: &LaneRuntime, request: &LaneSpawn) -> BTreeMap<String, String> {
    let mut grants = request
        .parent
        .as_deref()
        .and_then(|parent| {
            runtime
                .orch
                .borrow()
                .lane(parent)
                .map(|lane| lane.model_grants.clone())
        })
        .unwrap_or_default();
    grants.extend(request.model_grants.clone());
    grants
}

/// `models` as this machine's catalog names them, each once, so a machine with another default provider
/// runs the same ones. An id the catalog has no row for is left out, as a chat here skips it. When the
/// catalog has a row for none of them, `models` stays as given.
pub(super) fn qualified(generation: &Generation, models: Vec<String>) -> Vec<String> {
    let mut named = Vec::with_capacity(models.len());
    for id in &models {
        if let Ok(id) = canonical(generation, id)
            && !named.contains(&id)
        {
            named.push(id);
        }
    }
    if named.is_empty() { models } else { named }
}

/// The routes a lane placed from this daemon takes along: for each seat `generation` loads, the models,
/// [`qualified`], and the thinking level a lane on it would start with here. A seat that names no model
/// runs the default model here, so its route names that one.
pub(super) fn placed_routes(generation: &Generation) -> BTreeMap<String, RoleRoute> {
    let default_model = LazyCell::new(|| {
        SpawnInputs::of(generation)
            .ok()
            .map(|inputs| inputs.default_model)
            .filter(|model| !model.is_empty())
    });
    generation
        .seats
        .seats
        .iter()
        .map(|seat| {
            let launch = launch_models(seat, None, generation);
            let thinking = Some(launch_level(Some(&launch), generation.settings()));
            let mut models = launch.models;
            if models.is_empty() {
                models.extend(default_model.iter().cloned());
            }
            let models = qualified(generation, models);
            (seat.name.clone(), RoleRoute { models, thinking })
        })
        .collect()
}

/// The routes this spawn's tree carries: the request's own, else those of the lane it revives, else
/// the parent row's.
fn role_routes(runtime: &LaneRuntime, request: &LaneSpawn) -> BTreeMap<String, RoleRoute> {
    if !request.role_routes.is_empty() {
        return request.role_routes.clone();
    }
    let orch = runtime.orch.borrow();
    request
        .revive
        .as_ref()
        .and_then(|revive| orch.lane_or_archived(&revive.from))
        .map(|row| row.role_routes.clone())
        .filter(|routes| !routes.is_empty())
        .or_else(|| {
            let parent = request.parent.as_deref()?;
            Some(orch.lane(parent)?.role_routes.clone())
        })
        .unwrap_or_default()
}

/// Puts the routes `request`'s tree carries on it, and fills what the request left open from the route
/// of its seat, so nothing after this reads this machine's settings for that seat. A model the spawn or
/// a grant names runs alone when it carried no chain. A carried chain keeps its first row, the named
/// model or the one a revived child ended on, and takes the route's rows after it in place of this
/// machine's. A revive with no chain whose model is marked `carried_model` heads the chain with it too,
/// so it pins nothing; any other model a revive names, an explicit one or an automatic retry's, runs
/// alone. A resumed session keeps the level it saved. A request whose tree carries no route for its seat
/// is left as it is.
pub(super) fn follow_route(runtime: &LaneRuntime, request: &mut LaneSpawn) {
    request.role_routes = role_routes(runtime, request);
    let Some(seat) = request.role.as_deref() else {
        return;
    };
    let Some(RoleRoute { models, thinking }) = request.role_routes.get(seat).cloned() else {
        return;
    };
    let carries_last_model = request.chain.is_empty()
        && request
            .revive
            .as_ref()
            .is_some_and(|revive| revive.carried_model);
    if carries_last_model {
        request.chain.extend(request.model.take());
    }
    let named = request.model.is_some() || model_grants(runtime, request).contains_key(seat);
    if !named || !request.chain.is_empty() {
        request.chain.truncate(1);
        for model in models {
            if !request.chain.contains(&model) {
                request.chain.push(model);
            }
        }
    }
    if request.resume.is_none() {
        request.thinking = request.thinking.or(thinking);
    }
}

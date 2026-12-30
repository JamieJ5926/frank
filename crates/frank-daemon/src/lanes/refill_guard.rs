//! The refill model guard: `lanes.refillDenyModels` refuses a pool unit whose seat runs a denied model.

use frank_settings::lanes::LanesSettings;

use super::runtime::LaneRuntime;

/// True when `seat`'s model may run `unit`. A denied seat, or one that does not resolve, logs why
/// and returns false so the settle claims nothing.
pub(super) fn model_allowed(
    rt: &LaneRuntime,
    lanes: &LanesSettings,
    seat: &str,
    unit: &str,
) -> bool {
    let resolve = |seat: &str| {
        rt.orch()
            .resolve_seat(seat)
            .map_err(|error| error.to_string())
            .and_then(|lane| {
                lane.map(|lane| lane.model)
                    .ok_or_else(|| "seat is not loaded".to_owned())
            })
    };
    match denied_seat(seat, resolve, &lanes.refill_deny_models) {
        None => true,
        Some(reason) => {
            eprintln!("frank-daemon: refill skipped unit {unit}: {reason}");
            false
        }
    }
}

/// Why `lanes.refillDenyModels` refuses `seat`, or None when its model may run. `resolve` gives the
/// seat's model; a seat that does not resolve is refused with its error.
fn denied_seat(
    seat: &str,
    resolve: impl FnOnce(&str) -> Result<String, String>,
    deny: &[String],
) -> Option<String> {
    let model = match resolve(seat) {
        Ok(model) => model,
        Err(error) => return Some(format!("cannot resolve seat {seat}: {error}")),
    };
    let bare = model
        .split_once('/')
        .map_or(model.as_str(), |(_, bare)| bare);
    deny.iter()
        .find(|prefix| model.starts_with(prefix.as_str()) || bare.starts_with(prefix.as_str()))
        .map(|prefix| {
            format!(
                "seat {seat} resolves to {model}, denied by lanes.refillDenyModels entry \"{prefix}\""
            )
        })
}


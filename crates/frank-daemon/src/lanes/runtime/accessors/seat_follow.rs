//! A running lane that nothing pinned follows its seat's model when a setting changes it.
//! The switch is staged for the lane's next model request. A lane whose row has `launch_model` set
//! is never moved.

use super::*;
use frank_types::ThinkingLevel;

/// What a seat resolved to when last read.
struct SeatPick {
    model: String,
    /// The seat's fallback list, canonical, first model first.
    models: Vec<String>,
    thinking: Option<ThinkingLevel>,
    /// The level a seat without its own level runs, as its generation read it.
    inherited: ThinkingLevel,
}

/// A seat whose fallback list or level changed, for the lanes it governs.
struct Restage {
    models: Vec<String>,
    thinking: Option<ThinkingLevel>,
    /// The level the seat had before; a lane still running it takes the new one.
    was: Option<ThinkingLevel>,
}

/// An enrolled lane, until its chat serves the new model.
#[derive(Clone)]
struct Waiting {
    seat: String,
    olds: BTreeSet<String>,
    new: String,
    /// The seat level the lane was last given: a lane still running it takes the seat's new one.
    level: Option<ThinkingLevel>,
    /// The chat refused `new`: the lane is not tried again until the seat's model changes. It stays
    /// enrolled because its row keeps the old model, so nothing would enrol it again.
    refused: bool,
}

struct Follow {
    /// The generation `seats` was read from.
    generation: Option<Arc<Generation>>,
    seats: BTreeMap<String, SeatPick>,
    waiting: BTreeMap<String, Waiting>,
}

thread_local! {
    static FOLLOW: RefCell<Follow> = const {
        RefCell::new(Follow {
            generation: None,
            seats: BTreeMap::new(),
            waiting: BTreeMap::new(),
        })
    };
}

/// The catalog's `provider/id` for `id`, or `id` when the catalog does not have it.
fn canonical(generation: &Generation, id: &str) -> String {
    let row = match generation.settings().default_provider.as_deref() {
        Some(provider) if !id.contains('/') => generation.catalog.find(&format!("{provider}/{id}")),
        _ => generation.catalog.find(id),
    };
    row.map_or_else(
        |_| id.to_owned(),
        |row| format!("{}/{}", row.model.provider, row.model.id),
    )
}

/// Whether `rows` holds `model`, under any of its spellings.
fn names(rows: &[String], model: &str) -> bool {
    rows.iter()
        .any(|row| crate::lanes::revive::same_model(model, row))
}

impl LaneRuntime {
    /// One pass: notes the seats whose model changed, then moves the enrolled lanes that are ready.
    pub(super) async fn follow_seats(self: &Rc<Self>) {
        let (changes, restaged) = self.note_seat_changes();
        let enrolled: Vec<String> =
            FOLLOW.with_borrow(|follow| follow.waiting.keys().cloned().collect());
        let mut moved: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for lane in enrolled {
            let Some((seat, from, to)) = self.follow_lane(&lane).await else {
                continue;
            };
            if changes.contains_key(&seat) {
                moved.entry(seat).or_default().push(lane);
            } else {
                crate::log::line(&format!(
                    "frank-daemon: setting modelRoles.{seat}: {from} -> {to}: moved {lane}"
                ));
            }
        }
        self.stage_seat_lists(&restaged);
        for (seat, (old, new)) in changes {
            let lanes = moved
                .get(&seat)
                .map_or_else(|| "none".to_owned(), |lanes| lanes.join(", "));
            crate::log::line(&format!(
                "frank-daemon: setting modelRoles.{seat}: {old} -> {new}: moved {lanes}"
            ));
        }
    }

    /// Reads the seats of a generation not read yet, however it was installed, and enrols the lanes
    /// of each seat whose model changed. Returns those seats with their old and new model. A seat
    /// seen for the first time is only recorded.
    fn note_seat_changes(&self) -> (BTreeMap<String, (String, String)>, BTreeMap<String, Restage>) {
        let mut changes = BTreeMap::new();
        let mut restaged = BTreeMap::new();
        let Some(generation) = self.held_generation() else {
            return (changes, restaged);
        };
        let read = FOLLOW.with_borrow(|follow| {
            follow
                .generation
                .as_ref()
                .is_some_and(|last| Arc::ptr_eq(last, &generation))
        });
        if read {
            return (changes, restaged);
        }
        for name in self.seat_names() {
            let Ok(Some(resolved)) = self.orch.borrow().resolve_seat(&name) else {
                continue;
            };
            let launched = generation
                .seats
                .seats
                .iter()
                .find(|row| row.name == name)
                .map(|row| frank_runtime::runtime::launch_models(row, None, &generation));
            let pick = SeatPick {
                model: canonical(&generation, &resolved.model),
                models: launched.as_ref().map_or_else(Vec::new, |launched| {
                    launched
                        .models
                        .iter()
                        .map(|model| canonical(&generation, model))
                        .collect()
                }),
                thinking: launched.and_then(|launched| launched.thinking),
                inherited: frank_runtime::runtime::launch_level(None, generation.settings()),
            };
            let new = pick.model.clone();
            FOLLOW.with_borrow_mut(|follow| {
                // A seat with no level of its own runs the inherited one of its own generation, so compare
                // what each runs.
                let (models_now, thinking_now, inherited_now) =
                    (pick.models.clone(), pick.thinking, pick.inherited);
                let Some(previous) = follow.seats.insert(name.clone(), pick) else {
                    return;
                };
                let was = previous.thinking.unwrap_or(previous.inherited);
                let now = thinking_now.unwrap_or(inherited_now);
                if previous.models != models_now || was != now {
                    restaged.insert(
                        name.clone(),
                        Restage {
                            models: models_now,
                            thinking: Some(now),
                            was: Some(was),
                        },
                    );
                }
                if previous.model == new {
                    return;
                }
                for entry in follow
                    .waiting
                    .values_mut()
                    .filter(|entry| entry.seat == name)
                {
                    entry.olds.insert(previous.model.clone());
                    entry.new.clone_from(&new);
                    entry.refused = false;
                }
                for row in self.orch.borrow().roster() {
                    if row.state != LaneState::Running
                        || row.seat != name
                        || row.remote.is_some()
                        || row.launch_model.is_some()
                        || !row.chain.is_empty()
                        || row
                            .model
                            .as_deref()
                            .is_none_or(|model| canonical(&generation, model) != previous.model)
                    {
                        continue;
                    }
                    follow
                        .waiting
                        .entry(row.id.clone())
                        .or_insert_with(|| Waiting {
                            seat: name.clone(),
                            olds: BTreeSet::from([previous.model.clone()]),
                            new: new.clone(),
                            level: previous.thinking,
                            refused: false,
                        });
                }
                changes.insert(name.clone(), (previous.model, new));
            });
        }
        FOLLOW.with_borrow_mut(|follow| follow.generation = Some(generation));
        (changes, restaged)
    }

    /// Stages each restaged seat's fallback list, and its level where the lane still runs the old one, on the
    /// lanes it governs, for their next request. A lane keeps its model and account: the list decides only what
    /// follows a failure. A lane on a named model (`launch_model`) or carrying a chain is not the seat's, so it
    /// is left as it is.
    fn stage_seat_lists(&self, restaged: &BTreeMap<String, Restage>) {
        if restaged.is_empty() {
            return;
        }
        let lanes: Vec<(String, String)> = self
            .orch
            .borrow()
            .roster()
            .iter()
            .filter(|row| {
                row.state == LaneState::Running
                    && row.launch_model.is_none()
                    && row.remote.is_none()
                    && row.chain.is_empty()
            })
            .filter(|row| restaged.contains_key(&row.seat))
            .map(|row| (row.id.clone(), row.seat.clone()))
            .collect();
        for (lane, seat) in lanes {
            let Some(restage) = restaged.get(&seat) else {
                continue;
            };
            let Some(chat) = self.live.borrow().get(&lane).and_then(|live| live.chat.clone()) else {
                continue;
            };
            // A level edit does not depend on the list: an unresolved fallback fails the list alone.
            if let Err(error) = chat.stage_fallbacks(&restage.models) {
                crate::log::line(&format!(
                    "frank-daemon: setting modelRoles.{seat}: {lane} fallback list not staged: {error:#}"
                ));
            }
            // The lane runs the old seat level clamped to its model, so that is what it is compared with.
            if let (Some(was), Some(level)) = (restage.was, restage.thinking)
                && was != level
                && chat.thinking().1 == chat.clamped_thinking(was)
                && let Err(error) = chat.set_thinking_level(level)
            {
                crate::log::line(&format!(
                    "frank-daemon: setting modelRoles.{seat}: {lane} level not staged: {error:#}"
                ));
            }
        }
    }

    /// Records on a lane that carries a chain which of its rows `seat` names on this machine as the
    /// lane starts, for [`Self::drop_removed_models`]. Settings that do not load record nothing.
    pub(in crate::lanes) async fn record_seat_named(
        &self,
        lane: &str,
        chain: &[String],
        seat: &str,
        cwd: &std::path::Path,
        profile: Option<&str>,
        trust: Option<bool>,
    ) {
        if chain.is_empty() {
            return;
        }
        let Ok((_, shared)) = self.host_shared_off_thread(cwd, profile, trust).await else {
            return;
        };
        let named = Self::seat_models(&shared.generation(), seat);
        let mut recorded = chain.to_vec();
        recorded.retain(|model| names(&named, model));
        self.orch.borrow_mut().amend_row(lane, |row| row.seat_named = recorded);
    }

    /// Drops from a carried chain each row in `recorded` (the rows `seat` named on this machine when
    /// the lane started) that the seat no longer names. A row it never named stays: the placer's seat
    /// may name rows this machine's does not.
    pub(in crate::lanes) fn drop_removed_models(
        chain: &mut Vec<String>,
        recorded: &[String],
        generation: &Generation,
        seat: &str,
    ) {
        let named = Self::seat_models(generation, seat);
        chain.retain(|model| !names(recorded, model) || names(&named, model));
    }

    /// The models `seat` resolves on this machine, empty when it is not loaded.
    pub(crate) fn seat_models(generation: &Generation, seat: &str) -> Vec<String> {
        generation
            .seats
            .seats
            .iter()
            .find(|row| row.name == seat)
            .map(|row| frank_runtime::runtime::launch_models(row, None, generation).models)
            .unwrap_or_default()
    }

    /// Moves enrolled `lane` when its chat serves one of its old models, and returns its seat and
    /// the models it left and took. A lane on a fallback route or a step-down model waits.
    async fn follow_lane(self: &Rc<Self>, lane: &str) -> Option<(String, String, String)> {
        let entry = FOLLOW.with_borrow(|follow| follow.waiting.get(lane).cloned())?;
        let drop_lane = || FOLLOW.with_borrow_mut(|follow| follow.waiting.remove(lane));
        // No await lies between this `launch_model` check and the switch.
        let gone = self
            .orch
            .borrow()
            .lane(lane)
            .is_none_or(|row| row.state != LaneState::Running || row.launch_model.is_some());
        if gone {
            drop_lane();
            return None;
        }
        if entry.refused {
            return None;
        }
        let chat = self
            .live
            .borrow()
            .get(lane)
            .and_then(|live| live.chat.clone())?;
        let serving = chat.serving_model();
        // The chat's own pick names a staged switch before its route serves it.
        if format!("{}/{}", chat.provider(), chat.model_id()) == entry.new {
            if serving == entry.new {
                drop_lane();
            }
            return None;
        }
        if !entry.olds.contains(&serving) {
            return None;
        }
        let level = FOLLOW
            .with_borrow(|follow| follow.seats.get(&entry.seat).and_then(|pick| pick.thinking))
            .filter(|_| entry.level == Some(chat.thinking().1));
        match self
            .switch_model(lane, &chat, &entry.new, level, false)
            .await
        {
            Ok((from, to)) => {
                if level.is_some() {
                    FOLLOW.with_borrow_mut(|follow| {
                        if let Some(waiting) = follow.waiting.get_mut(lane) {
                            waiting.level = Some(chat.thinking().1);
                        }
                    });
                }
                Some((entry.seat, from, to))
            }
            Err(error) => {
                FOLLOW.with_borrow_mut(|follow| {
                    if let Some(waiting) = follow.waiting.get_mut(lane) {
                        waiting.refused = true;
                    }
                });
                crate::log::line(&format!(
                    "frank-daemon: setting modelRoles.{}: {lane} not moved to {}: {error}",
                    entry.seat, entry.new
                ));
                None
            }
        }
    }
}

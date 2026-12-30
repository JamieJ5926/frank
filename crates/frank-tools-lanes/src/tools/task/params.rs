//! What one `task` call may name: its context, its items, the effort ladder an item's `effort`
//! takes, and the caps an item's `budget` sets on its lane.

use crate::spawn_host::SpawnHost;
use frank_agent::agent_loop::normalize_arguments;
use frank_agent::offered_definitions::strip_intent;
use frank_archive::claim_check::git_common_dir;
use frank_lanes::children::SpawnBudget;
use frank_fs::path_utils::{expand_path, expand_tilde, resolve_to_cwd};
use frank_loader::brief::{BriefParts, Width};
use frank_settings::task::{DispatchMode, LaunchPreset, WaitMode};
use frank_types::{JsonObject, ThinkingLevel};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::DEFAULT_AGENT;
use super::brief_check;
use super::schemas::{budget_schema, models_schema};
use super::spawn_text::lane_refused_fields;
use super::spawn_facts::DELIVERABLE_NAMES;
use super::workers::models_match;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TaskParams {
    pub(super) context: Option<String>,
    #[serde(default)]
    pub(super) tasks: Vec<TaskItem>,
    pub(super) wait: Option<Vec<String>>,
    /// How `wait` returns. Absent: `task.waitMode`. Refused without `wait`.
    #[serde(default)]
    pub(super) mode: Option<WaitMode>,
    /// How a multi-item call starts its children: `batch` all at once, `stream` at most
    /// `concurrency` at a time. Absent: `task.dispatch`. Valid without `wait`.
    #[serde(default)]
    pub(super) dispatch: Option<DispatchMode>,
    /// Most children a `stream` call keeps running at once; 0 counts as 1. Absent:
    /// `task.streamConcurrency`. Ignored in `batch` mode.
    #[serde(default)]
    pub(super) concurrency: Option<u32>,
    /// Replaces one section of a running child's brief. Alone in the call.
    #[serde(default)]
    pub(super) amend: Option<Amend>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Amend {
    pub(super) id: String,
    pub(super) section: String,
    pub(super) text: String,
}

/// What a `task` call is. The tool and `wait_of` both read it here, so they cannot differ.
pub(super) enum Call {
    /// It edits a running child's brief.
    Amend(Amend),
    /// It names an `amend` beside `tasks` or `wait`, which the tool refuses.
    MixedAmend,
    /// It blocks on these children.
    Wait(Vec<String>, Option<WaitMode>),
    /// It spawns, or the spawn path refuses it.
    Other,
}

impl TaskParams {
    /// An `amend` with a blank `id` and an empty `tasks` are absent: a model that fills every
    /// optional field sends them.
    pub(super) fn call(self) -> Call {
        if let Some(amend) = self.amend.filter(|amend| !amend.id.trim().is_empty()) {
            return if self.tasks.is_empty() && self.wait.is_none() {
                Call::Amend(amend)
            } else {
                Call::MixedAmend
            };
        }
        match self.wait {
            Some(ids) if self.tasks.is_empty() && !ids.is_empty() => Call::Wait(ids, self.mode),
            _ => Call::Other,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TaskItem {
    pub(super) name: Option<String>,
    pub(super) agent: Option<String>,
    pub(super) task: Option<String>,
    pub(super) playbook: Option<String>,
    pub(super) goal: Option<String>,
    pub(super) target: Option<String>,
    pub(super) change: Option<String>,
    pub(super) acceptance: Option<String>,
    #[serde(rename = "solutionSpace")]
    pub(super) solution_space: Option<String>,
    pub(super) effort: Option<String>,
    /// Model this child runs, in the form `frank --model` takes. Absent: the seat's model.
    pub(super) model: Option<String>,
    /// `model` was bound from the reviewer panel, not named by the caller, so the lane may leave it on quota.
    #[serde(skip)]
    pub(super) panel_bound: bool,
    /// Per-seat model grant for this tree: each seat's children and descendants run on its model. A
    /// root chat only.
    #[serde(default)]
    pub(super) models: Option<BTreeMap<String, String>>,
    pub(super) width: Option<String>,
    pub(super) machine: Option<String>,
    /// The directory the child runs in, a checkout of the repository it works on. Absent: the chat's
    /// directory. Refused with `machine`.
    pub(super) cwd: Option<String>,
    #[serde(default)]
    pub(super) isolated: bool,
    /// Share the parent's checkout for this write item instead of giving it a worktree, for an item
    /// that must write where the parent works, such as a gitignored notes/ in the main checkout.
    /// Default false.
    #[serde(default)]
    pub(super) shared: bool,
    /// The caps this item's lane runs under: the same six keys `frank lane spawn --budget` takes.
    #[serde(default)]
    pub(super) budget: Option<SpawnBudget>,
    /// A named launch preset from `task.presets`, filling the fields this item leaves out.
    pub(super) preset: Option<String>,
    /// The named setup (profile) this child and every agent below it run on. Absent: the caller's.
    pub(super) profile: Option<String>,
    /// Catalog model ids the child's review step runs one reviewer task each on. Absent: `task.panels.reviewer`.
    pub(super) reviewers: Option<Vec<String>>,
    /// What the child delivers: `code`, `vault`, `verify`, `research` or `pr`. Absent: none recorded.
    pub(super) deliverable: Option<String>,
    /// The repository the child's work goes to, free text. Required: a blank or absent repo refuses the item.
    pub(super) repo: Option<String>,
}

/// The brief an item carries: its own words in `task`, or a playbook name beside the parts the item
/// writes itself, which Frank fills into that playbook's skeleton.
pub(super) enum Form<'a> {
    Text(&'a str),
    Named(Named<'a>),
}

pub(super) struct Named<'a> {
    pub(super) playbook: &'a str,
    pub(super) parts: BriefParts<'a>,
    /// The item's own `task` text, appended after the playbook's skeleton.
    pub(super) free: Option<&'a str>,
}

impl TaskItem {
    /// The brief this item carries. An item that writes neither form is refused with the fix, before
    /// any child spawns. An item that names a playbook with both a `goal` and an `acceptance` is filled
    /// into that playbook's skeleton, and its `task` text is appended after it. A playbook with a blank
    /// `goal` or `acceptance` has no skeleton to fill, so its `task` text is the brief, and the
    /// playbook name is carried by the `playbook:` line the spawn adds.
    pub(super) fn form(&self) -> Result<Form<'_>, String> {
        let playbook = self.playbook().filter(|name| !is_none_playbook(name));
        let parts_given = [&self.goal, &self.target, &self.change, &self.acceptance]
            .iter()
            .any(|part| non_empty(part.as_deref()).is_some());
        match (self.text(), playbook) {
            (None, None) if parts_given && self.playbook().is_some() => Err(
                "the item names playbook `none` but gives `goal`, `target`, `change` or `acceptance`, which fill a playbook's skeleton; name a playbook, or write the whole brief in `task`".to_owned(),
            ),
            (None, None) => Err(self.missing_brief()),
            (Some(text), None) => Ok(Form::Text(text)),
            (Some(text), Some(_))
                if [&self.goal, &self.target, &self.change, &self.acceptance]
                    .iter()
                    .all(|part| non_empty(part.as_deref()).is_none()) =>
            {
                Ok(Form::Text(text))
            }
            (free, Some(playbook)) => Ok(Form::Named(Named {
                playbook,
                parts: BriefParts {
                    name: self.name.as_deref().unwrap_or_default(),
                    goal: self.part("goal")?,
                    target: self.target.as_deref().unwrap_or_default().trim(),
                    change: self.change.as_deref().unwrap_or_default().trim(),
                    acceptance: self.part("acceptance")?,
                },
                free,
            })),
        }
    }

    /// The one line a card shows for this item: its own words, or the goal it was launched with.
    pub(super) fn objective(&self) -> Option<String> {
        match self.form() {
            Ok(Form::Text(text)) => Some(text.to_owned()),
            Ok(Form::Named(named)) => Some(named.parts.goal.to_owned()),
            Err(_) => self.task.clone(),
        }
    }

    /// The item with the named preset's fields filled in where the item leaves them blank or absent.
    /// The item's own fields win, and `budget` merges per axis. An unknown name refuses the item and
    /// names the configured presets. The preset's fit for the child's effective playbook is judged
    /// at spawn, once the brief text is known; a preset with no `playbooks` key (`None`) is unrestricted.
    pub(super) fn with_preset(
        mut self,
        presets: &BTreeMap<String, LaunchPreset>,
    ) -> std::result::Result<TaskItem, String> {
        let Some(name) = non_empty(self.preset.as_deref()) else {
            return Ok(self);
        };
        let preset = presets.get(name).cloned().ok_or_else(|| {
            if presets.is_empty() {
                format!(
                    "unknown preset \"{name}\"; no presets are configured; add one under [task.presets]"
                )
            } else {
                format!(
                    "unknown preset \"{name}\"; configured presets: {}",
                    presets.keys().map(String::as_str).collect::<Vec<_>>().join(", ")
                )
            }
        })?;
        if non_empty(self.model.as_deref()).is_none() {
            self.model = preset.model;
        }
        if non_empty(self.effort.as_deref()).is_none() {
            self.effort = preset.effort.map(|level| level.name().to_owned());
        }
        if non_empty(self.width.as_deref()).is_none() {
            self.width = preset.width;
        }
        if non_empty(self.solution_space.as_deref()).is_none() {
            self.solution_space = preset.solution_space;
        }
        if non_empty(self.agent.as_deref()).is_none() {
            self.agent = preset.agent;
        }
        // An item's `reviewers` list, `[]` included, wins; a preset's `[]` is an explicit empty list.
        if self.reviewers.is_none() {
            self.reviewers = preset.panel;
        }
        self.budget = match (self.budget, preset.budget) {
            (item, None) => item,
            (None, preset) => preset,
            (Some(item), Some(preset)) => Some(SpawnBudget {
                requests: item.requests.or(preset.requests),
                input_tokens: item.input_tokens.or(preset.input_tokens),
                output_tokens: item.output_tokens.or(preset.output_tokens),
                usd_micros: item.usd_micros.or(preset.usd_micros),
                wall_secs: item.wall_secs.or(preset.wall_secs),
                account_usage: item.account_usage.or(preset.account_usage),
            }),
        };
        Ok(self)
    }

    fn text(&self) -> Option<&str> {
        non_empty(self.task.as_deref())
    }

    pub(super) fn playbook(&self) -> Option<&str> {
        non_empty(self.playbook.as_deref())
    }

    /// A part a named brief cannot leave out, or the refusal naming it.
    fn part(&self, name: &str) -> Result<&str, String> {
        self.part_value(name).ok_or_else(|| {
            format!(
                "a brief that names a playbook needs a non-empty `{name}`; add one, or write the whole brief in `task`"
            )
        })
    }

    /// The text the item wrote for one brief part, trimmed; `None` when it wrote none.
    fn part_value(&self, name: &str) -> Option<&str> {
        non_empty(match name {
            "goal" => self.goal.as_deref(),
            "target" => self.target.as_deref(),
            "change" => self.change.as_deref(),
            _ => self.acceptance.as_deref(),
        })
    }

    /// The brief parts the item wrote, in the order `form` fills them.
    fn written_parts(&self) -> Vec<&'static str> {
        BRIEF_PARTS
            .into_iter()
            .filter(|name| self.part_value(name).is_some())
            .collect()
    }

    /// The refusal for an item that names neither a `task` text nor a `playbook`. An item that wrote
    /// no part at all gets the bare form; one that wrote parts gets a refusal naming them, because a
    /// part fills a playbook's skeleton and the item names none, so `playbook` is the one field it
    /// still needs. The bare form names the call's `context` as the field a model reaches for instead
    /// of the item's own: a model that writes the brief once at the top of the call leaves every item
    /// bare, and reads the refusal as being about text it did write.
    fn missing_brief(&self) -> String {
        let parts = self.written_parts();
        if parts.is_empty() {
            return "the item has no brief: it writes none of `task`, `playbook`, `goal`, `target`, `change` or `acceptance`; the call's `context` is shared background, not any item's brief, so write the whole brief in this item's `task`, or name a `playbook` with a `goal` and an `acceptance`".to_owned();
        }
        format!(
            "the item writes `{}`, but a part fills a playbook's skeleton and the item names none; add `playbook: <name>` so that skeleton takes the parts, or write the whole brief in `task`",
            parts.join("`, `"),
        )
    }
}

/// The item fields that fill a named brief's skeleton, in the order `form` reads them: `goal`,
/// `target`, `change` and `acceptance`.
pub(super) const BRIEF_PARTS: [&str; 4] = ["goal", "target", "change", "acceptance"];

/// True for a playbook value that means "no playbook": `none` in any case. The empty value is
/// already absent (`non_empty`), so a seat row or default of `""` means the same.
pub(super) fn is_none_playbook(name: &str) -> bool {
    name.eq_ignore_ascii_case("none")
}


pub(super) fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

/// The model ids an item's review step runs, in order: its own list when it sets one, else the seat's
/// panel (`task.panel(seat)`). Blank ids are dropped.
pub(super) fn reviewers_of(item: &TaskItem, panel: &[String]) -> Vec<String> {
    let list = item.reviewers.as_deref().unwrap_or(panel);
    list.iter()
        .filter_map(|id| non_empty(Some(id)).map(str::to_owned))
        .collect()
}

/// The `@level` carried by the relayed entry whose bare id is `model`, if any.
pub(super) fn relayed_level(relayed: &[String], model: &str) -> Option<String> {
    relayed.iter().find_map(|entry| {
        let (id, level) = frank_settings::task_reviewers::split_reviewer(entry);
        (id == model).then_some(level).flatten()
    }).map(|level| level.name().to_owned())
}

/// The bare catalog ids of relayed reviewer entries (their `@level` stripped).
pub(super) fn relayed_ids(relayed: &[String]) -> Vec<String> {
    relayed.iter().map(|entry| frank_settings::task_reviewers::split_reviewer(entry).0.to_owned()).collect()
}

/// The next relayed panel member whose bare id no entry in `taken` matches, in relayed order:
/// a provider-qualified used id and its bare relayed id are one member (`models_match`). A member
/// `down` reports is passed over; when every unused member is down, none is returned.
pub(super) fn next_panel_member(
    relayed: &[String],
    taken: &[String],
    down: impl Fn(&str) -> bool,
) -> Option<String> {
    relayed_ids(relayed)
        .into_iter()
        .find(|id| !taken.iter().any(|used| models_match(used, id)) && !down(id))
}

/// Refuses the first reviewer id that is not a catalog row, with `SpawnHost::find_model`'s error text, as
/// `model_of` does for `model`. A list a preset filled names the preset in the refusal, as a
/// preset's `model` does.
pub(super) fn reviewers_refusal(
    reviewers: &[String],
    host: &dyn SpawnHost,
    preset: Option<&str>,
) -> std::result::Result<(), String> {
    reviewers.iter().try_for_each(|entry| {
        if let Some(error) = frank_settings::task_reviewers::model_level_error(entry) {
            return Err(error);
        }
        let (id, _) = frank_settings::task_reviewers::split_reviewer(entry);
        host.find_model(id).map(drop).map_err(|error| match preset {
            Some(name) => format!("preset \"{name}\": {error:#}"),
            None => format!("{error:#}"),
        })
    })
}

/// The `brief` half of the item schema: the two forms an item may write, `task` (the whole brief) or
/// `playbook` (the skeleton the item's `goal`, `target`, `change` and `acceptance` fill). Every item
/// writes one of them, so the wire schema marks them required here; a model that sees only `repo`
/// required fills only `repo` and leaves the brief out, which is the refusal `missing_brief` answers.
/// The names are the `TaskItem` field identifiers, as `frank_settings` names its keys with
/// `stringify!`, so the required list cannot drift from the deserializer. Kept out of `parameters()`:
/// inside that one `json!` literal it exceeds the macro's recursion limit.
fn brief_schema() -> Value {
    let whole = stringify!(task);
    let skeleton = stringify!(playbook);
    json!([{"required": [whole]}, {"required": [skeleton]}])
}

/// The tool's parameters. A call must carry at least one of `tasks`, `wait` and `amend`, because
/// the tool answers "task needs at least one item in tasks" without one, so the schema declares that
/// requirement too: a reply that collapses into reasoning streams `{}` as the whole argument object,
/// and an accepted `{}` reaches the tool as a call that carried no arguments at all. Validation
/// names the requirement instead, and a schema-driven decoder has no empty call to fall back to.
///
/// `lane` is the relayed panel of a lane caller, `None` for the root chat. A lane's schema leaves
/// out the item fields `lane_model_refusal` refuses for that panel, and does not close the item
/// object, so a call that sets one anyway reaches the refusal and its reason.
pub(super) fn parameters(lane: Option<&[String]>) -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": {
            "context": {
                "type": "string",
                "description": "Shared background; not a brief."
            },
            "wait": {
                "type": "array",
                "minItems": 1,
                "items": {"type": "string"},
                "description": "Child ids to block on; not with `tasks`."
            },
            "mode": {
                "type": "string",
                "enum": ["all", "any"],
                "description": "Needs wait. all (default) or any (first to finish)."
            },
            "dispatch": {
                "type": "string",
                "enum": ["batch", "stream"],
                "description": "batch (default) starts all; stream keeps `concurrency` running."
            },
            "concurrency": {
                "type": "integer",
                "description": "Stream window."
            },
            "amend": {
                "type": "object",
                "description": "Replace one brief section of a running child; no `tasks` or `wait`.",
                "properties": {
                    "id": {"type": "string"},
                    "section": {"type": "string", "description": "Heading, e.g. `# Target`."},
                    "text": {"type": "string", "description": "Body, no heading."}
                },
                "required": ["id", "section", "text"],
                "additionalProperties": false
            },
            "tasks": {
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "anyOf": brief_schema(),
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "CamelCase, max 32 chars"
                        },
                        "agent": {
                            "type": "string",
                            "description": "Seat; set on every item. `task` is root-only."
                        },
                        "task": {
                            "type": "string",
                            "description": "The whole brief, or extra text after a filled `playbook` skeleton."
                        },
                        "playbook": {
                            "type": "string",
                            "description": "Skeleton to fill, e.g. `bug-fix`."
                        },
                        "goal": {
                            "type": "string",
                            "description": "Skeleton: read first."
                        },
                        "target": {
                            "type": "string",
                            "description": "Skeleton: editable files."
                        },
                        "change": {
                            "type": "string",
                            "description": "Skeleton: the change or failure."
                        },
                        "acceptance": {
                            "type": "string",
                            "description": "Skeleton: a command per line."
                        },
                        "solutionSpace": {
                            "type": "string",
                            "description": "Scope the child may decide in."
                        },
                        "effort": {
                            "type": "string",
                            "enum": THINKING_LEVELS,
                            "description": "One-off reasoning level."
                        },
                        "model": {
                            "type": "string",
                            "description": "One-off model id."
                        },
                        "models": models_schema(),
                        "reviewers": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "Reviewer model ids; `[]` off."
                        },
                        "width": {
                            "type": "string",
                            "enum": WIDTH_NAMES,
                            "description": "Worker count; default med."
                        },
                        "machine": {
                            "type": "string",
                            "description": "`frank host status` name; commit inputs first; not with `cwd`."
                        },
                        "cwd": {
                            "type": "string",
                            "description": "Directory; not with `machine`."
                        },
                        "isolated": {
                            "type": "boolean",
                            "description": "Own worktree; writer default."
                        },
                        "shared": {
                            "type": "boolean",
                            "description": "Edit the parent's (or `repo`'s) checkout; only if required."
                        },
                        "budget": budget_schema(),
                        "preset": {
                            "type": "string",
                            "description": "`task.presets` name."
                        },
                        "profile": {
                            "type": "string",
                            "description": "Named setup; only if the user named one."
                        },
                        "deliverable": {
                            "type": "string",
                            "enum": DELIVERABLE_NAMES
                        },
                        "repo": {
                            "type": "string",
                            "description": "Absolute path."
                        }
                    },
                    "required": ["repo"],
                    "additionalProperties": false
                }
            }
        },
        "anyOf": [
            {"required": ["tasks"]},
            {"required": ["wait"]},
            {"required": ["amend"]}
        ],
        "additionalProperties": false
    });
    if let Some(relayed) = lane
        && let Some(items) = schema["properties"]["tasks"]["items"].as_object_mut()
    {
        items.remove("additionalProperties");
        if let Some(properties) = items.get_mut("properties").and_then(Value::as_object_mut) {
            for field in lane_refused_fields(relayed) {
                properties.remove(field);
            }
        }
    }
    schema
}

/// The directory a task item's child runs in: its `cwd` resolved against `chat_cwd` when it is
/// relative. With no `cwd`, the `repo` it names when that is an absolute path and a different git
/// repository from `chat_cwd`, shared or not; else `chat_cwd`, so a pot's worktree of its own
/// repository stays its own, and a shared item whose `repo` is its own repository edits the parent's
/// checkout. An item that names both `cwd` and `machine` is refused: a machine lane starts from its
/// checkout's HEAD. An item with no `machine` whose absolute `repo` is not a directory is refused.
pub(super) fn cwd_of(item: &TaskItem, chat_cwd: &Path) -> Result<PathBuf, String> {
    if item.machine.is_none()
        && let Some(repo) = repo_dir(item)
        && !repo.is_dir()
    {
        return Err(format!("repo {} does not exist on this machine", repo.display()));
    }
    let Some(text) = non_empty(item.cwd.as_deref()) else {
        let repo = non_empty(item.repo.as_deref())
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .filter(|path| !same_repository(path, chat_cwd));
        return Ok(repo.unwrap_or(chat_cwd).to_path_buf());
    };
    if item.machine.is_some() {
        return Err(
            "cwd and machine conflict: a machine lane starts from its HEAD, so name one or the other"
                .to_owned(),
        );
    }
    // Joined as the kernel reads it: links are followed before `..` is taken, so the child starts where
    // the safety gate places it. A path that does not exist yet keeps the lexical resolution.
    let expanded = expand_path(text).map_err(|error| format!("{error:#}"))?;
    match chat_cwd.join(expanded).canonicalize() {
        Ok(real) => Ok(real),
        Err(_) => resolve_to_cwd(text, chat_cwd).map_err(|error| format!("{error:#}")),
    }
}

/// The repository an item names: its `repo` when that is an absolute path, else `None`.
pub(super) fn repo_dir(item: &TaskItem) -> Option<&Path> {
    non_empty(item.repo.as_deref())
        .map(Path::new)
        .filter(|path| path.is_absolute())
}

/// The directory a review head is resolved in: the item's child `dir` when git answers there, else the
/// repository the item names (`repo`, an absolute path) when git answers there, else `dir`.
pub(super) fn head_dir<'a>(item: &'a TaskItem, dir: &'a Path) -> &'a Path {
    let repo = repo_dir(item);
    let answers = |path: &Path| brief_check::git(path, &["rev-parse", "--git-dir"]).is_some();
    match repo {
        Some(repo) if !answers(dir) && answers(repo) => repo,
        _ => dir,
    }
}

/// `dir`'s HEAD, abbreviated to 12, when it is not the commit `sha` names there; a `sha` git cannot
/// resolve in `dir` differs. `None` when they are one commit, or `dir` has no HEAD.
pub(super) fn head_other_than(dir: &Path, sha: &str) -> Option<String> {
    let commit = |name: &str| brief_check::git(dir, &["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")]);
    let head = commit("HEAD")?;
    (commit(sha).as_ref() != Some(&head)).then(|| String::from_utf8_lossy(&head).chars().take(12).collect())
}

/// Whether `a` and `b` are checkouts of one git repository: their git common dirs, read from the real
/// paths, are equal. A path that cannot be canonicalized, or that is in no repository, matches nothing.
pub(super) fn same_repository(a: &Path, b: &Path) -> bool {
    let common = |path: &Path| {
        let real = std::fs::canonicalize(path).ok()?;
        std::fs::canonicalize(git_common_dir(&real)?).ok()
    };
    matches!((common(a), common(b)), (Some(x), Some(y)) if x == y)
}

/// The first `# Target` path, of the item's `task` text or its `target` field, that a lane confined
/// to its run directory `dir` could not write, or `None`. Only an absolute or `~` path whose first
/// component exists is judged. It is writable under `dir` when the lane runs in `dir` itself (a
/// `shared` item), else as a path the lane maps into its own worktree: one git does not ignore in
/// `dir`'s checkout, in the named `repo`'s checkout when that is the same repository, or in the
/// repository's main checkout.
pub(super) fn unwritable_target(item: &TaskItem, dir: &Path) -> Option<String> {
    let text = format!(
        "{}\n# Target\n{}",
        item.task.as_deref().unwrap_or_default(),
        item.target.as_deref().unwrap_or_default(),
    );
    let dir = real_prefix(dir);
    let in_dir = (item.shared && !item.isolated) || toplevel(&dir).is_none();
    brief_check::target_paths_and_rooted(&text)
        .into_iter()
        .map(|target| target.path)
        .find(|written| {
            let Ok(path) = expand_tilde(written) else {
                return false;
            };
            // `/v1/messages` in prose is not a path: its first component is not on this disk.
            let rooted = path.has_root()
                && path
                    .components()
                    .take(2)
                    .collect::<PathBuf>()
                    .exists();
            if !rooted {
                return false;
            }
            let path = real_prefix(&path);
            !(in_dir && path.starts_with(&dir)) && !maps_into_worktree(&path, &dir, repo_dir(item))
        })
}

/// Whether `path` is a file of a checkout of `dir`'s repository that a lane's own worktree holds
/// too: see [`unwritable_target`].
fn maps_into_worktree(path: &Path, dir: &Path, repo: Option<&Path>) -> bool {
    // The checkout holding the path: a linked worktree or another repository nested under the main
    // checkout is its own.
    let Some(holder) = path.ancestors().find(|at| at.is_dir()).and_then(toplevel) else {
        return false;
    };
    let repo_checkout = || {
        repo.map(real_prefix)
            .filter(|repo| same_repository(repo, dir))
            .and_then(|repo| toplevel(&repo))
    };
    let main_checkout = || {
        git_common_dir(dir)
            .map(|common| real_prefix(&common))
            .filter(|common| common.ends_with(".git"))
            .and_then(|common| common.parent().map(Path::to_path_buf))
    };
    let mapped = [toplevel(dir), repo_checkout(), main_checkout()]
        .iter()
        .flatten()
        .any(|checkout| *checkout == holder);
    let Ok(relative) = path.strip_prefix(&holder) else {
        return false;
    };
    mapped
        && brief_check::git(&holder, &["check-ignore", "-q", "--", &relative.to_string_lossy()])
            .is_none()
}

/// The checkout root git names for `dir`, `None` when git does not answer there.
fn toplevel(dir: &Path) -> Option<PathBuf> {
    let out = brief_check::git(dir, &["rev-parse", "--show-toplevel"])?;
    Some(PathBuf::from(String::from_utf8_lossy(&out).trim_end()))
}

/// `path` with the symlinks of its longest existing ancestor resolved; the rest is kept as spelled.
fn real_prefix(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|at| Some(at.canonicalize().ok()?.join(path.strip_prefix(at).ok()?)))
        .unwrap_or_else(|| path.to_path_buf())
}

/// The seat a task item runs: its own `agent`, else the default.
pub(super) fn agent_of(item: &TaskItem) -> String {
    item.agent
        .clone()
        .unwrap_or_else(|| DEFAULT_AGENT.to_owned())
}

/// The names `effort` accepts: the thinking ladder, `off` through `max`.
const THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The names `width` accepts.
const WIDTH_NAMES: [&str; 3] = Width::NAMES;

/// The delegation width a task item asks for: `med` when it names none.
pub(super) fn width_of(item: &TaskItem) -> std::result::Result<Width, String> {
    let Some(text) = non_empty(item.width.as_deref()) else {
        return Ok(Width::default());
    };
    Width::parse(text).ok_or_else(|| {
        format!(
            "unknown width \"{text}\"; valid values: {}",
            Width::NAMES.join(", ")
        )
    })
}

/// The model a task item names, or `None` to leave the seat's model.
/// Blank is absent. A named value must be a catalog row. The error is `SpawnHost::find_model`'s,
/// so the refusal is the same text a lane chat raises for an unknown `--model`.
pub(super) fn model_of(
    item: &TaskItem,
    host: &dyn SpawnHost,
) -> std::result::Result<Option<String>, String> {
    let Some(id) = non_empty(item.model.as_deref()) else {
        return Ok(None);
    };
    if let Some(error) = frank_settings::task_reviewers::model_level_error(id) {
        return Err(error);
    }
    let (bare, level) = frank_settings::task_reviewers::split_model_level(id);
    let row = host.find_model(bare).map_err(|error| format!("{error:#}"))?;
    if let Some(level) = level
        && !frank_ai::catalog::supported_levels(&row).contains(&level)
    {
        return Err(format!(
            "{}/{} does not support thinking level `{}`",
            row.model.provider,
            row.model.id,
            level.name()
        ));
    }
    Ok(Some(bare.to_owned()))
}

/// The thinking level an item's `model` carries as `id@level`, when it carries one.
pub(super) fn model_level_of(item: &TaskItem) -> Option<ThinkingLevel> {
    let id = non_empty(item.model.as_deref())?;
    frank_settings::task_reviewers::split_model_level(id).1
}

/// The `wait` a `task` call makes, as the tool reads it: the child keys it names and its `mode`. `None`
/// for a call the tool does not run as a wait: one that does not parse, or that `TaskParams::call` reads
/// as anything else. The daemon reads a lane's open wait through this, so the two cannot disagree.
pub fn wait_of(args: &JsonObject) -> Option<(Vec<String>, Option<WaitMode>)> {
    // `args` are the model's own, so they take the loop's own steps before the tool reads them. The
    // `task` schema declares no `intent`, so `strip_intent` has no declared property to keep it for.
    let mut args = args.clone();
    strip_intent(&Value::Null, &mut args);
    normalize_arguments(&parameters(None), &mut args);
    match TaskParams::deserialize(Value::Object(args)).ok()?.call() {
        Call::Wait(keys, mode) => Some((keys, mode)),
        Call::Amend(_) | Call::MixedAmend | Call::Other => None,
    }
}

/// The thinking level a task item asks for, or `None` to leave the seat's own level.
pub(super) fn effort_of(item: &TaskItem) -> std::result::Result<Option<ThinkingLevel>, String> {
    let Some(name) = item.effort.as_deref() else {
        return Ok(None);
    };
    ThinkingLevel::from_name(name).map(Some).ok_or_else(|| {
        format!(
            "unknown effort \"{name}\"; valid values: {}",
            THINKING_LEVELS.join(", ")
        )
    })
}


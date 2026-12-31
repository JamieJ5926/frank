//! A seat's tool names as Frank's tools, and the spawn policy a parent checks before it starts a
//! child.

use frank_loader::brief::{Width, WidthCounts, WidthLaunch};
use frank_loader::seed::INIT_HINT;
use frank_loader::{Seat, Seats};
use frank_tool_api::dispatch::Catalog;
use frank_types::{Delegation, ToolName};

use super::NAME;

/// Whether `seat` is one of the `tools.readerRoles`: its child gets the read-only tools and no
/// extension or MCP grants, because a grant such as `eval` can write whatever the seat lists.
pub fn is_reader(seat: &Seat, reader_roles: &[String]) -> bool {
    frank_tool_trait::reader_role::is_reader_role(Some(&seat.name), reader_roles)
}

/// The level `seat` delegates at: its own `delegation` frontmatter, else `default` from the
/// `prompt.delegation` setting.
pub fn seat_delegation(seat: &Seat, default: Delegation) -> Delegation {
    seat.delegation.unwrap_or(default)
}

/// The level a child runs at: its own level, capped at the level of the run that spawns it.
pub fn capped_delegation(own: Delegation, cap: Option<Delegation>) -> Delegation {
    match cap {
        Some(cap) if cap.rank() < own.rank() => cap,
        _ => own,
    }
}

/// The lowest level a parent needs to spawn `seat`: the seat's `spawnClass` frontmatter when it
/// sets one, else `swarm` for a reader seat and `delegate` for every other seat.
pub fn min_level_for(seat: &Seat, reader_roles: &[String]) -> Delegation {
    match seat.spawn_class {
        Some(class) => class,
        None if is_reader(seat, reader_roles) => Delegation::Swarm,
        None => Delegation::Delegate,
    }
}

/// The tool names a child gets: its seat's own list, else the caller's defaults. A reader seat
/// gets the read-only set whatever its file lists, so a seat name in `tools.readerRoles` cannot
/// write; `yield` stays, because a reader that declares an `output` schema still ends its turn
/// with one. The seat's `deny` list removes its names from the result, since deny beats allow. A
/// child at `max_depth` gets no `task`, which is what bounds recursion, and neither does a seat
/// whose `spawns` permits no seat, since every spawn it tried would be refused. A seat that
/// delegates at `off` (its own `delegation` frontmatter, else `default_delegation`) keeps the
/// `task` tool with an empty roster, so its call is refused with the level named instead of the
/// tool vanishing under it.
pub fn child_tool_names(
    catalog: Catalog,
    seat: &Seat,
    defaults: &[ToolName],
    reader_roles: &[String],
    depth: u16,
    max_depth: u16,
) -> Vec<ToolName> {
    let own;
    let names: &[ToolName] = match seat.tools.as_deref() {
        Some(list) => {
            own = seat_tools(catalog, list).0;
            &own
        }
        None => defaults,
    };
    let denied = seat
        .spec
        .tools_deny
        .as_deref()
        .map(|list| seat_tools(catalog, list).0)
        .unwrap_or_default();
    let mut names: Vec<ToolName> = names
        .iter()
        .copied()
        .filter(|name| !(*name == NAME && (depth >= max_depth || spawns_none(seat))))
        .filter(|name| !denied.contains(name))
        .collect();
    if is_reader(seat, reader_roles) {
        names.retain(|name| {
            frank_tools::is_read_only(*name) || *name == crate::tools::yield_tool::NAME
        });
    }
    names
}

fn spawns_none(seat: &Seat) -> bool {
    matches!(&seat.spawns, Some(frank_loader::Spawns::Only(names)) if names.is_empty())
}

/// The delegation width a child's brief states, or None when the seat's own tools grant no `task`,
/// so it can never fan out. `depth` is the parent's depth, so `depth + 1` is the child's: a child at
/// `max_depth` loses `task` and gets `small` whatever the item asked for.
/// The inputs `width_launch` reads: the seat's tool catalog and its tool defaults, the reader
/// roles, the parent's depth and the depth limit, the width the item asked for, and the counts.
pub struct WidthLaunchInputs<'a> {
    pub catalog: Catalog,
    pub seat: &'a Seat,
    pub defaults: &'a [ToolName],
    pub reader_roles: &'a [String],
    pub depth: u16,
    pub max_depth: u16,
    pub asked: Width,
    pub counts: WidthCounts,
    /// The seats loaded for this run, so the line drops a seat it names that is switched off.
    pub loaded: &'a Seats,
    /// The `enabledAgents` list of this run.
    pub enabled: &'a [String],
    /// Whether the factory is on, so its `Factory` seats are offered.
    pub factory: bool,
}

pub fn width_launch(inputs: WidthLaunchInputs<'_>) -> Option<WidthLaunch> {
    let WidthLaunchInputs {
        catalog,
        seat,
        defaults,
        reader_roles,
        depth,
        max_depth,
        asked,
        counts,
        loaded,
        enabled,
        factory,
    } = inputs;
    if !child_tool_names(catalog, seat, defaults, reader_roles, 0, u16::MAX).contains(&NAME) {
        return None;
    }
    let width = if depth + 1 >= max_depth {
        Width::Small
    } else {
        asked
    };
    // The line names only seats the child's own spawns permits, and of those only the ones the run
    // offers; an absent key (parsed as `All` when the seat's tools include `task`) or `*` permits any seat.
    let seats = match &seat.spawns {
        Some(frank_loader::Spawns::Only(names)) => {
            let offered: Vec<String> = names
                .iter()
                .filter(|name| {
                    loaded
                        .seats
                        .iter()
                        .find(|loaded| loaded.name == **name)
                        .is_none_or(|loaded| loaded.offered(enabled, factory))
                })
                .cloned()
                .collect();
            // Every seat it names is switched off: the line would hand work to no one, so it drops.
            if offered.is_empty() {
                return None;
            }
            Some(offered)
        }
        _ => None,
    };
    Some(WidthLaunch {
        width,
        counts,
        seats,
    })
}

/// Whether a child's brief names the panel of seat `panel_seat` (`task.panels.<seat>`): `child` may
/// spawn `panel_seat` by its own `spawns` list, at the delegation the child runs at. A seat missing
/// from `seats` gets no line.
pub fn reviewers_line_applies(
    child: &Seat,
    seats: &[Seat],
    panel_seat: &str,
    level: Delegation,
    reader_roles: &[String],
    enabled: &[String],
    factory: bool,
) -> bool {
    seats
        .iter()
        .find(|seat| seat.name == panel_seat)
        .is_some_and(|panel| {
            check_spawn(
                child.spawns.as_ref(),
                &child.name,
                level,
                panel,
                reader_roles,
                panel_seat,
                enabled,
                factory,
            )
            .is_ok()
        })
}

/// Refuses a spawn the spawning seat's `spawns` list forbids. `spawner` is that seat's name, so
/// the refusal says which seat refused and what it allows. The panel sentence is added only when
/// `seat` is the review seat, because the Frank unit that briefed the spawner spawns the panel.
/// A seat the spawner's own `spawns` list names starts even when it is switched off, since the role
/// that lists it asked for it; a type the list does not name, or a spawner with no list (the root
/// chat), still gets the switched-off refusal.
#[allow(clippy::too_many_arguments)]
pub(super) fn check_spawn(
    policy: Option<&frank_loader::Spawns>,
    spawner: &str,
    level: Delegation,
    seat: &Seat,
    reader_roles: &[String],
    review_seat: &str,
    enabled: &[String],
    factory: bool,
) -> std::result::Result<(), String> {
    let listed = matches!(
        policy,
        Some(frank_loader::Spawns::Only(names)) if names.contains(&seat.name)
    );
    if !listed && !seat.offered(enabled, factory) {
        return Err(format!(
            "Agent type \"{0}\" is switched off. To switch it on, run `frank role on {0}`, then start it again.",
            seat.name
        ));
    }
    let class = min_level_for(seat, reader_roles);
    if class.rank() > level.rank() {
        return Err(format!(
            "Cannot spawn '{}'. Its seat needs delegation {}, and this agent runs at delegation {}.",
            seat.name,
            class.name(),
            level.name()
        ));
    }
    if let Some(frank_loader::Spawns::Only(names)) = policy
        && !names.contains(&seat.name)
    {
        let allowed = if names.is_empty() {
            "none (spawns disabled for this agent)".to_owned()
        } else {
            names.join(",")
        };
        let panel = if seat.name == review_seat {
            format!(" A panel is spawned by the unit that briefed '{spawner}', not by '{spawner}'.")
        } else {
            String::new()
        };
        return Err(format!(
            "Cannot spawn '{}'. Spawning seat '{spawner}' allows: {allowed}.{panel}",
            seat.name
        ));
    }
    Ok(())
}

/// Tool names Frank maps to a built-in tool. `glob` is not here: `tools::lookup` resolves it through
/// `tools::alias`, the one table both lists and model calls use. `search` is the reference implementation's legacy alias of
/// `grep` (builtin-names.ts:40). `shell_run` is old Frank's name for the shell tool, so a seat
/// written against old Frank keeps working (frank_shell/src/tool.rs, earlier Frank b134a9536).
const TOOL_ALIASES: [(&str, ToolName); 2] = [
    ("search", frank_tool_api::names::GREP),
    ("shell_run", frank_tool_api::names::BASH),
];

/// A seat's tool names mapped onto the run's tool table (`catalog`, every tool the run builds, not
/// only the base tools), plus the listed names no tool or alias names, each reported once. Names are
/// lowercased for lookup, as the reference implementation's `normalizeToolName` does
/// (builtin-names.ts:47-49).
pub fn seat_tools(catalog: Catalog, names: &[String]) -> (Vec<ToolName>, Vec<String>) {
    let mut tools: Vec<ToolName> = Vec::new();
    let mut unavailable: Vec<String> = Vec::new();
    for name in names {
        let lower = name.to_lowercase();
        let alias = TOOL_ALIASES
            .iter()
            .find(|(alias, _)| *alias == lower.as_str())
            .map(|(_, tool)| *tool);
        match (catalog.lookup)(&lower).or(alias) {
            Some(tool) => {
                if !tools.contains(&tool) {
                    tools.push(tool);
                }
            }
            None if !unavailable.iter().any(|kept| kept.to_lowercase() == lower) => {
                unavailable.push(name.clone());
            }
            None => {}
        }
    }
    (tools, unavailable)
}

/// The refusal for a name no seat answers to. `spawnable` is the list the caller may spawn
/// (`Subagents::spawnable_seats`), so the refusal never lists a seat the spawn check refuses.
pub(super) fn unknown_agent_message(requested: &str, seats: &Seats, spawnable: &[&Seat]) -> String {
    let mut names: Vec<&str> = spawnable.iter().map(|seat| seat.name.as_str()).collect();
    names.sort_unstable();
    let available = if names.is_empty() {
        "none".to_owned()
    } else {
        names
            .iter()
            .map(|name| format!("\"{name}\""))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let refusal = format!(
        "Unknown agent: \"{requested}\". Available agents: {available}. {INIT_HINT}."
    );
    match seats.skip_reason(requested) {
        Some(reason) => format!("{refusal} {reason}"),
        None => refusal,
    }
}


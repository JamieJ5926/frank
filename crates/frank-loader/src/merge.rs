//! The one per-field merge rule for role layers.
//!
//! Every layer folds through [`merge`]: a role's TOML files onto its `agent.md` defaults, and
//! later a profile or a launch template onto the role. The child layer wins a scalar it sets,
//! lists union parent-first, `width_floor` takes the max, and a hook binding for an event
//! replaces the parent's binding for that event.
//!
//! A role's `extends` base folds through the same rule, the base as parent and the child as child
//! (see [`crate::folder::fold_extends`]). Scalars the child sets replace the base's; lists and
//! prompt fragments union or append, parent first; hooks merge per event. The one exception is a
//! child's own `agent.md` prompt, which replaces the base's prompt instead of joining it.

use crate::role::{HookBind, RoleSpec, RoleTier};
use crate::skills::entry_name;

/// Fold a parent layer with a child layer. The child layer wins per the per-field rules: scalar
/// fields are child-wins-when-set, lists union or append, `width_floor` takes the max.
pub fn merge(parent: &RoleSpec, child: &RoleSpec) -> RoleSpec {
    RoleSpec {
        model: child.model.clone().or_else(|| parent.model.clone()),
        reasoning: child.reasoning.clone().or_else(|| parent.reasoning.clone()),
        fallback_chain: child
            .fallback_chain
            .clone()
            .or_else(|| parent.fallback_chain.clone()),
        tools_allow: union_lists(&parent.tools_allow, &child.tools_allow),
        tools_deny: union_lists(&parent.tools_deny, &child.tools_deny),
        hooks: merge_hooks(&parent.hooks, &child.hooks),
        context: child.context.clone().or_else(|| parent.context.clone()),
        context_sections: child
            .context_sections
            .clone()
            .or_else(|| parent.context_sections.clone()),
        rules: child.rules.clone().or_else(|| parent.rules.clone()),
        always_rules: child.always_rules.or(parent.always_rules),
        prompt_docs: child
            .prompt_docs
            .clone()
            .or_else(|| parent.prompt_docs.clone()),
        prompt_fragments: parent
            .prompt_fragments
            .iter()
            .chain(child.prompt_fragments.iter())
            .cloned()
            .collect(),
        playbook: child.playbook.clone().or_else(|| parent.playbook.clone()),
        model_defaults: child
            .model_defaults
            .clone()
            .or_else(|| parent.model_defaults.clone()),
        skills_autoload: union_skill_lists(&parent.skills_autoload, &child.skills_autoload),
        skills_catalog: union_skill_lists(&parent.skills_catalog, &child.skills_catalog),
        width_floor: match (parent.width_floor, child.width_floor) {
            (Some(p), Some(c)) => Some(p.max(c)),
            (Some(p), None) => Some(p),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        },
        sandbox_mode: child
            .sandbox_mode
            .clone()
            .or_else(|| parent.sandbox_mode.clone()),
        permission_mode: child
            .permission_mode
            .clone()
            .or_else(|| parent.permission_mode.clone()),
        approval: child.approval.clone().or_else(|| parent.approval.clone()),
        max_tool_calls: child.max_tool_calls.or(parent.max_tool_calls),
        wall_secs: child.wall_secs.or(parent.wall_secs),
        requests: child.requests.or(parent.requests),
        theme: child.theme.clone().or_else(|| parent.theme.clone()),
        tier: match (parent.tier, child.tier) {
            (Some(RoleTier::Worker), Some(RoleTier::Judgment)) => Some(RoleTier::Worker),
            (_, Some(c)) => Some(c),
            (Some(p), None) => Some(p),
            (None, None) => None,
        },
        kernel: child.kernel.or(parent.kernel),
        deliverable: child
            .deliverable
            .clone()
            .or_else(|| parent.deliverable.clone()),
    }
}

/// Union two optional lists, order-stable: parent items first, then child-only items. `None` plus
/// `None` stays `None` (unset).
fn union_lists(parent: &Option<Vec<String>>, child: &Option<Vec<String>>) -> Option<Vec<String>> {
    match (parent, child) {
        (None, None) => None,
        (Some(p), None) => Some(p.clone()),
        (None, Some(c)) => Some(c.clone()),
        (Some(p), Some(c)) => {
            let mut out = p.clone();
            for item in c {
                if !out.iter().any(|entry| entry == item) {
                    out.push(item.clone());
                }
            }
            Some(out)
        }
    }
}

/// Union two skill lists by skill name, so `x` and `x?` are one entry, kept where the name first
/// appears. It is the plain `x` if either spelling is plain: a required skill still warns when
/// missing. A name repeated within one list is one entry too.
fn union_skill_lists(
    parent: &Option<Vec<String>>,
    child: &Option<Vec<String>>,
) -> Option<Vec<String>> {
    if parent.is_none() && child.is_none() {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    for item in parent.iter().chain(child).flatten() {
        match out.iter_mut().find(|entry| entry_name(entry) == entry_name(item)) {
            Some(entry) if !item.ends_with('?') => entry.clone_from(item),
            Some(_) => {}
            None => out.push(item.clone()),
        }
    }
    Some(out)
}

/// Merge hook bindings per event key: the child's bindings for an event replace every parent
/// binding for that event. Parent bindings for events the child does not bind keep their order,
/// then the child's bindings follow in child order.
fn merge_hooks(
    parent: &Option<Vec<HookBind>>,
    child: &Option<Vec<HookBind>>,
) -> Option<Vec<HookBind>> {
    match (parent, child) {
        (None, None) => None,
        (Some(p), None) => Some(p.clone()),
        (None, Some(c)) => Some(c.clone()),
        (Some(p), Some(c)) => {
            let mut out: Vec<HookBind> = p
                .iter()
                .filter(|hook| !c.iter().any(|binding| binding.event == hook.event))
                .cloned()
                .collect();
            out.extend(c.iter().cloned());
            Some(out)
        }
    }
}


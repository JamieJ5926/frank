use super::*;

/// The `plan` line: the prorated plan fee over the window the report covers, when a plan covers it.
/// A report whose window no plan covers prints no plan line at all.
pub(super) fn plan_line(
    plans: &[plans::Plan],
    filter: &Filter,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<String>> {
    let (from, to) = report_window(filter, plans, now)?;
    // A plan that names a model covers that model's calls only, so a report scoped to another
    // model does not pay its fee.
    let scoped: Vec<plans::Plan> = plans
        .iter()
        .filter(|plan| match (&plan.model, &filter.model) {
            (Some(covered), Some(wanted)) => covered == wanted,
            _ => true,
        })
        .cloned()
        .collect();
    Ok(plans::plan_cost(&scoped, None, &from, &to).map(|nano| {
        format!(
            "plan: {} over [{from}, {to}) ({} plan(s))",
            Cost(nano),
            scoped.len()
        )
    }))
}

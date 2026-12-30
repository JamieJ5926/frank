use super::*;

/// The refusal a client gives, before it sends a `spawn_lane` with a `goal`, when the daemon's
/// hello does not name [`LANE_BRIEF`]. None when it does. Both builds are named by their minor,
/// because the hello carries no build id.
pub fn lane_brief_refusal(daemon_minor: u32, daemon: &Capabilities) -> Option<String> {
    (!daemon.has(LANE_BRIEF)).then(|| {
        format!(
            "this daemon speaks protocol {PROTOCOL_VERSION} minor {daemon_minor}, which cannot render a lane brief; this client speaks minor {PROTOCOL_MINOR} and sends the goal for the daemon to render. Restart the daemon with this build"
        )
    })
}

/// The refusal a client gives, before it sends [`Op::LaneRevive`], when the daemon's hello does not
/// name [`LANE_REVIVE`]. None when it does.
pub fn lane_revive_refusal(daemon_minor: u32, daemon: &Capabilities) -> Option<String> {
    (!daemon.has(LANE_REVIVE)).then(|| {
        format!(
            "this daemon speaks protocol {PROTOCOL_VERSION} minor {daemon_minor}, which cannot revive lanes in place; this client speaks minor {PROTOCOL_MINOR}. Restart the daemon with this build"
        )
    })
}

/// The refusal a client gives, before it sends [`Op::LaneModel`](crate::commands::entries::Op::LaneModel), when
/// the daemon's hello does not name [`LANE_MODEL`]. None when it does.
pub fn lane_model_refusal(daemon_minor: u32, daemon: &Capabilities) -> Option<String> {
    (!daemon.has(LANE_MODEL)).then(|| {
        format!(
            "this daemon speaks protocol {PROTOCOL_VERSION} minor {daemon_minor}, which cannot switch a lane's model; this client speaks minor {PROTOCOL_MINOR}. Restart the daemon with this build"
        )
    })
}

/// The refusal a client gives, before it sends [`Op::LaneForget`](crate::commands::entries::Op::LaneForget), when
/// the daemon's hello does not name [`LANE_FORGET`]. None when it does.
pub fn lane_forget_refusal(daemon_minor: u32, daemon: &Capabilities) -> Option<String> {
    (!daemon.has(LANE_FORGET)).then(|| {
        format!(
            "this daemon speaks protocol {PROTOCOL_VERSION} minor {daemon_minor}, which cannot forget a lane; this client speaks minor {PROTOCOL_MINOR}. Restart the daemon with this build"
        )
    })
}

/// The refusal a client gives, before it sends [`Op::LaneServices`](crate::commands::entries::Op::LaneServices), when
/// the daemon's hello does not name [`LANE_SERVICES`]. None when it does.
pub fn lane_services_refusal(daemon_minor: u32, daemon: &Capabilities) -> Option<String> {
    (!daemon.has(LANE_SERVICES)).then(|| {
        format!(
            "this daemon speaks protocol {PROTOCOL_VERSION} minor {daemon_minor}, which cannot list persist services; this client speaks minor {PROTOCOL_MINOR}. Restart the daemon with this build"
        )
    })
}

/// The refusal a client gives, before it sends [`Op::LaneMove`](crate::commands::entries::Op::LaneMove), when
/// the daemon's hello does not name [`LANE_MOVE`]. None when it does.
pub fn lane_move_refusal(daemon_minor: u32, daemon: &Capabilities) -> Option<String> {
    (!daemon.has(LANE_MOVE)).then(|| {
        format!(
            "this daemon speaks protocol {PROTOCOL_VERSION} minor {daemon_minor}, which cannot move a lane; this client speaks minor {PROTOCOL_MINOR}. Restart the daemon with this build"
        )
    })
}

/// The refusal a client gives, before it sends [`Op::LaneBudget`](crate::commands::entries::Op::LaneBudget), when
/// the daemon's hello does not name [`LANE_BUDGET`]. None when it does.
pub fn lane_budget_refusal(daemon_minor: u32, daemon: &Capabilities) -> Option<String> {
    (!daemon.has(LANE_BUDGET)).then(|| {
        format!(
            "this daemon speaks protocol {PROTOCOL_VERSION} minor {daemon_minor}, which cannot set a lane's budget; this client speaks minor {PROTOCOL_MINOR}. Restart the daemon with this build"
        )
    })
}

/// The refusal a client gives, before it sends [`Op::LaneLand`](crate::commands::entries::Op::LaneLand),
/// when the daemon's hello does not name [`CAP_LANE_LAND`]. None when it does.
pub fn lane_land_refusal(daemon_minor: u32, daemon: &Capabilities) -> Option<String> {
    (!daemon.has(CAP_LANE_LAND)).then(|| {
        format!(
            "this daemon speaks protocol {PROTOCOL_VERSION} minor {daemon_minor}, which cannot land lanes over the wire; this client speaks minor {PROTOCOL_MINOR}. Restart the daemon with this build"
        )
    })
}

/// The refusal a client gives, before it sends any op with a held root, when the daemon's hello does not
/// name [`CAP_ADAPTER_SCOPE`]. The root's policy would be silently skipped there. None when it does.
pub fn adapter_scope_refusal(daemon_minor: u32, daemon: &Capabilities) -> Option<String> {
    (!daemon.has(CAP_ADAPTER_SCOPE)).then(|| {
        format!(
            "this daemon speaks protocol {PROTOCOL_VERSION} minor {daemon_minor}, which cannot apply a foreign root's scope (adapter_scope); this client speaks minor {PROTOCOL_MINOR} and holds a root. Restart the daemon with this build"
        )
    })
}

/// The refusal a client gives, before it filters lane rows by project, when the daemon's hello does
/// not name [`LANE_PROJECT`]. None when it does.
pub fn lane_project_refusal(daemon_minor: u32, daemon: &Capabilities) -> Option<String> {
    (!daemon.has(LANE_PROJECT)).then(|| {
        format!(
            "this daemon speaks protocol {PROTOCOL_VERSION} minor {daemon_minor}, which cannot tell lanes apart by project; this client speaks minor {PROTOCOL_MINOR}. Restart the daemon with this build"
        )
    })
}

/// The refusal a client gives, before it sends [`Op::Agents`], when the daemon's hello does not
/// name [`HUB_AGENTS`]. None when it does.
pub fn hub_agents_refusal(daemon_minor: u32, daemon: &Capabilities) -> Option<String> {
    (!daemon.has(HUB_AGENTS)).then(|| {
        format!(
            "this daemon speaks protocol {PROTOCOL_VERSION} minor {daemon_minor}, which cannot list hub agents; this client speaks minor {PROTOCOL_MINOR}. Restart the daemon with this build"
        )
    })
}

/// The refusal a client gives, before it sends [`Op::Refresh`], when the daemon's hello does not
/// name [`REFRESH`]. None when it does.
pub fn refresh_refusal(daemon_minor: u32, daemon: &Capabilities) -> Option<String> {
    (!daemon.has(REFRESH)).then(|| {
        format!(
            "this daemon speaks protocol {PROTOCOL_VERSION} minor {daemon_minor}, which cannot refresh attached chats; this client speaks minor {PROTOCOL_MINOR}. Restart the daemon with this build"
        )
    })
}

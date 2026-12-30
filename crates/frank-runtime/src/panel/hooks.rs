use frank_panel_wire::HookInfo;

/// The hooks the connected extensions declare, from the process tally. Absent when none is
/// declared, so a chat with no extension hook carries no `hooks` key.
pub(super) fn hooks_section() -> Option<Vec<HookInfo>> {
    let rows = frank_extensions::hooks::Tally::shared().rows();
    (!rows.is_empty()).then_some(rows)
}

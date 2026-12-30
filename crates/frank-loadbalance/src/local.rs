pub fn gate_capacity(slots: u32) -> u32 {
    slots
}

pub fn accepts_gate(held: u32, capacity: u32) -> bool {
    held < capacity
}

pub fn first_available<T>(
    rows: &[T],
    mut occupancy: impl FnMut(&T) -> Option<(u32, u32)>,
) -> Option<&T> {
    rows.iter().find(
        |row| matches!(occupancy(row), Some((held, capacity)) if accepts_gate(held, capacity)),
    )
}

/// The live local build-slot claims in the slot directory the `gate.slotDir` setting names, as
/// [`crate::memory::builds_on`] counts them for this machine: a remote-routed claim or a dead
/// claim is not counted. The count is every such claim, so it can exceed the slots a `devices`
/// row names.
pub fn gate_occupancy(slot_dir: &std::path::Path) -> u32 {
    crate::memory::builds_on(slot_dir, None)
}

/// 1-minute load average. None when the probe fails.
pub fn load_average() -> Option<f64> {
    let mut loads = [0f64; 3];
    let n = unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) };
    if n >= 1 { Some(loads[0]) } else { None }
}

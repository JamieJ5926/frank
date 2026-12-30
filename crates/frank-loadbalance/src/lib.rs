//! One owner of machine capacity and placement facts: the machine shape and the local slot, occupancy and load reads.

pub mod shape;
pub mod local;
pub mod probe;
pub mod memory;
/// Per-machine pause and claim state.
pub mod state;
/// The placement decision: the route machine of a routable command, or with figures the pure
/// port of build-slot.sh's placement and `placement_line`.
pub mod place;
/// Pure disk decision: reserve sum, reclaim hysteresis and seconds until the floor.
pub mod disk;
/// The build-slot directory's live slots, tickets and memory waiters, and the local pool size.
pub mod slots;
/// The newest placement of each machine in the build-slot wait log.
pub mod placements;
pub mod rank;
pub mod verbs;

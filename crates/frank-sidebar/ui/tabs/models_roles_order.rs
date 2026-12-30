//! The group a Models roles table row is drawn under: Frank seats or the rest.

/// A Frank seat is a role whose name starts with `frank-`.
pub(super) fn is_frank_seat(name: &str) -> bool {
    name.starts_with("frank-")
}

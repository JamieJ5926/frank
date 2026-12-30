/// The name after `current` in `names`, or before it when `back`, wrapping. A `current` that is not
/// in `names` starts at the first.
pub(super) fn cycle<'a>(names: &[&'a str], current: &str, back: bool) -> &'a str {
    match names.iter().position(|name| *name == current) {
        None => names[0],
        Some(at) if back => names[(at + names.len() - 1) % names.len()],
        Some(at) => names[(at + 1) % names.len()],
    }
}

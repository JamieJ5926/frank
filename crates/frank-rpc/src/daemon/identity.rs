/// Whether two build shas name one build. A `-dirty` suffix is ignored, and one sha may be a prefix
/// of the other, as the origin check compares.
pub fn same_build(a: &str, b: &str) -> bool {
    let a = a.strip_suffix("-dirty").unwrap_or(a);
    let b = b.strip_suffix("-dirty").unwrap_or(b);
    !a.is_empty() && !b.is_empty() && (a.starts_with(b) || b.starts_with(a))
}

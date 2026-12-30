//! Which seats are readers: a child whose seat name resolves to a reader role gets the read-only
//! tool set, whatever its seat file lists.
//!
//! The list is the settings key `tools.readerRoles`, with the built-in names as its default, so a
//! project can add its own seat names without a code change.

/// Reduce a recorded lane role to its canonical bare name. The seat-role map stores
/// `frank-<name>` keys (`frank-explorer`, `frank-reviewer-fast`) and a native brief names its
/// seat `<name>-native`; the role table is keyed by the bare name. A role carrying neither
/// affix, including a URI-prefixed one, is returned unchanged.
pub fn canonical_role(role: &str) -> &str {
    let role = role.strip_prefix("frank-").unwrap_or(role);
    role.strip_suffix("-native").unwrap_or(role)
}

/// Whether a lane on seat `seat_name` can write only inside its run directory. The `implementer`
/// seat has a plain `write` tool and no `write(glob)` scope (`has_write_scope` is false), so a lane
/// on it is scoped to its own lane checkout: a brief's `# Target` that names fewer files than the
/// fix needs must not block the writer ("write scope excludes ...") on its own worktree. The write
/// gate applies the scope; the `task` launch refuses a `# Target` outside it.
pub fn writes_only_run_dir(seat_name: &str, has_write_scope: bool) -> bool {
    // `stringify!` keeps the seat name tied to the identifier that defines it.
    !has_write_scope && seat_name == stringify!(implementer)
}

/// Whether a recorded lane role resolves to reader scope.
pub fn is_reader_role(role: Option<&str>, reader_roles: &[String]) -> bool {
    role.is_some_and(|role| {
        let canonical = canonical_role(role);
        reader_roles.iter().any(|reader| reader == canonical)
    })
}

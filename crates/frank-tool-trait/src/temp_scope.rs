//! The temp-folder scratch allowance shared by the shell's redirect/tee exception and the seat write scope.

/// The shared temp folders: `/tmp` and `/private/tmp`, its macOS name.
pub const TEMP_ROOTS: [&str; 2] = ["/tmp", "/private/tmp"];

/// The first name under a temp root a write may not take: the daemon's lock and slot files.
pub const RESERVED_TEMP_NAMES: [&str; 3] = [
    "frank-land",
    "frank-build-slots",
    "frank-daemon-machine.guard",
];

/// Whether `path` is an absolute path under a temp root whose first name is not reserved, with no
/// `.`, `..` or empty segment.
pub fn in_temp(path: &str) -> bool {
    if !std::path::Path::new(path).is_absolute()
        || path
            .split('/')
            .skip(1)
            .any(|name| name.is_empty() || name == "." || name == "..")
    {
        return false;
    }
    TEMP_ROOTS.iter().any(|base| {
        let Some(rest) = path
            .strip_prefix(*base)
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return false;
        };
        let first = rest.split('/').next().unwrap_or(rest);
        !rest.is_empty() && !RESERVED_TEMP_NAMES.contains(&first)
    })
}

/// Whether a scratch write is allowed by the temp-folder exception: both the path as spelled and
/// `physical`, its symlink-resolved place, must be under the temp roots. A link inside `/tmp` that
/// leads out to a refused folder fails the physical check.
pub fn in_temp_scratch(spelled: &str, physical: &str) -> bool {
    in_temp(spelled) && in_temp(physical)
}

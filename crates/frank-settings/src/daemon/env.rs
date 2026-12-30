/// The names in `vars` that an entry matches: an exact name, a name starting with the part before a
/// trailing `*`, or a name ending with the part after a leading `*`. Names are compared as their raw
/// bytes, so a name that is not valid Unicode still matches its prefix or suffix.
pub fn env_names_to_clear(
    entries: &[String],
    vars: impl Iterator<Item = std::ffi::OsString>,
) -> Vec<std::ffi::OsString> {
    vars.filter(|name| {
        let bytes = name.as_encoded_bytes();
        entries.iter().any(|entry| {
            if let Some(prefix) = entry.strip_suffix('*') {
                bytes.starts_with(prefix.as_bytes())
            } else if let Some(suffix) = entry.strip_prefix('*') {
                bytes.ends_with(suffix.as_bytes())
            } else {
                bytes == entry.as_bytes()
            }
        })
    })
    .collect()
}

/// The `daemon.mallocEnv` entries as name and value pairs. The daemon and the chat client both
/// start their process with these, so both parse them here.
pub fn parse_malloc_env(entries: &[String]) -> Result<Vec<(String, String)>, String> {
    entries
        .iter()
        .map(|entry| {
            entry
                .split_once('=')
                .filter(|(name, _)| !name.is_empty())
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .ok_or_else(|| format!("daemon.mallocEnv or daemon.printMallocEnv entry {entry:?} is not NAME=VALUE"))
        })
        .collect()
}

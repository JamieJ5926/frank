use std::path::PathBuf;

/// The argv flags the `frank-print` sibling implements for a print turn. `main` execs the sibling only when every argv token is one of these or follows one.
pub const PRINT_SIBLING_FLAGS: &[&str] = &["-p", "--print", "--mode", "--model", "--provider", "--session", "--no-session", "-V", "--version", "--list-models"];

/// Whether some argument could set `--print` (`-p`, `-xp`, `--print=x`) or `--mode`, which every handover to the sibling needs. Read from the raw argv so that no other line builds the clap tree for it.
pub fn argv_may_select_print() -> bool {
    std::env::args_os().skip(1).any(|arg| {
        let bytes = arg.as_encoded_bytes();
        (bytes.starts_with(b"-") && bytes.contains(&b'p')) || bytes.starts_with(b"--mode")
    })
}

/// The `frank-print` sibling beside this binary, when it is built.
pub fn print_sibling_path() -> Option<PathBuf> {
    let sibling = std::env::current_exe().ok()?.parent()?.join("frank-print");
    sibling.exists().then_some(sibling)
}

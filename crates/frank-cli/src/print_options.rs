//! The print options of a run, decided for `frank -p` and `frank-print` alike. `frank-print`
//! compiles this file as its own module, so that it links no part of the `frank-cli` library: use
//! only crates both already link.

use frank_runtime::overrides::RunOverrides;

/// Sets on `base` the provider, the profile and the two print flags.
///
/// `message` is `-p` or a bare message, `resumes` a run that continues or names a session, and
/// `piped_stdin` a prompt read from stdin. `print` is print isolation and holds for any of
/// `message` or `piped_stdin`, resumed or not, so a print run never mounts as the root chat or
/// takes the root todo store. `print_new_session` is what takes the `printProfile` pin: a
/// message opening a new session. A resumed session keeps its own profile, and a stdin-only run
/// takes no pin.
pub(crate) fn print_options(
    base: RunOverrides,
    provider: Option<String>,
    message: bool,
    resumes: bool,
    piped_stdin: bool,
) -> RunOverrides {
    RunOverrides {
        provider,
        profile: frank_settings::profile_override(),
        print: message || piped_stdin,
        print_new_session: message && !resumes,
        ..base
    }
}

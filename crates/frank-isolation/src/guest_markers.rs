//! The marker files an SSH lane's workload leaves beside its directory on the guest.

use frank_proc::shell_quote;

pub(crate) fn drop_guest_markers(pgid_file: &str, exit_file: &str, keep_pgid: bool) -> String {
    if keep_pgid {
        format!("rm -f -- {}", shell_quote(exit_file))
    } else {
        format!(
            "rm -f -- {} {}",
            shell_quote(pgid_file),
            shell_quote(exit_file)
        )
    }
}

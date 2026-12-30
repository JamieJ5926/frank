use std::path::Path;

use crate::refusal::{Refusal, failed};
use crate::settings::Settings;

/// After a published swap, proves by `ls-remote` readback that `refs/gate/green/<head>` on `settings.remote` equals
/// `blob_sha`. Absent or mismatched is a `Refusal::Failed`, so `publish` never reports Ok for a record not on the remote.
pub(crate) fn verify_remote_record(repo: &Path, settings: &Settings, head: &str, blob_sha: &str) -> Result<(), Refusal> {
    let green = format!("refs/gate/green/{head}");
    let listed = settings.git.text(repo, &["ls-remote", &settings.remote, &green]).map_err(failed)?;
    // `ls-remote` matches a pattern against the tail of each ref, so the exact name is picked out of the listing.
    let found = listed.lines().find_map(|line| {
        let (sha, listed_name) = line.split_once('\t')?;
        (listed_name == green).then(|| sha.to_string())
    });
    if found.as_deref() == Some(blob_sha) {
        return Ok(());
    }
    Err(Refusal::Failed(format!(
        "published swap did not put the green record for {head} on {}: ls-remote shows {} for {green}, expected {blob_sha}, so this head is not green on any remote",
        settings.remote,
        found.as_deref().unwrap_or("no ref")
    )))
}

//! The send arm of `frank host update`. When this Mac's installed programs are the commit being installed and the peer
//! runs this Mac's system and chip, the peer receives those programs instead of building them. Every step after the
//! build reads the same paths it reads after one.

use super::*;
use super::update_plan::{dist_dir, mirror_path, probe_script, source_dir};
use frank_update::update::BINARIES;

/// This Mac's installed binaries, `update.binDir`: the directory the installed `frank` lives in.
fn installed_dir() -> Result<PathBuf, String> {
    let frank = frank_update::update::installed_path(frank_update::update::FRANK_BINARY)?;
    let dir = frank
        .parent()
        .ok_or_else(|| format!("{} has no directory", frank.display()))?;
    Ok(dir.to_path_buf())
}

/// Whether the send replaces the peer's build of `plan.sha`: the installed `frank` reports that commit, the ten
/// `BINARIES` are installed beside it, and the peer's `uname -s` and `uname -m` equal this Mac's. A failed check is
/// printed on stderr with its reason, and the peer builds as it does without the send.
pub(super) fn send_ready(row: &Machine, plan: &UpdatePlan<'_>) -> bool {
    match send_check(row, plan) {
        Ok(()) => true,
        Err(reason) => {
            eprintln!(
                "frank: {}: not sending this Mac's installed programs, the peer builds: {reason}",
                row.name
            );
            false
        }
    }
}

fn send_check(row: &Machine, plan: &UpdatePlan<'_>) -> Result<(), String> {
    let dir = installed_dir()?;
    let frank = frank_update::update::installed(&dir)
        .map_err(|error| format!("installed frank: {error:#}"))?;
    if !frank_rpc::daemon::same_build(&frank.sha, plan.sha) {
        return Err(format!("installed frank is build {}, not {}", frank.sha, plan.sha));
    }
    if let Some(name) = BINARIES.iter().find(|name| !dir.join(name).is_file()) {
        return Err(format!("installed {name} is missing from {}", dir.display()));
    }
    let local = uname_local()?;
    let peer = run_remote(row, plan, probe_script(), None)?;
    if peer.trim() != local {
        return Err(format!("the peer is {:?}, this Mac is {local:?}", peer.trim()));
    }
    Ok(())
}

/// This Mac's output of the probe script the peer runs, trimmed.
fn uname_local() -> Result<String, String> {
    let output = Command::new("sh")
        .args(["-c", probe_script()])
        .output()
        .map_err(|error| format!("sh: {error}"))?;
    if !output.status.success() {
        return Err(format!("uname exited {}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Sends this Mac's installed programs in place of the peer's build of `plan.sha`. The commit is pushed first, as
/// `push_build_commit` does, so the peer's `host-src.git` holds it. The send then makes the peer's `wt/update` a
/// detached worktree of the build mirror `<workDir>/mirror.git` at that commit, the kind of worktree the build's runner
/// makes, and the update fails if that worktree's HEAD is not the commit. It replaces what is at `wt/update`: it is not
/// a fast-forward of an existing checkout. The ten `BINARIES` follow their links on this Mac and are copied over the
/// same ssh connection into the dist dir the build would have filled.
pub(super) fn send_programs(row: &Machine, plan: &UpdatePlan<'_>) -> Result<(), String> {
    let (source, commit) = push_build_commit(row, plan)?;
    let src = source_dir(plan);
    let mirror = mirror_path(plan);
    let script = format!(
        "set -e\n\
         src={src}\n\
         mirror={mirror}\n\
         source={source}\n\
         commit={commit}\n\
         mkdir -p \"$(dirname \"$src\")\"\n\
         [ -d \"$mirror\" ] || git init -q --bare \"$mirror\"\n\
         git --git-dir=\"$mirror\" fetch -q \"$source\" \"+refs/frank/host-update/$commit:refs/frank/host-update/$commit\"\n\
         if [ -e \"$src\" ]; then chmod -R u+w \"$src\" 2>/dev/null || true; rm -rf \"$src\"; fi\n\
         git --git-dir=\"$mirror\" worktree prune\n\
         git --git-dir=\"$mirror\" worktree add --detach \"$src\" \"refs/frank/host-update/$commit\"\n\
         git -C \"$src\" rev-parse HEAD"
    );
    let output = run_remote(row, plan, &script, None)?;
    if output.lines().last().map(str::trim) != Some(commit.as_str()) {
        return Err(format!(
            "the peer's source did not reach {commit}: {}",
            output.trim()
        ));
    }
    let dist = dist_dir(plan);
    let dir = installed_dir()?;
    let mut tar = Command::new("tar")
        .args(["-c", "-h", "-f", "-", "-C"])
        .arg(&dir)
        .args(BINARIES)
        .env("COPYFILE_DISABLE", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| format!("tar: {error}"))?;
    let stdin = tar.stdout.take().map(Stdio::from);
    let peer = run_remote(
        row,
        plan,
        &format!("mkdir -p {dist} && tar -x -f - -C {dist}"),
        stdin,
    );
    let status = tar.wait().map_err(|error| format!("tar: {error}"))?;
    peer?;
    if !status.success() {
        return Err(format!("tar exited with {status}"));
    }
    Ok(())
}

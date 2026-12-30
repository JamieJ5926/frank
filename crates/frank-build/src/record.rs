//! The green record: `refs/gate/green/<head>`, the proof a landing reads. Only `gate::run` writes it.
//!
//! The ref points to a commit whose only file, `green-record`, holds key=value lines naming the head sha,
//! the tree sha, the trunk sha it was gated on, the gate mode (`mode=solo` or `mode=batch`), the fix-ledger
//! source head the gate ran under when one was set (`ledger=<sha>`), and the `(path, blob_sha)` of every
//! profile that ran. `serialize` emits `version=2`; records written before the mode line existed parse as
//! batch (a missing `mode=` is treated as batch, never a failure), so `land` accepts records with or
//! without `mode=`, while a solo gate rerun reuses only a record whose mode is solo and whose `ledger=`
//! equals the source head this run is gated under. A `version=1` record parses the same way (its
//! `ledger=` is absent), and a `version=2` record with no `mode=` still parses as batch; only an unknown
//! field, an unknown mode, or an unsupported version is refused.
//! GitHub refuses a ref under `refs/gate` that points at a blob, so the record is a commit.
//! `land` re-derives the head's tree and the trunk's profile shas and refuses any mismatch.

use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::git::Git;
use crate::profile::Profile;
use crate::settings::{GitIdentity, Settings, identity_env};

/// A gated head, its tree, the trunk it was gated on, whether the gate ran solo, and the profile blobs that ran.
/// The fields are private, so only `gate::run` and `read` make one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GreenRecord {
    head: String,
    tree: String,
    trunk: String,
    solo: bool,
    ledger: Option<String>,
    profiles: Vec<(String, String)>,
}

impl GreenRecord {
    pub(crate) fn new(
        head: String,
        tree: String,
        trunk: String,
        mut profiles: Vec<(String, String)>,
        solo: bool,
        ledger: Option<String>,
    ) -> Self {
        profiles.sort_by(|a, b| a.0.cmp(&b.0));
        Self {
            head,
            tree,
            trunk,
            solo,
            ledger,
            profiles,
        }
    }

    pub fn head(&self) -> &str {
        &self.head
    }

    pub fn tree(&self) -> &str {
        &self.tree
    }

    pub fn trunk(&self) -> &str {
        &self.trunk
    }

    pub fn profiles(&self) -> &[(String, String)] {
        &self.profiles
    }

    /// Whether the gate that published this record ran solo (not as a batch). A record with no
    /// `mode=` line, as every record written before the mode line existed, reads as batch.
    pub fn solo(&self) -> bool {
        self.solo
    }

    /// The fix-ledger source head (`FRANK_FIX_LEDGER_SOURCE_HEAD`) this gate ran under, stamped at publish.
    /// `None` when the gate ran with no source head set (or empty), as every record written before the
    /// `ledger=` line existed reads.
    pub fn ledger(&self) -> Option<&str> {
        self.ledger.as_deref()
    }

    pub(crate) fn serialize(&self) -> String {
        let mut out = format!(
            "version=2\nmode={}\nhead={}\ntree={}\ntrunk={}\n",
            if self.solo { "solo" } else { "batch" },
            self.head, self.tree, self.trunk
        );
        if let Some(ledger) = &self.ledger {
            out.push_str(&format!("ledger={ledger}\n"));
        }
        for (path, sha) in &self.profiles {
            out.push_str(&format!("profile={path}:{sha}\n"));
        }
        out
    }

    fn parse(text: &str) -> Result<Self> {
        let mut version = None;
        let mut head = None;
        let mut tree = None;
        let mut trunk = None;
        let mut mode = None;
        let mut ledger = None;
        let mut profiles = Vec::new();
        for line in text.lines() {
            if line.is_empty() {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                bail!("malformed green record line: {line}");
            };
            match k {
                "version" => version = Some(v.to_string()),
                "head" => head = Some(v.to_string()),
                "tree" => tree = Some(v.to_string()),
                "trunk" => trunk = Some(v.to_string()),
                // A missing mode line is batch (non-reusable), never a failure: records written
                // before the mode line existed, and shell-written records, must still parse for land.
                "mode" => match v {
                    "solo" => mode = Some(true),
                    "batch" => mode = Some(false),
                    other => bail!("unknown green record mode: {other}"),
                },
                // Optional on any version: absent is `None`, and reuse requires equality with this run's
                // source head, so a record gated under a source head never reuses under another (or none).
                "ledger" => {
                    if v.is_empty() {
                        bail!("empty green record ledger source head");
                    }
                    ledger = Some(v.to_string());
                }
                "profile" => {
                    let Some((path, sha)) = v.rsplit_once(':') else {
                        bail!("malformed green record profile entry: {v}");
                    };
                    if path.is_empty() || sha.is_empty() {
                        bail!("empty path or sha in green record profile entry: {v}");
                    }
                    profiles.push((path.to_string(), sha.to_string()));
                }
                other => bail!("unknown green record field: {other}"),
            }
        }
        if !matches!(version.as_deref(), Some("1") | Some("2")) {
            bail!("unsupported or missing green record version");
        }
        let head = head.ok_or_else(|| anyhow::anyhow!("green record missing head"))?;
        let tree = tree.ok_or_else(|| anyhow::anyhow!("green record missing tree"))?;
        let trunk = trunk.ok_or_else(|| anyhow::anyhow!("green record missing trunk"))?;
        if profiles.is_empty() {
            bail!("green record lists no profiles");
        }
        Ok(Self::new(head, tree, trunk, profiles, mode.unwrap_or(false), ledger))
    }

    /// Re-derives the head's tree and the trunk's profile blobs at `trunk_sha`, the trunk tip the caller read, and refuses
    /// any mismatch.
    pub fn verify(&self, repo: &Path, settings: &Settings, trunk_sha: &str) -> Result<()> {
        let actual_tree = settings
            .git
            .text(repo, &["rev-parse", &format!("{}^{{tree}}", self.head)])
            .with_context(|| format!("resolve tree for head {}", self.head))?;
        if actual_tree != self.tree {
            bail!(
                "green record tree {} does not match head {} tree {actual_tree}",
                self.tree,
                self.head
            );
        }
        let trunk_ref = settings.trunk_ref();
        if !settings
            .git
            .ok(repo, &["merge-base", "--is-ancestor", &self.trunk, &self.head])?
        {
            bail!(
                "green record trunk {} is not an ancestor of head {}",
                self.trunk,
                self.head
            );
        }
        if !settings
            .git
            .ok(repo, &["merge-base", "--is-ancestor", &self.trunk, trunk_sha])?
        {
            bail!(
                "green record trunk {} is not an ancestor of {trunk_ref} at {trunk_sha}",
                self.trunk
            );
        }
        let trunk_profiles = Profile::trunk_profile_shas(&settings.git, repo, trunk_sha)?;
        if trunk_profiles.is_empty() {
            bail!("trunk {trunk_ref} holds no profile");
        }
        if trunk_profiles != self.profiles {
            bail!(
                "green record profiles {:?} do not match trunk {trunk_ref} profiles {:?}",
                self.profiles,
                trunk_profiles
            );
        }
        Ok(())
    }
}

/// Whether this gate run is solo: `FRANK_GATE_HEADS_FROM` is not `land-batch` and `FRANK_GATE_HEADS` is unset or empty.
/// Stamped into the record the same way `reused_record` decides solo.
pub fn solo_from_env() -> bool {
    std::env::var_os("FRANK_GATE_HEADS_FROM").is_none_or(|v| v.to_str() != Some("land-batch"))
        && std::env::var_os("FRANK_GATE_HEADS").is_none_or(|v| v.is_empty())
}

/// The fix-ledger source head this gate run is gated under: `FRANK_FIX_LEDGER_SOURCE_HEAD`, read in the gate
/// process (nothing forwards it into the gate). Unset or empty is `None`. Stamped into the record at publish
/// and matched on reuse, the same way `solo_from_env` stamps and matches the mode.
pub fn ledger_from_env() -> Option<String> {
    std::env::var_os("FRANK_FIX_LEDGER_SOURCE_HEAD")
        .and_then(|v| v.into_string().ok())
        .filter(|v| !v.is_empty())
}

/// The one file a green record commit holds.
pub(crate) const RECORD_FILE: &str = "green-record";

/// Writes the record as a commit whose tree holds only `RECORD_FILE`, and returns the commit sha. The commit's dates are the
/// head's committer date, so a rerun of the same head writes the same commit. Its author and committer are `identity`
/// (`gate.identity`) when given, else the global git identity; the identity rides in the environment, never in the
/// operator's repo config.
pub(crate) fn write_record(git: &Git, repo: &Path, record: &GreenRecord, identity: Option<&GitIdentity>) -> Result<String> {
    let body = record.serialize();
    let blob = git_stdout(git.run_with_stdin(repo, &["hash-object", "-w", "--stdin"], body.as_bytes())?, "hash-object")?;
    let entry = format!("100644 blob {blob}\t{RECORD_FILE}\n");
    let tree = git_stdout(git.run_with_stdin(repo, &["mktree"], entry.as_bytes())?, "mktree")?;
    let date = git.text(repo, &["log", "-1", "--date=raw", "--format=%cd", &record.head])?;
    let message = format!("gate green record for {}", record.head);
    let mut env: Vec<(&str, &String)> = identity_env(identity);
    env.push(("GIT_AUTHOR_DATE", &date));
    env.push(("GIT_COMMITTER_DATE", &date));
    let out = git.run_with_env(repo, &["commit-tree", &tree, "-m", &message], &env)?;
    git_stdout(out, "commit-tree")
}

fn git_stdout(out: std::process::Output, what: &str) -> Result<String> {
    if !out.status.success() {
        bail!("git {what} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Reads and parses the green record for `head` in `repo`, fetching `refs/gate/green/<head>` from
/// `settings.remote` first when a remote is configured. Returns `Ok(None)` when no ref exists, and
/// `Err` when a ref exists but is malformed, does not point at a commit whose only file is
/// `RECORD_FILE`, or names a different head.
pub fn read(repo: &Path, settings: &Settings, head: &str) -> Result<Option<GreenRecord>> {
    let git = &settings.git;
    let refname = format!("refs/gate/green/{head}");
    if !settings.remote.is_empty() {
        let listed = git.text(repo, &["ls-remote", &settings.remote, &refname])?;
        if listed.is_empty() {
            return Ok(None);
        }
        git.text(
            repo,
            &[
                "fetch",
                "-q",
                &settings.remote,
                &format!("+{refname}:{refname}"),
            ],
        )?;
    } else if !git.ok(repo, &["show-ref", "--verify", "--quiet", &refname])? {
        return Ok(None);
    }

    let obj_type = git.text(repo, &["cat-file", "-t", &refname])?;
    if obj_type != "commit" {
        bail!("forged green record: {refname} points to a {obj_type}, expected a commit");
    }
    let entries = git.text(repo, &["ls-tree", "--name-only", &refname])?;
    if entries != RECORD_FILE {
        bail!("green record at {refname} holds {entries:?}, expected only {RECORD_FILE}");
    }
    let body = git.text(repo, &["cat-file", "blob", &format!("{refname}:{RECORD_FILE}")])?;
    let rec = GreenRecord::parse(&body)
        .with_context(|| format!("invalid green record at {refname}"))?;
    if rec.head != head {
        bail!(
            "green record at {refname} names head {}, expected {head}",
            rec.head
        );
    }
    Ok(Some(rec))
}

/// Whether a hold ref names `head`. The hold is read from the local ref and, when a remote is configured,
/// from the remote; a hold on either side holds the head. A green gate does not lift a hold.
pub fn held(repo: &Path, settings: &Settings, head: &str) -> Result<bool> {
    let git = &settings.git;
    let refname = format!("refs/gate/hold/{head}");
    if git.ok(repo, &["show-ref", "--verify", "--quiet", &refname])? {
        return Ok(true);
    }
    if settings.remote.is_empty() {
        return Ok(false);
    }
    let listed = git.text(repo, &["ls-remote", &settings.remote, &refname])?;
    Ok(!listed.is_empty())
}

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use chrono::{DateTime, Utc};
use frank_archive::backup::{
    Contents, Restore, RestoreRequest, SqliteCopyOptions, prepare_restore, require_fresh,
    restore_sources, set_aside_databases, sha256_file,
};
use frank_archive::paths::RunEnv;
use frank_archive::session_archive::lanes_tsv::lanes_tsv_records;
use frank_archive::session_archive::cold_seal::{self, DayPlan, SealRequest};
use frank_archive::session_archive::tag_query::{TagReport, tag_report};
use frank_archive::session_archive::{self, Flags, RunOutput};
use frank_daemon_control::daemon_out;
use frank_diagnostics::usage::start_ms;
use frank_machine::machine::remote::ssh_args;
use frank_proc::shell_quote;
use frank_runtime::runtime::open_judge;
use frank_runtime::runtime::setup::Setup;
use frank_rpc::daemon::{DaemonPaths, FileLock};
use frank_settings::backup::BackupSettings;
use frank_settings::daemon::DaemonSettings;
use frank_settings::decision::DecisionSettings;
use frank_settings::judge::JudgeSettings;
use frank_settings::remote::{MachinesSettings, RemoteSettings, is_this_machine};
use frank_settings::secrets::SecretsSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::sessions::SessionsSettings;
use frank_session::session::store_caps::{plain_path, resolve_transcript};
use frank_session::session::transcript_offload::{
    self, Manifest, OffloadPolicy, OffloadRecord, Removal, Scan, StoredTranscript,
};
use frank_tools_lanes::tools::task::brief_check;
use frank_types::LaneState;

use crate::args::{ColdCmd, SessionsCmd};
use crate::exit::exit_code;

pub(crate) fn run(cmd: &SessionsCmd, trust_override: Option<bool>) -> ExitCode {
    exit_code(match cmd {
        SessionsCmd::Archive {
            session_dir,
            root,
            roles,
            json,
            lock_wait_secs,
            lane,
        } => archive(
            session_dir.as_deref(),
            root,
            roles.as_deref(),
            *json,
            *lock_wait_secs,
            lane,
            trust_override,
        ),
        SessionsCmd::Search {
            query,
            limit,
            transcripts: true,
            cursor,
            session_dir,
            rebuild,
            json,
            ..
        } => frank_sessions::sessions::search_transcripts(
            &frank_sessions::sessions::TranscriptQuery {
                text: query,
                limit: *limit,
                cursor: cursor.as_deref(),
                session_dir: session_dir.as_deref(),
                rebuild: *rebuild,
                json: *json,
            },
            trust_override,
        ),
        SessionsCmd::Search {
            query,
            limit,
            source,
            tag,
            cold,
            json,
            ..
        } => frank_sessions::sessions::search(
            query,
            tag,
            *limit,
            source.as_deref(),
            *cold,
            *json,
            trust_override,
        ),
        SessionsCmd::Tags { tag, limit, json } => {
            tags(tag.as_deref(), *limit, *json, trust_override)
        }
        SessionsCmd::Query {
            sql,
            json,
            metrics,
            ..
        } => {
            frank_sessions::sessions::query(sql, *json, *metrics, trust_override)
        }
        SessionsCmd::Show { id, full, .. } => {
            frank_sessions::sessions::show(id, *full, trust_override)
        }
        SessionsCmd::Prune => frank_sessions::sessions::prune(trust_override),
        SessionsCmd::Redact { ids } => frank_sessions::sessions::redact(ids, trust_override),
        SessionsCmd::Cold { cmd } => cold(cmd, trust_override),
        SessionsCmd::Offload {
            older_than,
            dry_run,
            remove_local,
        } => offload(
            &OffloadFlags {
                older_than_days: *older_than,
                dry_run: *dry_run,
                remove_local: *remove_local,
            },
            trust_override,
        ),
        SessionsCmd::Restore { from, dry_run } => {
            restore(from.as_deref(), *dry_run, trust_override)
        }
        SessionsCmd::Fetch { session } => fetch(session, trust_override),
        SessionsCmd::Locate { paths } => locate(paths),
        SessionsCmd::FillLabels { file, labels } => fill_labels(file, labels.as_deref(), trust_override),
        SessionsCmd::ImportHistory { file } => import_history(file, trust_override),
    })
}

/// `frank sessions import-history`: take the older lane runs and reviews of a history file into the archive.
/// `frank sessions fill-labels FILE [--labels PATH]`: writes the job labels of every finished job in the archive copy at
/// FILE, with the inputs the daemon gives a job as it ends. A job that cannot be labelled is named and the rest go on.
/// With `--labels`, the usable hand checks of that labels file then fill the blank fields.
fn fill_labels(file: &Path, labels: Option<&Path>, trust_override: Option<bool>) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    frank_config::app::refuse_lane_live_write(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV, &setup.app)?;
    let settings = setup.loaded.settings.get::<SessionSearchSettings>();
    let live = session_archive::archive_path(&setup.agent_dir, settings.archive_path.as_deref())?;
    if fs::canonicalize(file)? == fs::canonicalize(&live)? {
        anyhow::bail!("{} is the live archive; copy it and fill the copy", file.display());
    }
    let conn = session_archive::open(file, settings.archive_busy_timeout_ms)
        .with_context(|| format!("cannot open session archive {}", file.display()))?;
    let metrics_db = setup.index_location().path()?;
    let repos = setup
        .loaded
        .settings
        .get::<frank_settings::task::TaskSettings>()
        .claim_repo_paths(&setup.agent_dir)
        .unwrap_or_default();
    let trunk = frank_settings::land::trunk_ref(&setup.loaded.settings);
    let inputs = session_archive::job_labels::LabelInputs { metrics_db: &metrics_db, repos: &repos, trunk: Some(&trunk) };
    let filled = session_archive::job_labels::label_all_jobs(&conn, &inputs)?;
    println!("job labels: {} finished job(s) read, {} not labelled", filled.jobs, filled.failed.len());
    for failure in &filled.failed {
        println!("  not labelled: {failure}");
    }
    if let Some(labels) = labels {
        let copied = session_archive::job_labels::copy_hand_labels(&conn, labels)?;
        println!("hand-checked labels: {copied} row(s) filled");
    }
    Ok(())
}

fn import_history(file: &Path, trust_override: Option<bool>) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    frank_config::app::refuse_lane_live_write(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV, &setup.app)?;
    let settings = setup.loaded.settings.get::<SessionSearchSettings>();
    let archive =
        session_archive::archive_path(&setup.agent_dir, settings.archive_path.as_deref())?;
    let conn = session_archive::open(&archive, settings.archive_busy_timeout_ms)
        .with_context(|| format!("cannot open session archive {}", archive.display()))?;
    let imported = session_archive::history_import::import_history(&conn, file)?;
    for (table, rows) in [
        ("lane_runs", imported.lane_runs),
        ("review_runs", imported.review_runs),
    ] {
        println!("{table}: {} read, {} inserted", rows.read, rows.inserted);
    }
    Ok(())
}

/// `frank sessions tags`: the archive's tags with counts, or what carries one tag. Only reads.
fn tags(
    tag: Option<&str>,
    limit: usize,
    json: bool,
    trust_override: Option<bool>,
) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    let settings = setup.loaded.settings.get::<SessionSearchSettings>();
    let archive =
        session_archive::archive_path(&setup.agent_dir, settings.archive_path.as_deref())?;
    let report = if archive.exists() {
        let conn = session_archive::open_read_only_at(
            &archive,
            settings.archive_read_busy_timeout_ms,
        )
        .with_context(|| format!("cannot open session archive {}", archive.display()))?;
        tag_report(&conn, tag, limit)?
    } else {
        TagReport::empty(tag)
    };
    let written = if json {
        daemon_out::line(report.json())
    } else {
        daemon_out::line(report.text())
    };
    daemon_out::settle(written).context("write stdout")
}

struct OffloadFlags {
    older_than_days: Option<u64>,
    dry_run: bool,
    remove_local: bool,
}

/// The side that holds the copies, shared by `offload` and `fetch`.
enum Far {
    /// A folder on this machine.
    Here,
    /// The ssh connection to one `[machines.<name>]` row.
    Ssh {
        /// The ssh arguments of every call, ending in `--` and the destination.
        ssh: Vec<String>,
        dest: String,
    },
}

impl Far {
    /// `machine` is empty for a folder on this machine.
    fn new(setup: &Setup, machine: &str) -> anyhow::Result<Self> {
        if machine.is_empty() {
            return Ok(Self::Here);
        }
        let Some(row) = setup.loaded.settings.get::<MachinesSettings>().get(machine) else {
            anyhow::bail!("no [machines.{machine}] row names that machine");
        };
        let remote = setup.loaded.settings.get::<RemoteSettings>();
        let mut ssh = vec![
            "-o".to_owned(),
            format!("ServerAliveInterval={}", remote.hello_interval_secs),
            "-o".to_owned(),
            format!("ServerAliveCountMax={}", remote.hello_failures),
        ];
        ssh.extend(ssh_args(&row.ssh, remote.connect_timeout_secs));
        Ok(Self::Ssh { ssh, dest: row.ssh })
    }

    /// The far sha256 of each path under `folder`, `None` for a missing file. Makes `folder` on
    /// another machine, never on this one.
    fn hashes(&self, folder: &str, paths: &[&str]) -> anyhow::Result<Vec<Option<String>>> {
        let ssh = match self {
            Self::Here => return hashes_here(Path::new(folder), paths),
            Self::Ssh { ssh, .. } => ssh,
        };
        let folder = shell_quote(folder);
        let script = format!(
            "umask 077; mkdir -p {folder} && cd {folder} || exit 1; \
             if command -v sha256sum >/dev/null; then h() {{ sha256sum; }}; \
             else h() {{ shasum -a 256; }}; fi; \
             while IFS= read -r f; do if [ -f \"$f\" ]; then \
             printf '%s\\n' \"$(h < \"$f\" | cut -c1-64)\"; else printf '%s\\n' -; fi; done"
        );
        let mut command = Command::new("ssh");
        command.args(ssh).arg(script);
        let output = run_fed(command, paths)?;
        if !output.status.success() {
            return Err(failed("ssh", &output));
        }
        let hashes: Vec<Option<String>> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| (line != "-").then(|| line.to_owned()))
            .collect();
        if hashes.len() != paths.len() {
            anyhow::bail!(
                "ssh answered {} hash line(s) for {} file(s)",
                hashes.len(),
                paths.len()
            );
        }
        Ok(hashes)
    }

    /// Copies `paths`, relative to `root`, under `folder`. `--ignore-times` because a damaged far
    /// copy can keep the size and mtime rsync would otherwise skip on. A file that failed or
    /// vanished (exit 23 or 24) is left to the far hashes.
    fn copy(&self, root: &Path, folder: &str, paths: &[&str]) -> anyhow::Result<()> {
        let mut command = Command::new("rsync");
        command.args(["-t", "--ignore-times", "--files-from=-"]);
        match self {
            // rsync makes a missing target, so it runs inside `folder`: with the drive gone it
            // does not start.
            Self::Here => command
                .arg(std::path::absolute(root)?.join(""))
                .arg("./")
                .current_dir(folder),
            Self::Ssh { ssh, dest } => command
                .arg("-e")
                .arg(remote_shell(ssh))
                .arg("./")
                .arg(format!("{dest}:{folder}/"))
                .current_dir(root),
        };
        let output = run_fed(command, paths)?;
        if output.status.success() || matches!(output.status.code(), Some(23 | 24)) {
            return Ok(());
        }
        Err(failed("rsync", &output))
    }

    /// Flushes a copy on this machine's drive, which may be unplugged once its original is gone.
    fn flush(&self, folder: &str, path: &str) -> anyhow::Result<()> {
        if let Self::Here = self {
            let copy = Path::new(folder).join(path);
            File::open(&copy)
                .and_then(|file| file.sync_all())
                .with_context(|| format!("flush {}", copy.display()))?;
        }
        Ok(())
    }

    /// Writes the far file at `far_path` into `into`.
    fn download(&self, far_path: &str, mut into: File) -> anyhow::Result<()> {
        let ssh = match self {
            Self::Here => {
                let mut copy = File::open(far_path)
                    .with_context(|| format!("open {far_path}; is its drive plugged in?"))?;
                io::copy(&mut copy, &mut into).with_context(|| format!("read {far_path}"))?;
                return Ok(());
            }
            Self::Ssh { ssh, .. } => ssh,
        };
        let output = Command::new("ssh")
            .args(ssh)
            .arg(format!("cat -- {}", shell_quote(far_path)))
            .stdin(Stdio::null())
            .stdout(into)
            .stderr(Stdio::piped())
            .output()
            .context("cannot run ssh")?;
        if !output.status.success() {
            return Err(failed("ssh", &output));
        }
        Ok(())
    }
}

/// rsync's `-e` value: ssh with every option before `--`.
fn remote_shell(ssh: &[String]) -> String {
    let options = ssh.iter().map(String::as_str).take_while(|arg| *arg != "--");
    std::iter::once("ssh")
        .chain(options)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The sha256 of the file at `path`, `None` when it is missing.
fn sha256_present(path: &Path) -> anyhow::Result<Option<String>> {
    match sha256_file(path) {
        Ok(sha256) => Ok(Some(sha256)),
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|io| io.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// [`Far::hashes`] for a folder on this machine. A copy that cannot be read matches no hash, so it
/// counts as damaged and does not stop the run.
fn hashes_here(folder: &Path, paths: &[&str]) -> anyhow::Result<Vec<Option<String>>> {
    if !folder.is_dir() {
        anyhow::bail!("offload folder {} is gone", folder.display());
    }
    Ok(paths
        .iter()
        .map(|path| {
            sha256_present(&folder.join(path))
                .unwrap_or_else(|error| Some(format!("unreadable ({error:#})")))
        })
        .collect())
}

/// Runs `command` with `lines` on its stdin, written from a second thread so that neither side
/// blocks on a full pipe. A child that stops reading shows in its status or its output.
fn run_fed(mut command: Command, lines: &[&str]) -> anyhow::Result<Output> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot run {program}"))?;
    let stdin = child.stdin.take();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            if let Some(mut pipe) = stdin {
                for line in lines {
                    if writeln!(pipe, "{line}").is_err() {
                        break;
                    }
                }
            }
        });
        child.wait_with_output()
    })
    .with_context(|| format!("cannot run {program}"))
}

fn failed(program: &str, output: &Output) -> anyhow::Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    anyhow::anyhow!("{program} failed ({}): {line}", output.status)
}

/// Where `offload` copies to: the `sessions.offload` settings, checked.
struct Destination<'a> {
    host: &'a str,
    folder: &'a str,
    batch_files: usize,
    far: Far,
}

impl<'a> Destination<'a> {
    fn new(setup: &'a Setup, root: &Path) -> anyhow::Result<Self> {
        let offload = &setup.loaded.settings.get::<SessionsSettings>().offload;
        let (host, folder) = (offload.host.as_str(), offload.folder.as_str());
        if folder.is_empty() {
            anyhow::bail!(
                "offload is off: set sessions.offload.folder, and sessions.offload.host when the folder is on another machine"
            );
        }
        let absolute = folder.starts_with('/') && folder.split('/').all(|part| part != "..");
        // A copy onto the sessions tree matches itself, and --remove-local would drop the only
        // copy: the folder is on another disk or on another machine.
        if host.is_empty() {
            if !absolute {
                anyhow::bail!(
                    "sessions.offload.folder must be an absolute path with no `..` part: {folder}"
                );
            }
            transcript_offload::check_folder(Path::new(folder), root)?;
        } else {
            // The path goes through the far shell and rsync.
            let plain = folder
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-/".contains(&byte));
            if !absolute || !plain {
                anyhow::bail!(
                    "sessions.offload.folder must be an absolute path of ASCII letters, digits, `.`, `_`, `-` and `/` with no `..` part: {folder}"
                );
            }
            if is_this_machine(&setup.loaded.settings, host) {
                anyhow::bail!(
                    "sessions.offload.host names this machine; name another one, or leave it empty to copy to a folder here"
                );
            }
        }
        Ok(Self {
            host,
            folder,
            batch_files: usize::try_from(offload.batch_files).unwrap_or(usize::MAX),
            far: Far::new(setup, host)?,
        })
    }

    fn name(&self) -> String {
        transcript_offload::far_name(self.host, self.folder)
    }

    /// Whether `row` records a checked copy at this host and folder.
    fn holds(&self, row: &OffloadRecord) -> bool {
        row.host == self.host && row.folder == self.folder
    }
}

/// Plain transcript file names of the lanes that are running or revivable: every lane with a row
/// whose last state is not `completed`.
fn held_lanes(setup: &Setup) -> HashSet<String> {
    let mut completed = HashMap::new();
    for record in lanes_tsv_records(&setup.agent_dir, &setup.loaded.settings) {
        let Some(name) = record
            .transcript
            .as_deref()
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| name.to_str())
        else {
            continue;
        };
        let state = record.state.as_deref().map(LaneState::from_word);
        completed.insert(
            name.strip_suffix(".zst").unwrap_or(name).to_owned(),
            state == Some(LaneState::Completed),
        );
    }
    completed
        .into_iter()
        .filter_map(|(name, completed)| (!completed).then_some(name))
        .collect()
}

fn manifest_rows(root: &Path) -> anyhow::Result<HashMap<String, OffloadRecord>> {
    Ok(transcript_offload::read_manifest(root)?
        .into_iter()
        .map(|row| (row.path.clone(), row))
        .collect())
}

/// A file whose far copy does not match it.
struct Bad {
    path: String,
    local: String,
    far: Option<String>,
}

/// One `offload` run's copy phase.
struct CopyRun<'a> {
    root: &'a Path,
    to: &'a Destination<'a>,
    remove_local: bool,
    rows: HashMap<String, OffloadRecord>,
    /// Files whose far hash equals the local one, oldest first, and whether this run copied them.
    checked: Vec<(&'a StoredTranscript, bool)>,
    bad: Vec<Bad>,
    /// Files gone before they could be hashed.
    changed: usize,
}

impl<'a> CopyRun<'a> {
    fn recorded(&self, file: &StoredTranscript, sha256: &str) -> bool {
        self.rows
            .get(&file.relative)
            .is_some_and(|row| self.to.holds(row) && row.sha256 == sha256)
    }

    fn local_hashes(
        &mut self,
        files: &'a [StoredTranscript],
    ) -> anyhow::Result<Vec<(&'a StoredTranscript, String)>> {
        let mut hashed = Vec::with_capacity(files.len());
        for file in files {
            match sha256_present(&file.path)? {
                Some(sha256) => hashed.push((file, sha256)),
                None => self.changed += 1,
            }
        }
        Ok(hashed)
    }

    /// Hashes one batch on both sides, copies what is missing or different, and appends the
    /// manifest rows of the checked files.
    fn batch(
        &mut self,
        manifest: &mut Manifest,
        files: &'a [StoredTranscript],
    ) -> anyhow::Result<()> {
        let hashed = self.local_hashes(files)?;
        if hashed.is_empty() {
            return Ok(());
        }
        let paths: Vec<&str> = hashed.iter().map(|(file, _)| file.relative.as_str()).collect();
        let mut far = self.to.far.hashes(self.to.folder, &paths)?;
        // Under --remove-local a far copy that was checked before and now differs was damaged:
        // it is reported and left as it is.
        let copied: Vec<bool> = hashed
            .iter()
            .zip(&far)
            .map(|((file, local), far)| match far {
                Some(far) => far != local && !(self.remove_local && self.recorded(file, local)),
                None => true,
            })
            .collect();
        let again: Vec<usize> = (0..hashed.len()).filter(|&at| copied[at]).collect();
        if !again.is_empty() {
            let names: Vec<&str> = again.iter().map(|&at| paths[at]).collect();
            self.to.far.copy(self.root, self.to.folder, &names)?;
            let after = self.to.far.hashes(self.to.folder, &names)?;
            for (at, hash) in again.into_iter().zip(after) {
                far[at] = hash;
            }
        }
        let checked_ms = frank_types::now_ms();
        let mut records = Vec::new();
        for (((file, local), far), copied) in hashed.into_iter().zip(far).zip(copied) {
            if far.as_deref() != Some(local.as_str()) {
                self.bad.push(Bad {
                    path: file.relative.clone(),
                    local,
                    far,
                });
                continue;
            }
            let recorded = self.recorded(file, &local);
            if copied || !recorded {
                self.to.far.flush(self.to.folder, &file.relative)?;
            }
            if !recorded {
                records.push(OffloadRecord {
                    session: file.session.clone(),
                    path: file.relative.clone(),
                    host: self.to.host.to_owned(),
                    folder: self.to.folder.to_owned(),
                    bytes: file.bytes,
                    mtime_ms: file.mtime_ms,
                    sha256: local,
                    checked_ms,
                });
            }
            self.checked.push((file, copied));
        }
        manifest.append(&records)?;
        Ok(())
    }
}

#[derive(Default)]
struct Removed {
    files: usize,
    bytes: u64,
    changed: usize,
    leased: usize,
}

/// Removes checked files, oldest first, while the tree is over the cap.
fn remove_local_files(
    checked: &[(&StoredTranscript, bool)],
    total_bytes: u64,
    max_bytes_gb: u64,
) -> anyhow::Result<Removed> {
    let mut removed = Removed::default();
    for (file, _) in checked {
        let left = total_bytes.saturating_sub(removed.bytes);
        if !transcript_offload::over_cap(left, max_bytes_gb) {
            break;
        }
        match transcript_offload::remove_checked(file)? {
            Removal::Removed => {
                removed.files += 1;
                removed.bytes += file.bytes;
            }
            Removal::Changed => removed.changed += 1,
            Removal::Leased => removed.leased += 1,
        }
    }
    Ok(removed)
}

fn print_scan(scan: &Scan) {
    println!(
        "local: files {}  bytes {}  compressed files {}  compressed bytes {}",
        scan.total_files, scan.total_bytes, scan.compressed_files, scan.compressed_bytes
    );
    for (held, count) in &scan.held {
        println!("held, {}: {count}", held.label());
    }
    let bytes: u64 = scan.take.iter().map(|file| file.bytes).sum();
    println!("taken: files {}  bytes {bytes}", scan.take.len());
}

/// `--dry-run`: what the manifest and the cap say, with no network and no write. For a folder on
/// this machine each file is named too.
fn print_dry_run(
    scan: &Scan,
    to: &Destination<'_>,
    root: &Path,
    remove_cap_gb: Option<u64>,
) -> anyhow::Result<()> {
    let rows = manifest_rows(root)?;
    let list = |verb: &str, file: &StoredTranscript| {
        if to.host.is_empty() {
            println!("would {verb}  {}  bytes {}", file.relative, file.bytes);
        }
    };
    let (mut held, mut files, mut bytes) = (0usize, 0usize, 0u64);
    for file in &scan.take {
        if rows
            .get(&file.relative)
            .is_some_and(|row| to.holds(row) && row.bytes == file.bytes)
        {
            held += 1;
        } else {
            list("copy", file);
            files += 1;
            bytes += file.bytes;
        }
    }
    println!(
        "{}: already held {held}  would copy files {files}  bytes {bytes}",
        to.name()
    );
    if let Some(max_bytes_gb) = remove_cap_gb {
        let (mut files, mut bytes) = (0usize, 0u64);
        for file in &scan.take {
            let left = scan.total_bytes.saturating_sub(bytes);
            if !transcript_offload::over_cap(left, max_bytes_gb) {
                break;
            }
            list("remove", file);
            files += 1;
            bytes += file.bytes;
        }
        println!("would remove: files {files}  bytes {bytes}");
    }
    Ok(())
}

/// `frank sessions offload`: copy and check every taken file, then, under `--remove-local`, remove
/// checked ones.
fn offload(flags: &OffloadFlags, trust_override: Option<bool>) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    let settings = setup.loaded.settings.get::<SessionsSettings>();
    let root = setup.sessions_root(None)?;
    let to = Destination::new(&setup, &root)?;
    let held_lanes = held_lanes(&setup);
    let scan = transcript_offload::scan(
        &root,
        &OffloadPolicy {
            older_than_days: flags.older_than_days,
            keep: &settings.offload.keep,
            held_lanes: &held_lanes,
            now_ms: frank_types::now_ms(),
        },
    )?;
    print_scan(&scan);
    if flags.dry_run {
        let cap = flags.remove_local.then_some(settings.max_bytes_gb);
        return print_dry_run(&scan, &to, &root, cap);
    }
    frank_config::app::refuse_lane_live_write(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV, &setup.app)?;
    let mut manifest = Manifest::open(&root)?;
    let mut run = CopyRun {
        root: &root,
        to: &to,
        remove_local: flags.remove_local,
        rows: manifest_rows(&root)?,
        checked: Vec::new(),
        bad: Vec::new(),
        changed: 0,
    };
    for files in scan.take.chunks(to.batch_files) {
        if let Err(error) = run.batch(&mut manifest, files) {
            return Err(error.context(format!(
                "offload stopped with {} file(s) checked; nothing was removed; run the command again to carry on",
                run.checked.len()
            )));
        }
    }
    let removed = if flags.remove_local {
        remove_local_files(&run.checked, scan.total_bytes, settings.max_bytes_gb)?
    } else {
        Removed::default()
    };
    print_outcome(&scan, &run, &removed);
    if run.bad.is_empty() {
        return Ok(());
    }
    let hint = if flags.remove_local {
        "; `frank sessions offload` without --remove-local copies them again"
    } else {
        ""
    };
    anyhow::bail!("{} far copy(ies) do not match{hint}", run.bad.len());
}

fn print_outcome(scan: &Scan, run: &CopyRun<'_>, removed: &Removed) {
    let (mut bytes, mut copied_files, mut copied_bytes) = (0u64, 0usize, 0u64);
    for (file, copied) in &run.checked {
        bytes += file.bytes;
        if *copied {
            copied_files += 1;
            copied_bytes += file.bytes;
        }
    }
    println!(
        "{}: checked files {}  bytes {bytes}  copied now files {copied_files}  bytes {copied_bytes}",
        run.to.name(),
        run.checked.len()
    );
    println!(
        "removed: files {}  bytes {}  changed {}  leased {}",
        removed.files,
        removed.bytes,
        run.changed + removed.changed,
        removed.leased
    );
    println!(
        "local after: files {}  bytes {}",
        scan.total_files.saturating_sub(removed.files),
        scan.total_bytes.saturating_sub(removed.bytes)
    );
    for bad in &run.bad {
        println!(
            "{}  local {}  far {}  kept",
            bad.path,
            bad.local,
            bad.far.as_deref().unwrap_or("missing")
        );
    }
}

/// The one manifest row `target` names: a transcript path when it holds `/`, else a session id or
/// id prefix.
fn named_record(
    root: &Path,
    records: Vec<OffloadRecord>,
    target: &str,
) -> anyhow::Result<OffloadRecord> {
    let mut matches: Vec<OffloadRecord> = if target.contains('/') {
        records
            .into_iter()
            .filter(|row| {
                let local = root.join(&row.path);
                row.path == target
                    || local == Path::new(target)
                    || local.with_extension("") == Path::new(target)
            })
            .collect()
    } else {
        let exact = records.iter().any(|row| row.session == target);
        records
            .into_iter()
            .filter(|row| {
                if exact {
                    row.session == target
                } else {
                    !target.is_empty() && row.session.starts_with(target)
                }
            })
            .collect()
    };
    if matches.len() > 1 {
        let paths: Vec<&str> = matches.iter().map(|row| row.path.as_str()).collect();
        anyhow::bail!(
            "`{target}` names {} transcripts; name one of:\n{}",
            paths.len(),
            paths.join("\n")
        );
    }
    matches
        .pop()
        .with_context(|| format!("the offload manifest holds no session `{target}`"))
}

/// Downloads `record` into `part`, checks its sha256 and puts it at `path`.
fn fetch_into(far: &Far, record: &OffloadRecord, part: &Path, path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(part) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(part)
        .with_context(|| format!("create {}", part.display()))?;
    far.download(&record.far_path(), file)?;
    let sha256 = sha256_file(part)?;
    if sha256 != record.sha256 {
        anyhow::bail!(
            "sha256 of the copy from {} is {sha256}, the manifest has {}",
            if record.host.is_empty() { &record.folder } else { &record.host },
            record.sha256
        );
    }
    transcript_offload::restore(part, path, record.mtime_ms)?;
    Ok(())
}

/// `frank sessions fetch`: bring one offloaded transcript back from the place its row names.
fn fetch(target: &str, trust_override: Option<bool>) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    let root = setup.sessions_root(None)?;
    let record = named_record(&root, transcript_offload::read_manifest(&root)?, target)?;
    let path = root.join(&record.path);
    if let Some(there) = resolve_transcript(&path.with_extension("")) {
        println!(
            "session {} is already here: {}",
            record.session,
            there.display()
        );
        return Ok(());
    }
    frank_config::app::refuse_lane_live_write(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV, &setup.app)?;
    let far = Far::new(&setup, &record.host)?;
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        anyhow::bail!("the manifest path {} names no file", record.path);
    };
    frank_fs::durable_write::create_dir_all_private(dir)
        .with_context(|| format!("create {}", dir.display()))?;
    let mut part_name = name.to_owned();
    part_name.push(".fetch.part");
    let part = dir.join(part_name);
    if let Err(error) = fetch_into(&far, &record, &part, &path) {
        // The error is what the caller needs; a part file left behind is replaced by the next fetch.
        let _ = fs::remove_file(&part);
        return Err(error.context("nothing was restored"));
    }
    println!(
        "fetched {} to {}  bytes {}  sha256 matches",
        transcript_offload::far_name(&record.host, &record.far_path()),
        path.display(),
        record.bytes
    );
    println!("read it with frank sessions show {} --steps", path.display());
    Ok(())
}

/// Whether something is at `path`, whatever its type or mode. Only stats it, so a FIFO cannot block.
/// Fails when the stat cannot tell.
fn stat_finds(path: &Path) -> anyhow::Result<bool> {
    match fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error).with_context(|| format!("stat {}", path.display())),
    }
}

/// `frank sessions locate`: where the transcript of each path is now, one line per path in input
/// order. Opens no transcript and writes nothing. Prints no line when a path cannot be looked up or
/// a manifest cannot be read.
fn locate(paths: &[PathBuf]) -> anyhow::Result<()> {
    let mut lines = Vec::with_capacity(paths.len());
    for path in paths {
        let plain = plain_path(path);
        let mut packed = plain.clone().into_os_string();
        packed.push(".zst");
        let (state, host) = if stat_finds(&plain)? {
            ("plain", String::new())
        } else if stat_finds(Path::new(&packed))? {
            ("packed", String::new())
        } else {
            match transcript_offload::moved_host(path)? {
                Some(host) => ("moved", host),
                None => ("gone", String::new()),
            }
        };
        lines.push(format!("{state}\t{}\t{host}", path.display()));
    }
    daemon_out::settle(daemon_out::line(lines.join("\n"))).context("write stdout")
}

/// The copy `frank sessions restore` starts from when `--from` names none. Several copies hold
/// different databases, and which one is wanted cannot be told from here, so they are listed instead.
fn only_source(archive: &Path) -> anyhow::Result<PathBuf> {
    let mut sources = restore_sources(archive)?;
    if sources.len() > 1 {
        let mut lines = Vec::with_capacity(sources.len());
        for source in &sources {
            let meta = fs::metadata(source).with_context(|| format!("stat {}", source.display()))?;
            lines.push(format!(
                "  frank sessions restore --dry-run --from {}   (written {}, {} bytes)",
                shell_quote(&source.to_string_lossy()),
                written(&meta),
                meta.len()
            ));
        }
        anyhow::bail!(
            "there are several copies; a `.kept-` one is of a database that was later lost and made anew. See what each holds, then run the one you want without --dry-run:\n{}",
            lines.join("\n")
        );
    }
    sources.pop().with_context(|| {
        format!(
            "no copy of the session database lies beside {}; name one with --from",
            archive.display()
        )
    })
}

fn utc(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

fn written(meta: &fs::Metadata) -> String {
    match meta.modified() {
        Ok(at) => utc(DateTime::<Utc>::from(at)),
        Err(_) => "at an unknown time".to_owned(),
    }
}

/// Takes the lifetime lock of each daemon and the archive pass lock, so that neither starts while a
/// restore runs. The inner error says who holds one. Without `create` a missing lock file, which
/// nobody can hold, is not made.
fn hold_frank(
    setup: &Setup,
    archive: &Path,
    create: bool,
) -> anyhow::Result<Result<Vec<FileLock>, String>> {
    let daemon = setup.global_only.settings.get::<DaemonSettings>();
    let mut wanted: Vec<(PathBuf, &str)> = Vec::new();
    for dir in [daemon.dir.as_str(), daemon.lane_daemon_dir()] {
        let lock = DaemonPaths::resolve(dir, &setup.agent_dir)?.lock();
        // One file locked twice in one process would refuse itself.
        if wanted.iter().all(|(path, _)| *path != lock) {
            wanted.push((lock, "a daemon is running; stop it with `frank daemon stop`"));
        }
    }
    wanted.push((
        session_archive::pass_lock_path(archive),
        "an archive pass is running; wait for it to end",
    ));
    let mut held = Vec::with_capacity(wanted.len());
    for (path, why) in wanted {
        if !create && !path.exists() {
            continue;
        }
        match FileLock::try_exclusive(&path) {
            Ok(lock) => held.push(lock),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(Err(format!("{why} ({} is locked)", path.display())));
            }
            Err(error) => return Err(error).with_context(|| format!("lock {}", path.display())),
        }
    }
    Ok(Ok(held))
}

/// SQLite's lock bytes in a database file: PENDING_BYTE, the reserved byte and the 510 shared bytes.
/// A connection that has read a database in WAL mode holds a read lock there until it closes.
const SQLITE_LOCK_START: libc::off_t = 0x4000_0000;
const SQLITE_LOCK_LEN: libc::off_t = 512;

/// Takes a write lock over SQLite's lock bytes in `db`, which keeps every other process out until the
/// file drops. `None` when another process has the database open. It asks the file and not SQLite, so
/// it also works on a damaged database and changes nothing. Any close of `db` in this process ends the
/// lock, so nothing here may open the database while it is held.
fn hold_database(db: &Path) -> anyhow::Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(db)
        .with_context(|| format!("open {}", db.display()))?;
    // SAFETY: flock is plain integers, for which zero is a valid value.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as libc::c_short;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    lock.l_start = SQLITE_LOCK_START;
    lock.l_len = SQLITE_LOCK_LEN;
    // SAFETY: the descriptor is open for the life of `file`, and `lock` is live for the call.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } == 0 {
        return Ok(Some(file));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EACCES | libc::EAGAIN) => Ok(None),
        _ => Err(error).with_context(|| format!("lock {}", db.display())),
    }
}

fn database_in_use(db: &Path) -> String {
    format!(
        "another process has {} open; close every Frank chat and every `sqlite3` on it",
        db.display()
    )
}

/// `frank sessions restore`: put a checked copy of the session database in place of the present one,
/// which is moved aside.
fn restore(from: Option<&Path>, dry_run: bool, trust_override: Option<bool>) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    // Also for a dry run, which unpacks the copy beside the database.
    frank_config::app::refuse_lane_live_write(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV, &setup.app)?;
    let settings = &setup.loaded.settings;
    let search = settings.get::<SessionSearchSettings>();
    let archive = session_archive::archive_path(&setup.agent_dir, search.archive_path.as_deref())?;
    let options = SqliteCopyOptions::from_settings(settings.get::<BackupSettings>())?;
    // SQLite follows a link to the database and keeps its other files beside the real one.
    let db = frank_fs::durable_write::resolve_write_target(&archive)
        .with_context(|| format!("resolve {}", archive.display()))?;

    let frank = hold_frank(&setup, &archive, !dry_run)?;
    let mut refusal = frank.as_ref().err().cloned();
    // Asked before the unpacking, which takes a while, and taken again for the swap.
    if refusal.is_none() && db.exists() && hold_database(&db)?.is_none() {
        refusal = Some(database_in_use(&db));
    }
    if dry_run {
        // A dry run must not keep a daemon from starting.
        drop(frank);
    } else if let Some(refusal) = &refusal {
        anyhow::bail!("refused, nothing was changed: {refusal}");
    }

    let from = match from {
        Some(from) => from.to_path_buf(),
        None => only_source(&archive)?,
    };
    let meta = fs::metadata(&from).with_context(|| format!("find {}", from.display()))?;
    let restore = prepare_restore(
        &RestoreRequest {
            from: &from,
            archive: &archive,
            db: &db,
            in_use: refusal.is_some(),
            dry_run,
        },
        &options,
    )
    .context("nothing was restored; the present database is as it was")?;
    println!(
        "copy: {}  bytes {}  written {}  unpacked and checked whole: ok",
        from.display(),
        meta.len(),
        written(&meta)
    );
    print_restore(&restore, &db);
    if dry_run {
        println!("dry run: nothing was changed");
        if let Some(refusal) = refusal {
            println!("a restore would be refused now: {refusal}");
        }
        return Ok(());
    }
    // With no database there, an earlier restore that was stopped part way may hold it.
    let (held, earlier) = if db.exists() {
        let Some(held) = hold_database(&db)? else {
            anyhow::bail!("refused, nothing was changed: {}", database_in_use(&db));
        };
        (Some(held), Vec::new())
    } else {
        (None, set_aside_databases(&db)?)
    };
    let aside = restore.install()?;
    drop(held);
    println!("restored: {}", db.display());
    if let Some(aside) = &aside {
        println!(
            "the database that was there is now {}; nothing removes it by itself",
            aside.display()
        );
        println!(
            "to undo: frank sessions restore --from {}",
            shell_quote(&aside.to_string_lossy())
        );
    }
    for path in &earlier {
        println!(
            "an earlier restore set a database aside as {}; to go back to it: frank sessions restore --from {}",
            path.display(),
            shell_quote(&path.to_string_lossy())
        );
    }
    println!(
        "next: run `frank daemon start`; its next archive pass adds what the transcripts hold and the copy does not"
    );
    Ok(())
}

/// The rows of the copy beside those of the present database, and what only the present one has.
fn print_restore(restore: &Restore, db: &Path) {
    let copy = &restore.copy;
    let newest = |contents: &Contents| {
        contents
            .newest_ms
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .map_or_else(|| "none".to_owned(), utc)
    };
    let chat = |contents: &Contents| {
        contents
            .root_chat
            .map_or_else(|| "unknown".to_owned(), |rows| rows.to_string())
    };
    let present = match &restore.present {
        Some(Ok(present)) => present,
        unread => {
            match unread {
                Some(Err(why)) => {
                    println!("present database: {} cannot be read: {why}", db.display());
                }
                _ => println!("present database: none at {}", db.display()),
            }
            for (role, rows) in &copy.roles {
                println!("messages {role}: copy {rows}");
            }
            println!("messages in root chats: copy {}", chat(copy));
            println!("newest message: copy {}", newest(copy));
            return;
        }
    };
    println!("present database: {}", db.display());
    let there = &present.contents;
    let mut roles: Vec<&String> = copy.roles.keys().chain(there.roles.keys()).collect();
    roles.sort_unstable();
    roles.dedup();
    for role in roles {
        println!(
            "messages {role}: copy {}  present {}  only in present {}",
            copy.roles.get(role).unwrap_or(&0),
            there.roles.get(role).unwrap_or(&0),
            present.only_here.get(role).unwrap_or(&0)
        );
    }
    println!(
        "messages in root chats: copy {}  present {}",
        chat(copy),
        chat(there)
    );
    println!(
        "newest message: copy {}  present {}",
        newest(copy),
        newest(there)
    );
    for (table, rows) in &there.tables {
        let held = copy.tables.get(table).unwrap_or(&0);
        if rows > held {
            println!("table {table}: copy {held}  present {rows}");
        }
    }
    println!(
        "an archive pass reads messages again from the transcripts that are still there; no pass brings back `lane_facts` rows"
    );
    if !present.unredacted.is_empty() {
        let ids: Vec<String> = present
            .unredacted
            .iter()
            .map(|id| format!("--id {id}"))
            .collect();
        println!(
            "the copy still holds the text of {} message(s) redacted after it was made; after the restore run: frank sessions redact {}",
            ids.len(),
            ids.join(" ")
        );
    }
}

/// `frank sessions cold`: register a cold database file in the hot catalog, list the catalog, or
/// seal old child sessions' rows into cold files.
fn cold(cmd: &ColdCmd, trust_override: Option<bool>) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    let settings = setup.loaded.settings.get::<SessionSearchSettings>();
    let archive =
        session_archive::archive_path(&setup.agent_dir, settings.archive_path.as_deref())?;
    match cmd {
        ColdCmd::Add { file, json } => {
            let Some(cold_dir) =
                session_archive::cold::cold_dir(&setup.agent_dir, settings.cold_dir.as_deref())?
            else {
                anyhow::bail!("sessionSearch.coldDir is not set");
            };
            frank_config::app::refuse_lane_live_write(
                frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV,
                &setup.app,
            )?;
            let conn = session_archive::open(&archive, settings.archive_busy_timeout_ms)
                .with_context(|| format!("cannot open session archive {}", archive.display()))?;
            let seg = session_archive::cold::add_segment(&conn, &cold_dir, file)?;
            if *json {
                println!("{}", serde_json::to_string(&segment_json(&seg))?);
            } else {
                println!("{}", segment_line(&seg));
            }
        }
        ColdCmd::List { json } => {
            if !archive.exists() {
                if *json {
                    println!("[]");
                } else {
                    println!("no cold segments");
                }
                return Ok(());
            }
            let conn = session_archive::open_read_only_at(
                &archive,
                settings.archive_read_busy_timeout_ms,
            )
            .with_context(|| format!("cannot open session archive {}", archive.display()))?;
            let segs = session_archive::cold::list_segments(&conn)?;
            if *json {
                let rows: Vec<serde_json::Value> = segs.iter().map(segment_json).collect();
                println!("{}", serde_json::to_string(&rows)?);
            } else if segs.is_empty() {
                println!("no cold segments");
            } else {
                for seg in &segs {
                    println!("{}", segment_line(seg));
                }
            }
        }
        ColdCmd::Seal {
            before,
            keep_sessions,
            dry_run,
        } => {
            let before_ms = start_ms(*before, Utc::now())?;
            if *dry_run {
                require_archive(&archive)?;
                let conn = session_archive::open_read_only_at(
                    &archive,
                    settings.archive_read_busy_timeout_ms,
                )
                .with_context(|| format!("cannot open session archive {}", archive.display()))?;
                print_plan(&cold_seal::plan_seal(&conn, before_ms, keep_sessions)?);
                return Ok(());
            }
            let Some(cold_dir) =
                session_archive::cold::cold_dir(&setup.agent_dir, settings.cold_dir.as_deref())?
            else {
                anyhow::bail!("sessionSearch.coldDir is not set");
            };
            frank_config::app::refuse_lane_live_write(
                frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV,
                &setup.app,
            )?;
            require_archive(&archive)?;
            // Before the open, which can already write to the archive.
            let backup_secs = setup.loaded.settings.get::<BackupSettings>().sessions_secs;
            require_fresh(&archive, Duration::from_secs(backup_secs.saturating_mul(2)))
                .context("refused: nothing was sealed or deleted")?;
            let conn = session_archive::open(&archive, settings.archive_busy_timeout_ms)
                .with_context(|| format!("cannot open session archive {}", archive.display()))?;
            let report = cold_seal::seal(
                &conn,
                &SealRequest {
                    archive: &archive,
                    cold_dir: &cold_dir,
                    before_ms,
                    keep_sessions,
                    batch_rows: settings.cold_seal_batch_rows.max(1),
                },
            )?;
            for (segment, deleted) in &report.finished {
                println!("finished {segment}: deleted {deleted} row(s)");
            }
            for sealed in &report.days {
                let changed = if sealed.changed > 0 {
                    format!("  changed {} (left in the live archive)", sealed.changed)
                } else {
                    String::new()
                };
                println!(
                    "{}  file {}  deleted {}{changed}",
                    day_line(&sealed.plan),
                    sealed.segment.name,
                    sealed.deleted
                );
            }
            if report.finished.is_empty() && report.days.is_empty() {
                println!("nothing to seal");
            }
        }
    }
    Ok(())
}

/// Sealing only moves rows that exist, so a missing archive is an error and is never created.
fn require_archive(archive: &Path) -> anyhow::Result<()> {
    if !archive.exists() {
        anyhow::bail!("session archive {} does not exist", archive.display());
    }
    Ok(())
}

fn print_plan(days: &[DayPlan]) {
    if days.is_empty() {
        println!("nothing to seal");
        return;
    }
    let (mut sessions, mut rows, mut bytes) = (0, 0, 0);
    for day in days {
        println!("{}", day_line(day));
        sessions += day.sessions;
        rows += day.rows;
        bytes += day.bytes;
    }
    println!(
        "total  days {}  sessions {sessions}  rows {rows}  bytes {bytes}",
        days.len()
    );
}

fn day_line(day: &DayPlan) -> String {
    format!(
        "{}  sessions {}  rows {}  bytes {}",
        day.day, day.sessions, day.rows, day.bytes
    )
}

fn segment_json(seg: &session_archive::cold::Segment) -> serde_json::Value {
    serde_json::json!({
        "name": seg.name.as_str(),
        "format": seg.format.as_str(),
        "rows": seg.rows,
        "min_ts_ms": seg.min_ts_ms,
        "max_ts_ms": seg.max_ts_ms,
        "sha256": seg.sha256.as_str(),
        "state": seg.state.as_str(),
    })
}

fn segment_line(seg: &session_archive::cold::Segment) -> String {
    let min = seg
        .min_ts_ms
        .map_or_else(|| "null".to_owned(), |value| value.to_string());
    let max = seg
        .max_ts_ms
        .map_or_else(|| "null".to_owned(), |value| value.to_string());
    format!(
        "{}  format={}  rows={}  min_ts_ms={}  max_ts_ms={}  state={}  sha256={}",
        seg.name, seg.format, seg.rows, min, max, seg.state, seg.sha256
    )
}

/// `frank sessions archive`: the same pass the daemon runs, with the flags the command gives.
fn archive(
    session_dir: Option<&Path>,
    roots: &[String],
    roles: Option<&str>,
    json: bool,
    lock_wait_secs: Option<u64>,
    lanes: &[String],
    trust_override: Option<bool>,
) -> anyhow::Result<()> {
    let setup = Arc::new(Setup::load(trust_override)?);
    frank_config::app::refuse_lane_live_write(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV, &setup.app)?;
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let flags = Flags {
        session_dir,
        roots,
        roles,
        lanes: &[],
        own_root_only: false,
        lock_wait_secs,
        target_lanes: lanes,
    };
    let judge = setup.loaded.settings.get::<JudgeSettings>();
    let decision = setup.loaded.settings.get::<DecisionSettings>();
    let secrets = setup.loaded.settings.get::<SecretsSettings>();
    let env = RunEnv {
        agent_dir: &setup.agent_dir,
        cwd: &setup.cwd,
        session_dir_env: &setup.app.session_dir_env,
        sessions_dir_name: &setup.app.sessions_dir_name,
        settings: &setup.loaded.settings,
        global: &setup.global_only.settings,
        index_path: None,
        archive_path: None,
        session_root: None,
        metrics_enabled: None,
        playbook_of: brief_check::playbook_of,
        open_judge: &|| {
            open_judge(
                decision,
                secrets,
                setup.loaded.settings.get::<SessionSearchSettings>(),
                &setup.agent_dir,
                &setup.cwd,
                setup.loaded.settings.http_stream_event_max_bytes,
                Duration::from_secs(judge.timeout_secs),
            )
        },
    };
    let RunOutput {
        path,
        phases: _,
        report,
        totals,
        notes,
    } = session_archive::run(&env, &flags, now_ms)?;
    for note in &notes {
        eprintln!("frank: {note}");
    }
    for warning in &report.warnings {
        eprintln!("frank: skipping {warning}");
    }

    let archive = path.display().to_string();
    if json {
        let skipped: serde_json::Map<String, serde_json::Value> = report
            .skipped
            .classes()
            .iter()
            .map(|(key, _, class)| {
                (
                    key.to_string(),
                    serde_json::json!({"count": class.count, "example": class.first}),
                )
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "archive": archive,
                "files": {
                    "seen": report.files_seen,
                    "updated": report.files_updated,
                    "current": report.files_current,
                },
                "skipped": skipped,
                "session_messages": {"added": report.messages_added, "total": totals.messages},
                "usage_events": {"added": report.usage_added, "total": totals.usage_events},
                "docs": {"seen": report.docs_seen, "updated": report.docs_updated, "total": totals.docs},
                "landing_log": {"added": report.landing_log_added, "total": totals.landing_log},
                "lane_runs": {"added": report.lanes_added, "total": totals.lane_runs, "issuesNumbered": report.issues_numbered},
                "lost": report.lost.len(),
                "warnings": report.warnings,
            }))?
        );
        return lost_rows(&report.lost);
    }
    println!("archive: {archive}");
    println!(
        "files: {} seen, {} updated, {} current",
        report.files_seen, report.files_updated, report.files_current
    );
    for (key, description, class) in report.skipped.classes() {
        let example = class
            .first
            .as_ref()
            .map(|path| format!("; e.g. {path}"))
            .unwrap_or_default();
        println!("skipped {key}: {} ({description}{example})", class.count);
    }
    println!(
        "session_messages: +{} ({} total)",
        report.messages_added, totals.messages
    );
    println!(
        "usage_events: +{} ({} total)",
        report.usage_added, totals.usage_events
    );
    println!(
        "docs: {} seen, {} updated ({} total)",
        report.docs_seen, report.docs_updated, totals.docs
    );
    println!(
        "landing_log: +{} ({} total)",
        report.landing_log_added, totals.landing_log
    );
    println!(
        "lane_runs: +{} ({} total)",
        report.lanes_added, totals.lane_runs
    );
    println!("issue numbers set: {} lane run(s)", report.issues_numbered);
    println!("lost: {} row(s)", report.lost.len());
    lost_rows(&report.lost)
}

/// A pass that dropped rows to a database lock or constraint fails, so a lost write is not exit 0.
/// The two causes are named apart: each clause says which cause took how many rows, and the writes
/// they were, so a lock is never reported as a constraint and the write is named.
fn lost_rows(lost: &[frank_archive::session_archive::LostRow]) -> anyhow::Result<()> {
    use frank_archive::session_archive::LostCause;
    if lost.is_empty() {
        return Ok(());
    }
    let mut clauses = Vec::new();
    let mut locked = false;
    for cause in [LostCause::DatabaseLock, LostCause::Constraint] {
        let writes: Vec<&str> = lost
            .iter()
            .filter(|row| row.cause == cause)
            .map(|row| row.write.as_str())
            .collect();
        if writes.is_empty() {
            continue;
        }
        locked |= cause == LostCause::DatabaseLock;
        clauses.push(format!(
            "{} to {} on {}",
            writes.len(),
            cause.label(),
            writes.join(", ")
        ));
    }
    let mut message = format!("archive lost {} row(s): {}", lost.len(), clauses.join("; "));
    if locked {
        message.push_str("; rerun when the other writer finishes");
    }
    anyhow::bail!(message);
}

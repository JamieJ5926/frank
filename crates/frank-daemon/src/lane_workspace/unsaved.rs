//! The unsaved work a lane dir or a scratch dir holds, and how it is saved into a git bundle before
//! the folder goes. Every `.git` entry under the dir is judged without following a symbolic link,
//! and a cargo-made dir is skipped. A repository has unsaved work when its working tree has changes
//! git does not ignore (in the lane's own `wt`, the paths `save_dirt` leaves out are not counted),
//! when the lane's own `wt` holds files git ignores that are not build output ([`ignored_unsaved_paths`]),
//! when a clone holds a commit or stash no remote has (`--all`), or when a linked worktree's HEAD
//! holds a commit that no remote and no local branch other than the worktree's own checked-out
//! branch holds. A linked worktree's stash lives in the parent repository, which a retire does not
//! delete. A bare repository (a dir with a `HEAD` file and `objects` and `refs` dirs, such as a
//! submodule's gitdir under `.git/modules`) is judged by the clone rule alone. A clone's or bare
//! repository's commits also count as held when the lane's project repository holds every ref tip
//! of it under a ref of its own (never with a stash). A `.git` directory without that shape, or a
//! `.git` file whose `gitdir:` target does not exist, is not a repository and is skipped.
//!
//! Saving makes one small bundle per repository with unsaved work at
//! `<agent_dir>/data/lanes-kept/<lane>.<n>.bundle`: temp refs `refs/worktree/frank-kept/*` for HEAD, ref tips
//! and stash entries, plus a snapshot commit of the uncommitted, untracked and (in the lane's own
//! `wt`) ignored non-build files built with a temporary `GIT_INDEX_FILE` and `commit-tree`, bundled
//! with `^` exclusions for every commit the project repository already holds. The bundle is read
//! back with `git bundle verify` before the folder is deleted. A git or read failure is an error:
//! the caller keeps the folder and logs the reason, so unsaved work is never deleted.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::retire::{CACHE_DIRS, cargo_made};
use super::{dot_git, git_answer, git_bytes, git_out, parent_git};

/// One repository under a doomed dir that holds unsaved work.
pub(super) struct UnsavedRepo {
    /// The working tree, or the git dir itself for a bare repository.
    path: PathBuf,
    /// Whether `.git` is a directory (a clone or bare repo) rather than a file (a linked worktree).
    clone: bool,
    /// Whether this is the lane's own `wt` in a check of the whole lane dir.
    own: bool,
    /// Whether `path` is a bare git directory with no working tree.
    bare: bool,
}

/// The repositories under `dir` that hold unsaved work, or the walk or git error that prevents
/// saying so. `excludes` are the settle globs (`lanes.settleExclude`) that the lane's own `wt`
/// leaves out.
pub(super) fn unsaved_repos(
    dir: &Path,
    excludes: &[String],
    project: Option<&Path>,
) -> Result<Vec<UnsavedRepo>, String> {
    let own_wt = dir.join("wt");
    let mut pending = vec![dir.to_path_buf()];
    let mut found = Vec::new();
    while let Some(current) = pending.pop() {
        let entries = match std::fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{} cannot be read: {error}", current.display())),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => return Err(format!("{} cannot be read: {error}", current.display())),
            };
            let path = entry.path();
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) => return Err(format!("{} cannot be read: {error}", path.display())),
            };
            if entry.file_name().to_str() == Some(".git") {
                let own = current == own_wt;
                let repo = if kind.is_dir() && is_git_dir(&path) {
                    // A clone's submodule gitdirs sit under `.git/modules`, judged as bare repositories.
                    pending.push(path.join("modules"));
                    Some(UnsavedRepo {
                        path: current.clone(),
                        clone: true,
                        own,
                        bare: false,
                    })
                } else if kind.is_file() {
                    linked_gitdir(&path, &current)?.is_some().then(|| UnsavedRepo {
                        path: current.clone(),
                        clone: false,
                        own,
                        bare: false,
                    })
                } else {
                    None
                };
                if let Some(repo) = repo
                    && repo_unsaved(&repo, excludes, project)?
                {
                    found.push(repo);
                }
            } else if kind.is_dir() && is_git_dir(&path) {
                let repo = UnsavedRepo {
                    path: path.clone(),
                    clone: true,
                    own: false,
                    bare: true,
                };
                if bare_unsaved(&repo, project)? {
                    found.push(repo);
                }
                pending.push(path.join("modules"));
            } else if kind.is_dir() && !cargo_made(&path) {
                pending.push(path);
            }
        }
    }
    Ok(found)
}

/// What a save left out because a build or a database makes it again: its file count and bytes.
#[derive(Default)]
pub(super) struct Omitted {
    pub(super) files: u64,
    pub(super) bytes: u64,
}

/// What [`save_unsaved`] wrote: the verified bundles and the loose-file archive, and what it left out.
pub(super) struct Saved {
    pub(super) bundles: Vec<PathBuf>,
    pub(super) omitted: Omitted,
}

/// Log what a save wrote and what it left out, in the daemon log's usual words.
pub(super) fn log_saved(dir: &Path, saved: &Saved) {
    for bundle in &saved.bundles {
        eprintln!("frank-daemon: lane dir {}: saved unsaved work to {}", dir.display(), bundle.display());
    }
    if saved.omitted.files > 0 {
        eprintln!(
            "frank-daemon: lane dir {}: left out {} files, {} bytes that can be made again; named with their sizes in .omitted.txt in the archive",
            dir.display(),
            saved.omitted.files,
            saved.omitted.bytes
        );
    }
}

/// Save the unsaved work of every repository under `dir` into `<kept_dir>/<lane>.<n>.bundle`,
/// returning the verified bundles written and what was left out. `bundles` empty means nothing needed
/// saving or every commit was already held by `project`. An error means the folder must not be deleted.
pub(super) fn save_unsaved(
    dir: &Path,
    excludes: &[String],
    project: Option<&Path>,
    lane: &str,
    kept_dir: Option<&Path>,
) -> Result<Saved, String> {
    let Some(kept_dir) = kept_dir else {
        return Err(format!("{}: no kept-bundle directory configured", dir.display()));
    };
    std::fs::create_dir_all(kept_dir)
        .map_err(|error| format!("{}: cannot create {}: {error}", dir.display(), kept_dir.display()))?;
    // Only a repository outside the doomed dir holds anything that will outlive it, and a lane started
    // outside git has a plain folder for its project.
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let project = project.filter(|project| {
        !real(project).starts_with(real(dir))
            && matches!(git_answer(project, &["rev-parse", "--git-dir"]), Ok(Some(_)))
    });
    let repos = unsaved_repos(dir, excludes, project)?;
    let mut bundles = Vec::new();
    for repo in repos {
        let token = loop {
            let candidate = next_bundle_id();
            if !kept_dir.join(format!("{lane}.{candidate}.bundle")).exists() {
                break candidate;
            }
        };
        if let Some(bundle) = bundle_repo(&repo, excludes, project, kept_dir, lane, token)? {
            bundles.push(bundle);
        }
    }
    let (archive, omitted) = archive_loose_files(dir, kept_dir, lane)?;
    bundles.extend(archive);
    Ok(Saved { bundles, omitted })
}

/// `paths`, NUL-terminated, as git and tar read a file list.
fn nul_list(paths: &[PathBuf]) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut bytes = Vec::new();
    for path in paths {
        bytes.extend(path.as_os_str().as_bytes());
        bytes.push(0);
    }
    bytes
}

/// Whether `dir` is a checkout or a bare repository, whose files its bundle saves.
fn is_repo(dir: &Path) -> Result<bool, String> {
    let dot = dot_git(dir);
    Ok(match dot.symlink_metadata() {
        Ok(meta) if meta.is_dir() => is_git_dir(&dot),
        Ok(meta) if meta.is_file() => linked_gitdir(&dot, dir)?.is_some(),
        _ => is_git_dir(dir),
    })
}

/// A path that cannot be read, as the error a save returns.
fn unreadable(path: &Path, error: std::io::Error) -> String {
    format!("{} cannot be read: {error}", path.display())
}

/// Dirs a build or a tool makes again: cargo's tagged dirs, `target`, `cargo-target*` and `target-*`
/// build folders, the verifier's `.frank-exec-helper` copies, and [`CACHE_DIRS`].
fn rebuilt_dir(path: &Path, name: &str) -> bool {
    CACHE_DIRS.contains(&name)
        || name == "target"
        || name.starts_with("cargo-target")
        || name.starts_with("target-")
        || name == ".frank-exec-helper"
        || cargo_made(path)
}

/// Whether a file is a compiled program or library, a SQLite database or a git pack or pack index, by
/// its first bytes: a file a build or a database makes again.
fn rebuilt_file(path: &Path) -> std::io::Result<bool> {
    let mut head = Vec::with_capacity(16);
    std::fs::File::open(path)?.take(16).read_to_end(&mut head)?;
    const MAGIC: [&[u8]; 9] = [
        b"\xfe\xed\xfa\xce",
        b"\xfe\xed\xfa\xcf",
        b"\xce\xfa\xed\xfe",
        b"\xcf\xfa\xed\xfe",
        b"\xca\xfe\xba\xbe",
        b"\x7fELF",
        b"!<arch>\n",
        b"SQLite format 3\0",
        b"\xfftOc",
    ];
    // A git pack is `PACK` and a big-endian version of 2 or 3, not any file that starts with the word.
    let pack = head.starts_with(b"PACK") && head.get(4..8).is_some_and(|v| v == [0, 0, 0, 2] || v == [0, 0, 0, 3]);
    Ok(pack || MAGIC.iter().any(|magic| head.starts_with(magic)))
}

/// Files and bytes under `dir`, not following a symbolic link: what leaving `dir` out gives up.
fn tree_size(dir: &Path) -> Result<Omitted, String> {
    let mut total = Omitted::default();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        for entry in std::fs::read_dir(&current).map_err(|error| unreadable(&current, error))? {
            let entry = entry.map_err(|error| unreadable(&current, error))?;
            let path = entry.path();
            let meta = entry.metadata().map_err(|error| unreadable(&path, error))?;
            if meta.is_dir() {
                pending.push(path);
            } else {
                total.files += 1;
                total.bytes += meta.len();
            }
        }
    }
    Ok(total)
}

/// The name of the report of left-out paths inside an archive. Top-level dotfiles are never archived
/// (see [`archive_loose_files`]), so no archived path can take this name.
const OMITTED_REPORT: &str = ".omitted.txt";

/// Adds a left-out path to the omitted total and to the report: `bytes`, `files` and the path relative to
/// the lane dir, one line each. The path is written quoted with `Debug`, so a newline in a name cannot
/// split its line.
fn note_left_out(omitted: &mut Omitted, list: &mut String, relative: &Path, size: Omitted) {
    omitted.files += size.files;
    omitted.bytes += size.bytes;
    list.push_str(&format!("{}\t{}\t{:?}\n", size.bytes, size.files, relative.display().to_string()));
}

/// Save every file under `dir` that no repository holds, such as a lane's reports and pictures, into
/// `<kept_dir>/<lane>.<n>.tar.gz`, and return its path (or `None` when there was nothing to archive) with
/// what was left out. Every such file a person or an agent made is archived, whatever its size. Files a
/// build or a database makes again ([`rebuilt_dir`], [`rebuilt_file`]) and Frank's own files are left
/// out, and each left-out path goes into `.omitted.txt` inside the archive.
fn archive_loose_files(dir: &Path, kept_dir: &Path, lane: &str) -> Result<(Option<PathBuf>, Omitted), String> {
    let mut pending = vec![dir.to_path_buf()];
    let mut found = Vec::new();
    let mut omitted = Omitted::default();
    let mut list = String::new();
    while let Some(current) = pending.pop() {
        if is_repo(&current)? {
            continue;
        }
        for entry in std::fs::read_dir(&current).map_err(|error| unreadable(&current, error))? {
            let entry = entry.map_err(|error| unreadable(&current, error))?;
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let relative = Path::new(".").join(path.strip_prefix(dir).unwrap_or(&path));
            let meta = entry.metadata().map_err(|error| unreadable(&path, error))?;
            // The daemon's marks and the lane's gitconfig sit at the top of the folder.
            let kept_by_frank = name == ".frank" || current == dir && (name.starts_with('.') || name == "gitconfig");
            if kept_by_frank {
                let size = if meta.is_dir() {
                    tree_size(&path)?
                } else {
                    Omitted { files: 1, bytes: meta.len() }
                };
                note_left_out(&mut omitted, &mut list, &relative, size);
            } else if meta.is_dir() {
                if rebuilt_dir(&path, &name) {
                    let size = tree_size(&path)?;
                    note_left_out(&mut omitted, &mut list, &relative, size);
                } else {
                    pending.push(path);
                }
            } else if meta.is_file() {
                if rebuilt_file(&path).map_err(|error| unreadable(&path, error))? {
                    note_left_out(&mut omitted, &mut list, &relative, Omitted { files: 1, bytes: meta.len() });
                } else {
                    found.push(relative);
                }
            } else {
                // A symbolic link or a special file: not archived, and named with no size.
                note_left_out(&mut omitted, &mut list, &relative, Omitted { files: 1, bytes: 0 });
            }
        }
    }
    if found.is_empty() && list.is_empty() {
        return Ok((None, omitted));
    }
    let token = next_bundle_id();
    let archive = kept_dir.join(format!("{lane}.{token}.tar.gz"));
    let staging = kept_dir.join(format!(".tmp-omit-{token}"));
    let specs = kept_dir.join(format!(".tmp-specs-{token}"));
    // Both temporary files are removed whether or not they were written.
    let written = std::fs::create_dir_all(&staging)
        .map_err(|error| unreadable(&staging, error))
        .and_then(|()| write_temp(&staging.join(OMITTED_REPORT), list.as_bytes()))
        .and_then(|()| if found.is_empty() { Ok(()) } else { write_temp(&specs, &nul_list(&found)) });
    if let Err(error) = written {
        let _ = std::fs::remove_file(&specs);
        let _ = std::fs::remove_dir_all(&staging);
        return Err(format!("{}: {error}", dir.display()));
    }
    // Two passes, then gzip: bsdtar resolves the `-T` names against the last `-C` it saw, so the loose
    // files come from `dir` in the first pass and the report from `staging` in the second.
    let tarball = kept_dir.join(format!("{lane}.{token}.tar"));
    let mut first = std::process::Command::new("tar");
    first.arg("-cf").arg(&tarball);
    if found.is_empty() {
        first.arg("-C").arg(&staging).arg(OMITTED_REPORT);
    } else {
        first.arg("-C").arg(dir).args(["--null", "-T"]).arg(&specs);
    }
    let mut passes = vec![first];
    if !found.is_empty() {
        let mut append = std::process::Command::new("tar");
        append.arg("-rf").arg(&tarball).arg("-C").arg(&staging).arg(OMITTED_REPORT);
        passes.push(append);
    }
    let mut gzip = std::process::Command::new("gzip");
    gzip.arg("-f").arg(&tarball);
    passes.push(gzip);
    let result = passes.into_iter().try_for_each(|mut command| match command.stdin(Stdio::null()).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("{}: {} failed: {status}", dir.display(), command.get_program().to_string_lossy())),
        Err(error) => Err(format!("{}: {} failed: {error}", dir.display(), command.get_program().to_string_lossy())),
    });
    let _ = std::fs::remove_file(&specs);
    let _ = std::fs::remove_dir_all(&staging);
    if result.is_err() {
        let _ = std::fs::remove_file(&tarball);
    }
    result.map(|()| (Some(archive), omitted))
}

/// A unique, increasing number for one bundle and its temporary files and refs.
fn next_bundle_id() -> u64 {
    static BASE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = *BASE.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |age| age.as_nanos() as u64)
    });
    base.saturating_add(NEXT.fetch_add(1, Ordering::Relaxed))
}

/// One git command in `dir`, hooks off and no inherited `GIT_INDEX_FILE`, with optional env and a
/// file on stdin. Returns stdout, or an error naming the verb, the folder and git's stderr.
fn git_in(
    dir: &Path,
    args: &[&str],
    envs: &[(&str, String)],
    stdin_file: Option<&Path>,
) -> Result<String, String> {
    let verb = args.first().copied().unwrap_or_default();
    let mut cmd = parent_git(dir);
    cmd.env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "core.hooksPath=/dev/null"]);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match stdin_file {
        Some(path) => {
            let file = std::fs::File::open(path)
                .map_err(|error| format!("{} cannot be read: {error}", path.display()))?;
            cmd.stdin(Stdio::from(file));
        }
        None => {
            cmd.stdin(Stdio::null());
        }
    }
    match cmd.output() {
        Ok(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            Err(format!(
                "git {verb} in {}: {}",
                dir.display(),
                if stderr.trim().is_empty() {
                    out.status.to_string()
                } else {
                    stderr.trim().to_owned()
                }
            ))
        }
        Err(error) => Err(format!("git {verb} in {}: {error}", dir.display())),
    }
}

/// Identity for the snapshot commit, so a repo without a configured user still commits.
fn commit_identity() -> [(&'static str, String); 4] {
    [
        ("GIT_AUTHOR_NAME", "Frank".to_owned()),
        ("GIT_AUTHOR_EMAIL", "frank@invalid".to_owned()),
        ("GIT_COMMITTER_NAME", "Frank".to_owned()),
        ("GIT_COMMITTER_EMAIL", "frank@invalid".to_owned()),
    ]
}

/// Write `bytes` to `path`, or an error naming it.
fn write_temp(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::File::create(path)
        .and_then(|mut file| file.write_all(bytes))
        .map_err(|error| format!("{} cannot be written: {error}", path.display()))
}

/// Make and verify one bundle for `repo`, returning its path or `None` when the project already
/// holds every commit.
fn bundle_repo(
    repo: &UnsavedRepo,
    excludes: &[String],
    project: Option<&Path>,
    kept_dir: &Path,
    lane: &str,
    token: u64,
) -> Result<Option<PathBuf>, String> {
    let head = git_answer(&repo.path, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
    let mut tips: BTreeSet<String> = BTreeSet::new();
    tips.extend(head.as_deref().map(str::to_owned));
    // A linked worktree's shared refs (branches, tags, gate and lane refs) live in the project's store, which
    // survives the folder, so they are not tips: only its own per-worktree refs are. An own clone lists every ref.
    // Leftover `frank-kept` temp refs of earlier saves are not tips: each save makes its own, and the work they
    // point at is in the live worktree, which the next save snapshots again.
    let mut listed = vec!["for-each-ref", "--format=%(refname) %(objectname) %(objecttype) %(*objectname)"];
    if !repo.clone {
        listed.extend(["refs/worktree", "refs/bisect", "refs/rewritten"]);
    }
    for line in git_out(&repo.path, &listed)?.lines() {
        let mut parts = line.split(' ');
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(name), _, _, _) if name.starts_with("refs/worktree/frank-kept/") => {}
            (Some(_), Some(sha), Some("commit"), _) => {
                tips.insert(sha.to_owned());
            }
            (Some(_), Some(_), Some("tag"), Some(peeled)) if !peeled.is_empty() => {
                tips.insert(peeled.to_owned());
            }
            _ => {}
        }
    }
    // `for-each-ref` names only the top stash entry; its reflog names every stash the clone holds. A
    // linked worktree's stashes stay in the parent repository.
    if repo.clone && git_answer(&repo.path, &["rev-parse", "--verify", "--quiet", "refs/stash"])?.is_some() {
        for sha in git_out(&repo.path, &["reflog", "show", "--format=%H", "refs/stash"])?.lines() {
            if !sha.trim().is_empty() {
                tips.insert(sha.trim().to_owned());
            }
        }
    }
    let tmp_index = kept_dir.join(format!(".tmp-index-{token}"));
    let tmp_specs = kept_dir.join(format!(".tmp-specs-{token}"));
    let tmp_tips = kept_dir.join(format!(".tmp-tips-{token}"));
    let bundle_tmp = kept_dir.join(format!(".tmp-bundle-{token}"));
    let bundle = kept_dir.join(format!("{lane}.{token}.bundle"));
    // A snapshot commit of uncommitted, untracked and (in the lane's own wt) ignored non-build files.
    if !repo.bare {
        let index = [("GIT_INDEX_FILE", tmp_index.to_string_lossy().into_owned())];
        // Start from the real index so staged-only paths are in the snapshot, then add the tree.
        let real = git_in(&repo.path, &["rev-parse", "--git-path", "index"], &[], None)?;
        let real = repo.path.join(real.trim());
        if real.exists() {
            std::fs::copy(&real, &tmp_index)
                .map_err(|error| format!("{} cannot be copied: {error}", real.display()))?;
        }
        let head_tree = match head.as_deref() {
            Some(head) => git_answer(&repo.path, &["rev-parse", "--verify", "--quiet", &format!("{head}^{{tree}}")])?,
            None => None,
        };
        let commit_tree = |tree: &str, what: &str| {
            let subject = format!("frank-kept: {what} work in {lane}");
            let mut args = vec!["commit-tree", tree];
            if let Some(head) = &head {
                args.extend(["-p", head]);
            }
            args.extend(["-m", &subject]);
            git_in(&repo.path, &args, &commit_identity(), None).map(|out| out.trim().to_owned())
        };
        // Staged bytes can differ from both HEAD and the working copy, which `add -A` overwrites.
        let staged = git_in(&repo.path, &["write-tree"], &index, None)?.trim().to_owned();
        if head_tree.as_deref().map(str::trim) != Some(staged.as_str()) {
            tips.insert(commit_tree(&staged, "staged")?);
        }
        let mut add = vec!["add".to_owned(), "-A".to_owned(), "--".to_owned(), ".".to_owned()];
        if repo.own {
            add.extend(left_out(excludes));
        }
        let add: Vec<&str> = add.iter().map(String::as_str).collect();
        git_in(&repo.path, &add, &index, None)?;
        let ignored = ignored_unsaved_paths(&repo.path, excludes)?;
        if !ignored.is_empty() {
            write_temp(&tmp_specs, &nul_list(&ignored))?;
            let file_arg = format!("--pathspec-from-file={}", tmp_specs.display());
            git_in(
                &repo.path,
                &["add", "-f", &file_arg, "--pathspec-file-nul"],
                &index,
                None,
            )?;
        }
        let tree = git_in(&repo.path, &["write-tree"], &index, None)?.trim().to_owned();
        if head_tree.as_deref().map(str::trim) != Some(tree.as_str()) {
            tips.insert(commit_tree(&tree, "unsaved")?);
        }
        let _ = std::fs::remove_file(&tmp_index);
        let _ = std::fs::remove_file(&tmp_specs);
    }
    // A tip or project ref tip the project's branches, remotes or tags hold is a negative rev, so the
    // bundle carries only what would be lost with this folder. Only objects the doomed repo itself
    // has can be named.
    let mut held_shas = BTreeSet::new();
    if let Some(project) = project {
        const REFS: [&str; 3] = ["refs/heads", "refs/remotes", "refs/tags"];
        let mut args = vec!["for-each-ref", "--format=%(objectname) %(*objectname)"];
        args.extend(REFS);
        let project_tips: BTreeSet<String> = git_out(project, &args)?
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        if !project_tips.is_empty() {
            write_temp(&tmp_tips, project_tips.iter().map(|sha| format!("{sha}\n")).collect::<String>().as_bytes())?;
            for line in git_in(&repo.path, &["cat-file", "--batch-check"], &[], Some(&tmp_tips))?.lines() {
                let mut parts = line.split_whitespace();
                if let (Some(sha), Some("commit")) = (parts.next(), parts.next()) {
                    held_shas.insert(sha.to_owned());
                }
            }
            let _ = std::fs::remove_file(&tmp_tips);
        }
        // A copy older than the project has none of its current tips; a tip a project ref reaches is held. One
        // rev-list walk names the tips no project ref reaches, and every other tip is held. A tip the project lacks
        // would fail that walk, so only the commits it has go in. A failed read holds nothing, so the bundle keeps them.
        let mut listed = String::new();
        for tip in &tips {
            listed.push_str(tip);
            listed.push('\n');
        }
        write_temp(&tmp_tips, listed.as_bytes())?;
        let present: BTreeSet<String> = git_in(project, &["cat-file", "--batch-check"], &[], Some(&tmp_tips))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                match (parts.next(), parts.next()) {
                    (Some(sha), Some("commit")) => Some(sha.to_owned()),
                    _ => None,
                }
            })
            .collect();
        if !present.is_empty() {
            write_temp(&tmp_tips, present.iter().map(|sha| format!("{sha}\n")).collect::<String>().as_bytes())?;
            let walk = ["rev-list", "--stdin", "--not", "--branches", "--remotes", "--tags"];
            if let Ok(unreached) = git_in(project, &walk, &[], Some(&tmp_tips)) {
                let unreached: BTreeSet<&str> = unreached.lines().collect();
                held_shas.extend(present.iter().filter(|sha| !unreached.contains(sha.as_str())).cloned());
            }
        }
        let _ = std::fs::remove_file(&tmp_tips);
    }
    // Only a tip the project does not hold needs a ref: a held tip is a negative rev and adds nothing to
    // the bundle. Nothing left means nothing to save.
    let unheld: Vec<&String> = tips.iter().filter(|sha| !held_shas.contains(sha.as_str())).collect();
    if unheld.is_empty() {
        return Ok(None);
    }
    // Temp refs go in this worktree's own `refs/worktree/` namespace: a linked worktree's `refs/frank-kept/*`
    // would sit in the project's shared store, where every git process of the project lists it. One
    // `update-ref --stdin` process makes the refs and one deletes them. A ref a dead daemon left stays in
    // that worktree's own namespace and goes with its gitdir; a sweep here could delete a concurrent save's refs.
    let tmp_refs = kept_dir.join(format!(".tmp-refs-{token}"));
    let temp_refs: Vec<String> = (0..unheld.len())
        .map(|index| format!("refs/worktree/frank-kept/{token}-{index}"))
        .collect();
    let creates: String = temp_refs
        .iter()
        .zip(&unheld)
        .map(|(reference, sha)| format!("create {reference} {sha}\n"))
        .collect();
    if let Err(error) = write_temp(&tmp_refs, creates.as_bytes()) {
        let _ = std::fs::remove_file(&tmp_refs);
        return Err(error);
    }
    let cleanup = |temp_refs: &[String]| {
        let deletes: String = temp_refs.iter().map(|reference| format!("delete {reference}\n")).collect();
        if write_temp(&tmp_refs, deletes.as_bytes()).is_ok() {
            let _ = git_in(&repo.path, &["update-ref", "--stdin"], &[], Some(&tmp_refs));
        }
        let _ = std::fs::remove_file(&tmp_refs);
    };
    if let Err(error) = git_in(&repo.path, &["update-ref", "--stdin"], &[], Some(&tmp_refs)) {
        cleanup(&temp_refs);
        return Err(error);
    }
    // The refs and `^sha` negatives go on stdin, one per line: one per unsaved tip and held commit can
    // exceed the argument-list limit (E2BIG) on a long-lived lane.
    let tmp_revs = kept_dir.join(format!(".tmp-revs-{token}"));
    let mut revs = String::new();
    for reference in &temp_refs {
        revs.push_str(reference);
        revs.push('\n');
    }
    for sha in &held_shas {
        revs.push('^');
        revs.push_str(sha);
        revs.push('\n');
    }
    if let Err(error) = write_temp(&tmp_revs, revs.as_bytes()) {
        let _ = std::fs::remove_file(&tmp_revs);
        cleanup(&temp_refs);
        return Err(error);
    }
    let bundle_tmp_str = bundle_tmp.to_string_lossy();
    let created = git_in(
        &repo.path,
        &["bundle", "create", &bundle_tmp_str, "--stdin"],
        &[],
        Some(&tmp_revs),
    );
    let _ = std::fs::remove_file(&tmp_revs);
    if let Err(error) = created {
        cleanup(&temp_refs);
        let _ = std::fs::remove_file(&bundle_tmp);
        return if error.contains("Refusing to create empty bundle") {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let verified = git_in(project.unwrap_or(&repo.path), &["bundle", "verify", &bundle_tmp.to_string_lossy()], &[], None);
    if let Err(error) = verified {
        cleanup(&temp_refs);
        let _ = std::fs::remove_file(&bundle_tmp);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&bundle_tmp, &bundle) {
        cleanup(&temp_refs);
        let _ = std::fs::remove_file(&bundle_tmp);
        return Err(format!("{} cannot be renamed to {}: {error}", bundle_tmp.display(), bundle.display()));
    }
    cleanup(&temp_refs);
    Ok(Some(bundle))
}

/// Whether `dir` has the shape of a git directory: a `HEAD` file and `objects` and `refs` dirs.
fn is_git_dir(dir: &Path) -> bool {
    dir.join("HEAD").is_file() && dir.join("objects").is_dir() && dir.join("refs").is_dir()
}

/// The git directory a `.git` file at `file` names, when its `gitdir:` target exists. `Ok(None)` when
/// the file names no existing target; a file that cannot be read is an `Err` naming it.
fn linked_gitdir(file: &Path, worktree: &Path) -> Result<Option<PathBuf>, String> {
    let text = std::fs::read_to_string(file)
        .map_err(|error| format!("{} cannot be read: {error}", file.display()))?;
    Ok(text
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))
        .map(|target| worktree.join(target.trim()))
        .filter(|target| target.exists()))
}

/// Why the bare repository `repo` has a commit or stash no remote holds, or `Err` when git failed.
fn bare_unsaved(repo: &UnsavedRepo, project: Option<&Path>) -> Result<bool, String> {
    let args = ["--git-dir=.", "--work-tree=.", "rev-list", "-n1", "--all", "--not", "--remotes"];
    match git_out(&repo.path, &args) {
        Ok(out) if !out.trim().is_empty() => Ok(!held_by(repo, project)),
        Ok(_) => Ok(false),
        Err(error) => Err(format!("{}: git rev-list failed: {error}", repo.path.display())),
    }
}

/// Whether the repository `project` holds, under a ref of its own, the HEAD and every ref tip of the
/// clone or bare repository at `repo`: a copy of the project, as a test rig makes, holds nothing that
/// would be lost with it. False for a repository with a stash, whose older entries no ref tip names,
/// and whenever a git call fails.
fn held_by(repo: &UnsavedRepo, project: Option<&Path>) -> bool {
    let Some(project) = project else {
        return false;
    };
    let Ok(refs) = git_out(&repo.path, &["for-each-ref", "--format=%(objectname) %(refname)"]) else {
        return false;
    };
    let Ok(head) = git_answer(&repo.path, &["rev-parse", "--verify", "--quiet", "HEAD"]) else {
        return false;
    };
    let mut args = vec!["rev-list", "-n1"];
    for line in refs.lines() {
        let Some((tip, name)) = line.split_once(' ') else {
            return false;
        };
        if name == "refs/stash" {
            return false;
        }
        args.push(tip);
    }
    args.extend(head.as_deref().map(str::trim));
    args.extend(["--not", "--all"]);
    git_out(project, &args).is_ok_and(|missing| missing.trim().is_empty())
}

/// The pathspecs for what the lane's own `wt` leaves out: `.frank` and `target.partial.*`, as
/// `save_dirt` does, the `target.purge-lock` that tools/build-slot.sh leaves beside the target, and
/// the settle globs `excludes`.
fn left_out(excludes: &[String]) -> Vec<String> {
    let mut specs = [
        ":(exclude,top).frank",
        ":(exclude,top)target.partial.*",
        ":(exclude,top)target.purge-lock",
    ]
    .map(str::to_owned)
    .to_vec();
    specs.extend(
        excludes
            .iter()
            .filter(|glob| !glob.is_empty())
            .map(|glob| format!(":(exclude,top){glob}")),
    );
    specs
}

/// The paths git ignores under `repo` that are not build output, or an error when git cannot say.
/// `git status` never names these files, and no settle commit saves them.
fn ignored_unsaved_paths(repo: &Path, excludes: &[String]) -> Result<Vec<PathBuf>, String> {
    use std::os::unix::ffi::OsStrExt;
    let specs = left_out(excludes);
    let list = |what: &[&str]| {
        let mut args = vec!["ls-files", "-z", "--others", "--ignored", "--exclude-standard"];
        args.extend_from_slice(what);
        args.extend(specs.iter().map(String::as_str));
        git_bytes(repo, &args, &[])
    };
    let failed = |error: String| format!("{}: git ls-files failed: {error}", repo.display());
    // `--directory` names an ignored dir without walking it, so a large `target` costs nothing here.
    let listed = list(&["--directory", "--", "."]).map_err(failed)?;
    let mut entries = listed
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .peekable();
    let mut found = Vec::new();
    while let Some(entry) = entries.next() {
        let is_dir = entry.ends_with(b"/");
        // git names a dir that holds only ignored entries, then each of them: they decide, not the dir.
        if is_dir && entries.peek().is_some_and(|next| next.starts_with(entry)) {
            continue;
        }
        let path = Path::new(std::ffi::OsStr::from_bytes(entry));
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        // An ignored entry counts as unsaved work if and only if it is not build output, a cache or left out.
        if CACHE_DIRS.contains(&name.as_ref())
            || name == "target"
            || name.starts_with("target.partial.")
            || name == ".frank"
            || (is_dir && cargo_made(&repo.join(path)))
        {
            continue;
        }
        // With `--directory` git names a dir even when it is empty or a pathspec leaves it out, so the
        // files in it are asked for. A name that is not UTF-8 cannot be asked for, so it counts.
        if let Some(dir) = path.to_str().filter(|_| is_dir) {
            match list(&["--", &format!(":(literal){dir}")]) {
                Ok(files) if files.is_empty() => continue,
                Ok(files) => {
                    found.extend(
                        files
                            .split(|byte| *byte == 0)
                            .filter(|entry| !entry.is_empty())
                            .map(|entry| PathBuf::from(std::ffi::OsStr::from_bytes(entry))),
                    );
                    continue;
                }
                Err(error) => return Err(failed(error)),
            }
        }
        found.push(path.to_path_buf());
    }
    Ok(found)
}

/// Whether the repository whose working tree is `repo` has unsaved work, or an error when git cannot
/// say. `clone` is whether its `.git` is a directory rather than a file. `own` marks the lane's own
/// `wt` in a check of the whole lane dir, whose status leaves out what [`left_out`] names. A file git
/// ignores that is not build output counts too.
fn repo_unsaved(
    repo: &UnsavedRepo,
    excludes: &[String],
    project: Option<&Path>,
) -> Result<bool, String> {
    let mut status = vec!["status".to_owned(), "--porcelain".to_owned(), "--".to_owned(), ".".to_owned()];
    if repo.own {
        status.extend(left_out(excludes));
    }
    let status: Vec<&str> = status.iter().map(String::as_str).collect();
    match git_out(&repo.path, &status) {
        Ok(out) if !out.trim().is_empty() => return Ok(true),
        Ok(_) => {}
        Err(error) => return Err(format!("{}: git status failed: {error}", repo.path.display())),
    }
    if !ignored_unsaved_paths(&repo.path, excludes)?.is_empty() {
        return Ok(true);
    }
    // A detached HEAD names no branch, so `symbolic-ref --quiet` exits 1 and nothing is excluded from
    // `--branches`. Any other failure hides which branch is the worktree's own, so it is an error.
    let exclude = if repo.clone {
        None
    } else {
        match git_answer(&repo.path, &["symbolic-ref", "--quiet", "--short", "HEAD"]) {
            Ok(branch) => branch.map(|branch| format!("--exclude={branch}")),
            Err(error) => return Err(format!("{}: git symbolic-ref failed: {error}", repo.path.display())),
        }
    };
    let mut tips = vec!["rev-list", "-n1", if repo.clone { "--all" } else { "HEAD" }, "--not", "--remotes"];
    if let Some(flag) = exclude.as_deref() {
        tips.push(flag);
    }
    if !repo.clone {
        tips.push("--branches");
    }
    match git_out(&repo.path, &tips) {
        Ok(out) if !out.trim().is_empty() && !(repo.clone && held_by(repo, project)) => Ok(true),
        Ok(_) => Ok(false),
        Err(error) => Err(format!("{}: git rev-list failed: {error}", repo.path.display())),
    }
}

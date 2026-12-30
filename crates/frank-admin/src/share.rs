//! `frank share PATH|ID`: seals a saved session's page and uploads it, printing the link that
//! opens it. `frank share open LINK` is the other half: it fetches the page the link names,
//! decrypts it with the link's key, writes it, and opens it. No agent starts and no model row is
//! read, as `frank --export` does.
//!
//! The key lives in the link's fragment and nowhere else: the store holds only the sealed page.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use frank_runtime::runtime::setup::Setup;
use frank_session::session::SessionManager;
use frank_config::app as config;
use frank_session::export_html;
use frank_session::share;

/// Resolves `target` to a session file, seals its page, and prints the link. Returns the process
/// exit code.
pub async fn run(
    target: &str,
    session_dir: Option<&Path>,
    trust_override: Option<bool>,
) -> Result<()> {
    let path = resolve(target, session_dir, trust_override)?;
    let app = config::load(frank_theme::chat_theme::reject_moved_keys)?;
    let manager = SessionManager::open_read_only(&path)?;
    let page = export_html::html_for(&manager, None, &[])?;
    let link = share::share_html(&page, &app.share).await?;
    println!("{}", link.url);
    if let Some(store) = &link.store_url {
        println!("{store}");
    }
    if let Some(note) = &link.note {
        eprintln!("frank: warning: {note}");
    }
    eprintln!(
        "frank: {0} bytes, sealed; the key is the link's fragment and is not stored anywhere",
        link.bytes
    );
    Ok(())
}

/// Fetches the page `link` names, decrypts it with the link's key, writes it under the temporary
/// directory, and prints where it went. It opens the page unless `print` is set. The page is
/// readable by its owner only and never overwrites an existing file: a taken name gets a number.
///
/// # Errors
///
/// Returns an error when the link is malformed, the store cannot be read, the key does not open
/// the page, or the page cannot be written.
pub async fn open(link: &str, print: bool) -> Result<()> {
    let app = config::load(frank_theme::chat_theme::reject_moved_keys)?;
    let (id, page) = share::open_link(link, &app.share).await?;
    // The id comes from the link, so it must stay one file name under the temporary directory.
    anyhow::ensure!(
        !id.is_empty() && id != "." && id != ".." && !id.contains(['/', '\\']),
        "share link id `{id}` is not a file name"
    );
    let name = app.share.open_name.replace("{id}", &id);
    let path = write_new_private(&std::env::temp_dir(), &name, page.as_bytes())?;
    println!("{}", path.display());
    if print {
        return Ok(());
    }
    if let Err(error) = open_with(&app.share.open_command, &path) {
        eprintln!("frank: {error}; the page is at {}", path.display());
    }
    Ok(())
}

/// Creates `name` under `dir` with mode 0600 and writes `bytes` to it. A name already taken, by a
/// file or a symlink, is left alone and `-2`, `-3`, ... goes before the extension.
fn write_new_private(dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let (stem, extension) = match Path::new(name).extension().and_then(|ext| ext.to_str()) {
        Some(ext) => name.split_at(name.len() - ext.len() - 1),
        None => (name, ""),
    };
    let mut path = dir.join(name);
    let mut number = 1u32;
    loop {
        let created = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path);
        match created {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                number += 1;
                path = dir.join(format!("{stem}-{number}{extension}"));
            }
            created => {
                created
                    .and_then(|mut file| file.write_all(bytes))
                    .with_context(|| format!("writing {}", path.display()))?;
                return Ok(path);
            }
        }
    }
}

/// Runs `program` on `path` and waits for it. The error says what went wrong, for the caller to print.
pub fn open_with(program: &str, path: &Path) -> Result<(), String> {
    match std::process::Command::new(program).arg(path).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("{program} exited {status}")),
        Err(error) => Err(format!("could not run {program}: {error}")),
    }
}

/// A path when `target` names one, else the newest session in the session directories whose id
/// starts with it. A prefix that names two sessions takes the newest and notes the matches on
/// stderr.
pub fn resolve(
    target: &str,
    session_dir: Option<&Path>,
    trust_override: Option<bool>,
) -> Result<PathBuf> {
    let target = target.trim();
    if target.is_empty() {
        anyhow::bail!(
            "name a session to share: a file path, or an id or id prefix; `frank share open LINK` opens a link instead"
        );
    }
    let looks_like_path =
        target.contains('/') || target.contains('\\') || target.ends_with(".jsonl");
    if looks_like_path {
        let path = PathBuf::from(target);
        if !path.exists() {
            frank_session::session::transcript_offload::refuse_moved(&path)?;
            anyhow::bail!("File not found: {}", path.display());
        }
        return Ok(path);
    }
    let setup = Setup::load(trust_override)?;
    let root = setup.sessions_root(session_dir)?;
    let project =
        frank_session::session::store::default_session_dir(&setup.cwd.to_string_lossy(), &root);
    // An explicit directory holds its sessions at the top; otherwise a session in this working
    // directory lives under the project directory, or the folders of its old paths that are symlinks
    // to it, and the root is searched too.
    let dirs: Vec<PathBuf> = match session_dir {
        Some(dir) => vec![dir.to_path_buf(), root.clone()],
        None => {
            let mut linked = frank_session::session::store::linked_session_dirs(&root, &project);
            linked.push(root);
            linked
        }
    };
    let found = dirs
        .iter()
        .find_map(|dir| SessionManager::find_by_id(dir, target));
    found.with_context(|| format!("no session starts with {target} in {}", project.display()))
}

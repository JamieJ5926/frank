//! Finds the pieces under the research roots: which folders and files are pieces. A folder listing is kept until the
//! folder's modified time changes, so an unchanged folder is not read again.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use super::Kind;
use super::text::words;

/// The main file names, in the order they win: a folder with one of them is a piece about that file.
const NAMED: [&str; 6] = [
    "report.md",
    "readme.md",
    "index.md",
    "summary.md",
    "findings.md",
    "notes.md",
];

const PICTURES: [&str; 7] = ["png", "jpg", "jpeg", "gif", "webp", "svg", "avif"];

/// Epoch milliseconds of `time`; a time before the epoch is 0.
pub fn ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| u64::try_from(since.as_millis()).ok())
        .unwrap_or(0)
}

/// The modified time of `path` in epoch milliseconds.
pub fn modified_ms(path: &Path) -> io::Result<u64> {
    Ok(ms(path.metadata()?.modified()?))
}

/// The lower-case extension of a file name, or the empty string.
fn extension(name: &str) -> String {
    name.rsplit_once('.')
        .map_or_else(String::new, |(_, ext)| ext.to_ascii_lowercase())
}

/// Whether a file name is a picture by its extension.
pub fn is_picture(name: &str) -> bool {
    PICTURES.contains(&extension(name).as_str())
}

fn is_md(name: &str) -> bool {
    extension(name) == "md"
}

/// Whether a file is an HTML page by its extension.
pub fn is_html(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html"))
}

/// A file or folder of a root, as the listing gives it. Hidden names and the comment store are left out.
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_file: bool,
    /// Whether the entry itself is a symlink, whatever it points at.
    pub is_link: bool,
}

/// The visible entries of `dir`, in the order the file system gives them.
pub fn entries(dir: &Path) -> io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name.starts_with('_') {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type()?;
        let is_link = kind.is_symlink();
        let (is_dir, is_file) = if is_link {
            (path.is_dir(), path.is_file())
        } else {
            (kind.is_dir(), kind.is_file())
        };
        if is_dir && name == "comments" {
            continue;
        }
        out.push(Entry {
            name,
            path,
            is_dir,
            is_file,
            is_link,
        });
    }
    Ok(out)
}

/// What a folder holds that decides its piece: the main file names, the markdown files with their sizes, and the first
/// picture. `mtime` is the folder's modified time when it was read.
#[derive(Debug, Clone, Default)]
pub struct Listing {
    pub mtime: u64,
    pub files: Vec<String>,
    pub mds: Vec<(String, u64)>,
    pub html: Vec<String>,
    pub pictures: Vec<String>,
    /// The first of `NAMED` the folder holds.
    pub named: Option<String>,
    /// The largest markdown file, the smaller name first on a tie.
    pub largest_md: Option<String>,
}

impl Listing {
    fn read(dir: &Path, mtime: u64) -> io::Result<Listing> {
        let mut files: Vec<Entry> = entries(dir)?
            .into_iter()
            .filter(|entry| entry.is_file)
            .collect();
        files.sort_by(|a, b| a.name.cmp(&b.name));
        let mut listing = Listing {
            mtime,
            ..Listing::default()
        };
        for entry in files {
            let ext = extension(&entry.name);
            if ext == "md" {
                let len = entry.path.metadata()?.len();
                listing.mds.push((entry.name.clone(), len));
            } else if ext == "html" {
                listing.html.push(entry.name.clone());
            } else if is_picture(&entry.name) {
                listing.pictures.push(entry.name.clone());
            }
            listing.files.push(entry.name);
        }
        listing.named = NAMED.iter().find_map(|want| {
            listing
                .files
                .iter()
                .find(|file| file.to_lowercase() == *want)
                .cloned()
        });
        listing.largest_md = listing
            .mds
            .iter()
            .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
            .map(|md| md.0.clone());
        Ok(listing)
    }
}

/// The listings of the last refresh, which a folder whose modified time has not changed keeps. A listing is shared, so
/// keeping one is a reference count and not a copy of its names.
pub struct Memo {
    old: Arc<HashMap<PathBuf, Arc<Listing>>>,
    pub fresh: HashMap<PathBuf, Arc<Listing>>,
}

impl Memo {
    pub fn new(old: Arc<HashMap<PathBuf, Arc<Listing>>>) -> Memo {
        Memo {
            old,
            fresh: HashMap::new(),
        }
    }

    /// The listing of `dir`: the kept one when its modified time has not changed, else one read now. A folder listed
    /// again in the same refresh is not statted again.
    fn listing(&mut self, dir: &Path) -> io::Result<Arc<Listing>> {
        if let Some(listing) = self.fresh.get(dir) {
            return Ok(Arc::clone(listing));
        }
        let mtime = modified_ms(dir)?;
        let listing = match self.old.get(dir) {
            Some(old) if old.mtime == mtime => Arc::clone(old),
            _ => Arc::new(Listing::read(dir, mtime)?),
        };
        self.fresh.insert(dir.to_path_buf(), Arc::clone(&listing));
        Ok(listing)
    }
}

/// Which kind of root a folder is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind {
    /// The shared research folder, `kb.dir`: its folders and files are pieces.
    Shared,
    /// The knowledge folder, the parent of the map when the map lies outside `kb.dir`: its markdown files and those one
    /// level down are pieces.
    Knowledge,
    /// A project's own notes folder.
    Own,
}

/// A folder pieces come from, and the project key its ids name.
#[derive(Debug, Clone, PartialEq)]
pub struct Root {
    pub kind: RootKind,
    pub dir: PathBuf,
    pub owner: String,
}

/// The canonical folders a piece must not be taken from twice: the shared folder, the knowledge folder and the map.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Guard {
    pub shared: Option<PathBuf>,
    pub knowledge: Option<PathBuf>,
    pub map: Option<PathBuf>,
}

impl Guard {
    /// Whether the canonical `path` is, holds or lies in the shared folder (or the knowledge folder too, when `knowledge`
    /// is set).
    pub fn clashes(&self, path: &Path, knowledge: bool) -> bool {
        self.shared
            .iter()
            .chain(self.knowledge.iter().filter(|_| knowledge))
            .any(|root| path.starts_with(root) || root.starts_with(path))
    }

    /// Whether the child `name` at `path`, in the folder whose canonical form is `folder`, is the map file.
    pub fn is_map(&self, folder: &Path, name: &str, path: &Path) -> bool {
        match &self.map {
            Some(map) => *map == canon_in(folder, name, path),
            None => false,
        }
    }
}

/// The canonical form of `path`. A path that cannot be resolved compares as it is written.
pub fn canon(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The canonical form of `path`, a child named `name` of the folder whose canonical form is `folder`. Only a symlink is
/// resolved on the file system: any other child lies where its folder does, so it is not resolved again.
fn canon_in(folder: &Path, name: &str, path: &Path) -> PathBuf {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_symlink() => folder.join(name),
        _ => canon(path),
    }
}

/// Whether `path`, with every symlink in it resolved, lies under `root` (itself resolved). A path that cannot be
/// resolved is not inside.
pub fn inside(root: &Path, path: &Path) -> bool {
    match (fs::canonicalize(root), fs::canonicalize(path)) {
        (Ok(root), Ok(path)) => path.starts_with(root),
        _ => false,
    }
}

/// A piece before it is read: where its main file is and the id it takes.
pub struct Cand {
    /// The id's part after `<owner>.`.
    pub tail: String,
    pub owner: String,
    /// The project it shows under, when its root decides it (an own notes folder does).
    pub project: Option<String>,
    pub kind: Kind,
    /// The folder or file name, for citations, dates and titles.
    pub name: String,
    /// The root folder the piece is in: its comments and the files it may open.
    pub root: PathBuf,
    /// The folder the piece's files are in (a single-file piece: the folder holding the file).
    pub folder: PathBuf,
    pub main: PathBuf,
    pub single: bool,
    /// The first picture of the folder, a name inside it.
    pub picture: Option<String>,
    pub knowledge: bool,
    /// The folder's modified time for a folder piece, 0 for a single file.
    pub folder_mtime: u64,
    /// Whether the piece is a markdown file straight in a project's own notes folder: a note about the project itself.
    pub about: bool,
    /// Whether the root's entry the piece comes from is a symlink, so its main file may lie outside the root.
    pub linked: bool,
}

/// Every piece the roots give, into `cands`. A folder or file that cannot be read goes into `problems`.
pub fn scan(
    roots: &[Root],
    guard: &Guard,
    memo: &mut Memo,
    cands: &mut Vec<Cand>,
    problems: &mut Vec<String>,
) {
    for root in roots {
        let listed = match entries(&root.dir) {
            Ok(listed) => listed,
            Err(error) => {
                problems.push(format!(
                    "could not read the folder {}: {error}",
                    root.dir.display()
                ));
                continue;
            }
        };
        let root_canon = canon(&root.dir);
        for entry in &listed {
            if let Err(error) = scan_entry(root, &root_canon, guard, memo, entry, cands) {
                problems.push(format!("could not read {}: {error}", entry.path.display()));
            }
        }
    }
}

/// Scans one entry of `root`, whose canonical form is `root_canon`, into `cands`.
fn scan_entry(
    root: &Root,
    root_canon: &Path,
    guard: &Guard,
    memo: &mut Memo,
    entry: &Entry,
    cands: &mut Vec<Cand>,
) -> io::Result<()> {
    match root.kind {
        RootKind::Shared => {
            if entry.is_dir {
                let listing = memo.listing(&entry.path)?;
                if let Some(named) = main_name(&listing, true) {
                    cands.push(folder_cand(
                        root,
                        &entry.path,
                        &listing,
                        &named,
                        None,
                        entry.is_link,
                    ));
                }
            } else if is_piece_file(&entry.name)
                && !guard.is_map(root_canon, &entry.name, &entry.path)
            {
                cands.push(file_cand(
                    root,
                    &root.dir,
                    &entry.name,
                    None,
                    false,
                    entry.name.clone(),
                    entry.is_link,
                ));
            }
        }
        RootKind::Own => {
            let project = Some(root.owner.clone());
            if entry.is_dir {
                let folder = canon_in(root_canon, &entry.name, &entry.path);
                if guard.clashes(&folder, true) {
                    return Ok(());
                }
                let listing = memo.listing(&entry.path)?;
                match main_name(&listing, false) {
                    Some(named) => {
                        cands.push(folder_cand(
                            root,
                            &entry.path,
                            &listing,
                            &named,
                            project,
                            entry.is_link,
                        ));
                    }
                    None => {
                        for (md, _) in &listing.mds {
                            if !guard.is_map(&folder, md, &entry.path.join(md)) {
                                cands.push(file_cand(
                                    root,
                                    &entry.path,
                                    md,
                                    project.clone(),
                                    false,
                                    format!("{}.{}", entry.name, md),
                                    entry.is_link,
                                ));
                            }
                        }
                    }
                }
            } else if is_md(&entry.name)
                && !guard.is_map(root_canon, &entry.name, &entry.path)
            {
                cands.push(Cand {
                    about: true,
                    ..file_cand(
                        root,
                        &root.dir,
                        &entry.name,
                        project,
                        false,
                        entry.name.clone(),
                        entry.is_link,
                    )
                });
            }
        }
        RootKind::Knowledge => {
            if entry.is_dir {
                let folder = canon_in(root_canon, &entry.name, &entry.path);
                if guard.clashes(&folder, false) {
                    return Ok(());
                }
                let listing = memo.listing(&entry.path)?;
                for (md, _) in &listing.mds {
                    if !guard.is_map(&folder, md, &entry.path.join(md)) {
                        cands.push(file_cand(
                            root,
                            &entry.path,
                            md,
                            None,
                            true,
                            format!("knowledge.{}.{}", entry.name, md),
                            entry.is_link,
                        ));
                    }
                }
            } else if is_md(&entry.name)
                && !guard.is_map(root_canon, &entry.name, &entry.path)
            {
                cands.push(file_cand(
                    root,
                    &root.dir,
                    &entry.name,
                    None,
                    true,
                    format!("knowledge.{}", entry.name),
                    entry.is_link,
                ));
            }
        }
    }
    Ok(())
}

/// The main file of a folder: a named one first; a shared folder then takes its largest markdown file, else its
/// `index.html`, else its first HTML page. An own notes folder has only a named main file.
fn main_name(listing: &Listing, shared: bool) -> Option<String> {
    if let Some(named) = &listing.named {
        return Some(named.clone());
    }
    if !shared {
        return None;
    }
    listing
        .largest_md
        .clone()
        .or_else(|| {
            listing
                .html
                .iter()
                .find(|html| html.eq_ignore_ascii_case("index.html"))
                .cloned()
        })
        .or_else(|| listing.html.first().cloned())
}

fn is_piece_file(name: &str) -> bool {
    is_md(name) || extension(name) == "html"
}

/// A folder piece whose main file is `named` in it. Its kind is a mockup for an HTML main file, or when `mock` is a word
/// of its name and the folder holds an HTML page.
fn folder_cand(
    root: &Root,
    folder: &Path,
    listing: &Listing,
    named: &str,
    project: Option<String>,
    linked: bool,
) -> Cand {
    let main = folder.join(named);
    let name = folder
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let mock = words(&name).iter().any(|word| word == "mock") && !listing.html.is_empty();
    let kind = if is_html(&main) || mock {
        Kind::Mockup
    } else {
        Kind::Research
    };
    Cand {
        tail: name.clone(),
        owner: root.owner.clone(),
        project,
        kind,
        name,
        root: root.dir.clone(),
        folder: folder.to_path_buf(),
        main,
        single: false,
        picture: listing.pictures.first().cloned(),
        knowledge: false,
        folder_mtime: listing.mtime,
        about: false,
        linked,
    }
}

/// A single-file piece: a markdown note, or an HTML mockup.
fn file_cand(
    root: &Root,
    folder: &Path,
    file: &str,
    project: Option<String>,
    knowledge: bool,
    tail: String,
    linked: bool,
) -> Cand {
    let main = folder.join(file);
    let kind = if is_html(&main) {
        Kind::Mockup
    } else {
        Kind::Note
    };
    Cand {
        tail,
        owner: root.owner.clone(),
        project,
        kind,
        name: file.to_owned(),
        root: root.dir.clone(),
        folder: folder.to_path_buf(),
        main,
        single: true,
        picture: None,
        knowledge,
        folder_mtime: 0,
        about: false,
        linked,
    }
}

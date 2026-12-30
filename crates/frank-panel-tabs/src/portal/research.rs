//! The research pieces: the notes the research folder, the knowledge folder and each project's own notes folder hold, as
//! posts. `Layout::load` reads the roots, `Index::refresh` keeps the pieces current and the functions below serve them.

mod map;
mod read;
mod scan;
mod text;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use frank_settings::kb::KbSettings;
use frank_settings::session_search::SessionSearchSettings;

use map::Map;
use read::Read;
use scan::{
    Cand, Guard, Listing, Memo, Root, RootKind, canon, entries, inside, is_html, modified_ms, ms,
};
use text::{core, map_tokens, mask, norm, plain, words};

/// The owner part of a shared piece's id when `kb.dir` lies in no project. A project key is a folder's name, which
/// never holds `/`, so no project can take this owner; the id stays the same whatever projects exist. Such a piece
/// shows under the project its front matter or name gives, else under none.
const SHARED_OWNER: &str = "shared/";

/// A project as the pieces need it.
#[derive(Debug, Clone, PartialEq)]
pub struct Known {
    pub key: String,
    pub name: String,
    /// Every folder of the project.
    pub folders: Vec<PathBuf>,
    /// The project's own notes folder, when it has one.
    pub notes: Option<PathBuf>,
}

/// Where the pieces come from: the shared folder (`kb.dir`), the knowledge folder, each own notes folder, and the
/// account labels to hide. Built by `load` from the settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    agent_dir: PathBuf,
    archive: Option<String>,
    busy_ms: u32,
    kb_set: bool,
    known: Vec<Known>,
    labels: Vec<String>,
    map: Option<PathBuf>,
    roots: Vec<Root>,
    guard: Guard,
}

impl Layout {
    /// The layout the settings and the projects give. `kb.dir` is read from the global settings file alone, so no
    /// project file can move the shared folder; a relative `kb.dir` or `kb.map` is taken from the agent folder or the
    /// shared folder.
    pub fn load(agent_dir: &Path, known: Vec<Known>) -> anyhow::Result<Layout> {
        let loaded =
            frank_settings::load(&agent_dir.join(frank_settings::FILE), Path::new(""), false)?;
        let settings = &loaded.settings;
        let kb = settings.get::<KbSettings>();
        let search = settings.get::<SessionSearchSettings>();
        let dir_text = kb.dir.trim();
        let shared_dir = if dir_text.is_empty() {
            None
        } else {
            Some(resolve(dir_text, agent_dir)?)
        };
        let map = match &shared_dir {
            Some(dir) if !kb.map.trim().is_empty() => Some(resolve(kb.map.trim(), dir)?),
            _ => None,
        };
        let knowledge = match (&shared_dir, &map) {
            (Some(dir), Some(map)) if !map.starts_with(dir) => map.parent().map(Path::to_path_buf),
            _ => None,
        };
        let labels = match frank_archive::accounts::load(
            agent_dir,
            frank_archive::accounts::auth_dir(settings.auth_dir.as_deref()),
        ) {
            Ok(loaded) => loaded
                .file
                .accounts
                .iter()
                .map(|account| account.label.clone())
                .filter(|label| label.chars().any(|c| c.is_ascii_digit()))
                .collect(),
            Err(_) => Vec::new(),
        };
        let guard = Guard {
            shared: shared_dir.as_deref().map(canon),
            knowledge: knowledge.as_deref().map(canon),
            map: map.as_deref().map(canon),
        };
        let owner_of = |dir: &Path| {
            known
                .iter()
                .find(|project| project.folders.iter().any(|folder| dir.starts_with(folder)))
                .map_or_else(|| SHARED_OWNER.to_owned(), |project| project.key.clone())
        };
        let mut roots = Vec::new();
        if let Some(dir) = &shared_dir {
            let owner = owner_of(dir);
            roots.push(Root {
                kind: RootKind::Shared,
                dir: dir.clone(),
                owner: owner.clone(),
            });
            if let Some(folder) = &knowledge {
                roots.push(Root {
                    kind: RootKind::Knowledge,
                    dir: folder.clone(),
                    owner,
                });
            }
        }
        for project in &known {
            if let Some(notes) = &project.notes {
                if guard.shared.as_ref() != Some(&canon(notes)) {
                    roots.push(Root {
                        kind: RootKind::Own,
                        dir: notes.clone(),
                        owner: project.key.clone(),
                    });
                }
            }
        }
        Ok(Layout {
            agent_dir: agent_dir.to_path_buf(),
            archive: search.archive_path.clone(),
            busy_ms: search.archive_read_busy_timeout_ms,
            kb_set: shared_dir.is_some(),
            known,
            labels,
            map,
            roots,
            guard,
        })
    }

    /// Whether there is nothing to show: no shared folder and no project with notes.
    pub fn off(&self) -> bool {
        !self.kb_set && self.known.iter().all(|project| project.notes.is_none())
    }
}

/// `text` as a path: `~` is the home folder, and a relative path is taken from `base`.
fn resolve(text: &str, base: &Path) -> anyhow::Result<PathBuf> {
    let path = match Path::new(text).strip_prefix("~") {
        Ok(rest) => PathBuf::from(
            std::env::var_os("HOME").context("HOME is not set, so ~ cannot be resolved")?,
        )
        .join(rest),
        Err(_) => PathBuf::from(text),
    };
    Ok(if path.is_relative() {
        base.join(path)
    } else {
        path
    })
}

/// What a piece is: a research note, a mockup (an HTML page), or a note (a markdown file on its own).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Research,
    Mockup,
    Note,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Research => "research",
            Kind::Mockup => "mockup",
            Kind::Note => "note",
        }
    }
}

/// One research piece, as the pages show it.
#[derive(Debug, Clone, PartialEq)]
pub struct Piece {
    /// `r:<owner key>.<name>`, with the characters outside `A-Za-z0-9._-` written as `_` and two hex digits.
    pub id: String,
    /// The project key the piece shows under.
    pub project: String,
    pub kind: Kind,
    pub title: String,
    /// The readable folder or file title, kept when the piece's title is generic so it can stand in when no linked
    /// job goal names the piece.
    pub fallback: Option<String>,
    pub answer: String,
    pub topic: Option<String>,
    /// The front matter's `lane`, when it names one.
    pub lane: Option<String>,
    /// `YYYY-MM-DD`.
    pub date: String,
    /// Epoch milliseconds.
    pub at: u64,
    /// The first picture of the piece's folder, a name inside it.
    pub picture: Option<String>,
    /// The root folder the piece is in.
    pub root: PathBuf,
    /// The folder the piece's files are in.
    pub folder: PathBuf,
    /// The main file.
    pub main: PathBuf,
    /// Whether the piece is one file on its own.
    pub single: bool,
    /// Whether the piece is a note about the project itself: a markdown file straight in its own notes folder.
    pub about: bool,
}

impl Piece {
    /// The path a search document must lie under for it to belong to this piece.
    fn scope(&self) -> &Path {
        if self.single {
            &self.main
        } else {
            &self.folder
        }
    }
}

/// The file-system stamp a piece was read at: its folder's modified time, its main file's modified time and length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    folder: u64,
    main: u64,
    len: u64,
}

/// What one refresh did: whether a piece or a piece's text changed, and the problems it found for the first time.
pub struct Refresh {
    pub changed: bool,
    pub problems: Vec<String>,
}

/// The pieces, sorted newest first, and what each refresh last read. The heavy parts are shared, so a copy of an index
/// (the panel makes one before each refresh) is a few reference counts, and a refresh that changes nothing keeps them.
#[derive(Debug, Clone, Default)]
pub struct Index {
    pieces: Arc<Vec<Piece>>,
    by_id: Arc<HashMap<String, usize>>,
    layout: Option<Layout>,
    listings: Arc<HashMap<PathBuf, Arc<Listing>>>,
    reads: Arc<HashMap<PathBuf, (Stamp, Read)>>,
    map: Option<Arc<Map>>,
    reported: BTreeSet<String>,
}

/// The folders the pieces come from, each resolved, with its place among the layout's roots. Many files are asked about
/// against one of these, so no folder is resolved again for each file.
pub struct Folders(Vec<(PathBuf, usize)>);

impl Folders {
    /// Whether `Index::opened` gives a piece for `path`: it is a visible Markdown file under one of the folders.
    pub fn opens(&self, path: &Path) -> bool {
        markdown_file(path).is_some_and(|file| self.holding(&file).is_some())
    }

    /// The deepest folder that holds the resolved `file`, with its root's place. `None` when no folder holds it, or when
    /// a name below that folder is hidden.
    fn holding(&self, file: &Path) -> Option<(&Path, usize)> {
        let (dir, at) = self
            .0
            .iter()
            .filter(|(dir, _)| file.starts_with(dir))
            .max_by_key(|(dir, _)| dir.components().count())?;
        let below = file.strip_prefix(dir).ok()?;
        (!hidden(below)).then_some((dir.as_path(), *at))
    }
}

/// `path` resolved, when it is a regular Markdown file.
fn markdown_file(path: &Path) -> Option<PathBuf> {
    let file = fs::canonicalize(path).ok()?;
    (file.is_file() && is_markdown(&file)).then_some(file)
}

impl Index {
    pub fn pieces(&self) -> &[Piece] {
        self.pieces.as_slice()
    }

    pub fn get(&self, id: &str) -> Option<&Piece> {
        self.by_id.get(id).map(|&at| &self.pieces[at])
    }

    /// The layout the last refresh used.
    pub fn layout(&self) -> Option<&Layout> {
        self.layout.as_ref()
    }

    /// The map topic the words of `text` point at, when the map's word score reaches its threshold.
    pub fn topic_of(&self, text: &str) -> Option<String> {
        self.map
            .as_deref()
            .and_then(|map| map.topic_of_text(text))
    }

    /// The folders the pieces come from, as they resolve now. A folder that does not resolve is left out.
    pub fn folders(&self) -> Folders {
        Folders(
            self.layout
                .iter()
                .flat_map(|layout| &layout.roots)
                .enumerate()
                .filter_map(|(at, root)| Some((fs::canonicalize(&root.dir).ok()?, at)))
                .collect(),
        )
    }

    /// The piece a Markdown file opens as. A file that is the main file of an indexed piece opens as that piece. Any
    /// other file under a root opens as a piece made from it, in the deepest root that holds it: a note of an own notes
    /// folder, else a research piece. A made piece is not in the index, so the research list does not change. `None`
    /// when the path is not a visible Markdown file under a root.
    pub fn opened(&self, path: &Path) -> Option<Piece> {
        let layout = self.layout.as_ref()?;
        let file = markdown_file(path)?;
        let folders = self.folders();
        let (dir, at) = folders.holding(&file)?;
        let root = &layout.roots[at];
        let below = file.strip_prefix(dir).ok()?;
        if let Some(piece) = self.pieces.iter().find(|piece| {
            piece.main.file_name() == file.file_name()
                && fs::canonicalize(&piece.main).is_ok_and(|main| main == file)
        }) {
            return Some(piece.clone());
        }
        let rel = below
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let mut id = format!("r:{}", escape(&format!("{}.{rel}", root.owner)));
        while self.by_id.contains_key(&id) {
            id.push_str("_2eopen");
        }
        let stem = file.file_stem().map_or_else(String::new, |stem| {
            stem.to_string_lossy().replace(['-', '_'], " ")
        });
        let mut letters = stem.chars();
        let title = letters
            .next()
            .map_or_else(String::new, |first| first.to_uppercase().chain(letters).collect());
        let (kind, project) = if root.kind == RootKind::Own {
            (Kind::Note, root.owner.clone())
        } else if root.owner.as_str() == SHARED_OWNER {
            (Kind::Research, String::new())
        } else {
            (Kind::Research, root.owner.clone())
        };
        Some(Piece {
            id,
            project,
            kind,
            title,
            fallback: None,
            answer: String::new(),
            topic: None,
            lane: None,
            date: String::new(),
            at: modified_ms(&file).unwrap_or(0),
            picture: None,
            root: dir.to_path_buf(),
            folder: file.parent()?.to_path_buf(),
            main: file,
            single: true,
            about: false,
        })
    }

    /// Brings the pieces up to date with the disk. A folder that did not change keeps its listing, and a main file
    /// whose stamp did not change keeps its read. When no candidate, stamp, layout or map changed, the pieces stay as
    /// they are and nothing is built again.
    pub fn refresh(&mut self, layout: &Layout) -> Refresh {
        let mut problems = Vec::new();
        let map = layout
            .map
            .as_deref()
            .and_then(|path| load_map(path, self.map.as_ref(), &mut problems));
        let mut memo = Memo::new(Arc::clone(&self.listings));
        let mut cands = Vec::new();
        scan::scan(
            &layout.roots,
            &layout.guard,
            &mut memo,
            &mut cands,
            &mut problems,
        );
        self.listings = Arc::new(memo.fresh);
        let mut sources = Vec::new();
        for cand in cands {
            let lstat = cand.main.symlink_metadata();
            let plain = !cand.linked && lstat.as_ref().is_ok_and(|meta| !meta.is_symlink());
            if !plain && !inside(&cand.root, &cand.main) {
                problems.push(format!(
                    "{} is not in the research folder {}, so it is not shown",
                    cand.main.display(),
                    cand.root.display()
                ));
                continue;
            }
            match stamp_of(&cand, lstat) {
                Ok(stamp) => sources.push((cand, stamp)),
                Err(error) => {
                    problems.push(format!("could not read {}: {error}", cand.main.display()));
                }
            }
        }
        let same_map = match (&self.map, &map) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        };
        let unchanged = same_map
            && self.layout.as_ref() == Some(layout)
            && sources.len() == self.reads.len()
            && sources.iter().all(|(cand, stamp)| {
                self.reads
                    .get(&cand.main)
                    .is_some_and(|(old, _)| old == stamp)
            });
        let changed = !unchanged && self.rebuild(layout, sources, map, &mut problems);
        let problems = problems
            .into_iter()
            .filter(|problem| self.reported.insert(problem.clone()))
            .collect();
        Refresh { changed, problems }
    }

    /// Builds the pieces from the candidates that passed, reading each main file whose stamp changed, and keeps them with
    /// their reads. Returns whether the pieces changed.
    fn rebuild(
        &mut self,
        layout: &Layout,
        sources: Vec<(Cand, Stamp)>,
        map: Option<Arc<Map>>,
        problems: &mut Vec<String>,
    ) -> bool {
        let mut reads = HashMap::new();
        let mut pieces = Vec::new();
        let mut ids = HashSet::new();
        for (cand, stamp) in sources {
            let read = match self.reads.get(&cand.main) {
                Some((old, read)) if *old == stamp => read.clone(),
                _ => match read::read(&cand.main, &cand.name, is_html(&cand.main), stamp.main) {
                    Ok(read) => read,
                    Err(error) => {
                        problems.push(format!("could not read {}: {error}", cand.main.display()));
                        continue;
                    }
                },
            };
            let id = format!("r:{}", escape(&format!("{}.{}", cand.owner, cand.tail)));
            let main = cand.main.clone();
            if ids.insert(id.clone()) {
                pieces.push(finish(cand, &read, id, layout, map.as_deref()));
            } else {
                problems.push(format!(
                    "{} has the id {id} of another piece, so it is not shown",
                    main.display()
                ));
            }
            reads.insert(main, (stamp, read));
        }
        pieces.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.id.cmp(&b.id)));
        let by_id: HashMap<String, usize> = pieces
            .iter()
            .enumerate()
            .map(|(at, piece)| (piece.id.clone(), at))
            .collect();
        let changed = pieces != *self.pieces;
        self.pieces = Arc::new(pieces);
        self.by_id = Arc::new(by_id);
        self.reads = Arc::new(reads);
        self.map = map;
        self.layout = Some(layout.clone());
        changed
    }

    /// The ids of the pieces whose comment file exists, from the comments folder of every root. A missing folder has
    /// none.
    pub fn comment_ids(&self) -> io::Result<BTreeSet<String>> {
        let mut ids = BTreeSet::new();
        let Some(layout) = &self.layout else {
            return Ok(ids);
        };
        let mut seen = HashSet::new();
        for root in &layout.roots {
            let dir = root.dir.join("comments");
            if !seen.insert(dir.clone()) {
                continue;
            }
            let listed = match fs::read_dir(&dir) {
                Ok(listed) => listed,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            for entry in listed {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if let Some(stem) = name.strip_suffix(".jsonl") {
                    ids.insert(format!("r:{stem}"));
                }
            }
        }
        Ok(ids)
    }
}

/// The stamp a candidate's main file has now. A main file that is not a symlink has the metadata its `lstat` gave; a
/// symlink's target is read by following it.
fn stamp_of(cand: &Cand, lstat: io::Result<fs::Metadata>) -> io::Result<Stamp> {
    let meta = match lstat {
        Ok(meta) if !meta.is_symlink() => meta,
        _ => cand.main.metadata()?,
    };
    Ok(Stamp {
        folder: cand.folder_mtime,
        main: ms(meta.modified()?),
        len: meta.len(),
    })
}

/// The map read at `path`, or the cached one when its modified time did not change. A map that cannot be read is
/// reported and has no topics.
fn load_map(
    path: &Path,
    cached: Option<&Arc<Map>>,
    problems: &mut Vec<String>,
) -> Option<Arc<Map>> {
    let modified = match modified_ms(path) {
        Ok(modified) => modified,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            problems.push(format!(
                "could not read the map {}: {error}",
                path.display()
            ));
            return None;
        }
    };
    if let Some(map) = cached.filter(|map| map.modified == modified) {
        return Some(Arc::clone(map));
    }
    match fs::read(path) {
        Ok(bytes) => Some(Arc::new(Map::parse(
            &String::from_utf8_lossy(&bytes),
            modified,
        ))),
        Err(error) => {
            problems.push(format!(
                "could not read the map {}: {error}",
                path.display()
            ));
            None
        }
    }
}

/// `text` with every byte outside `A-Za-z0-9._-` written as `_` and its two hex digits.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("_{byte:02x}"));
        }
    }
    out
}

/// A candidate read into a piece: its project, its topic, its title and answer with the account labels hidden.
fn finish(cand: Cand, read: &Read, id: String, layout: &Layout, map: Option<&Map>) -> Piece {
    let project = project_of(&cand, read, &layout.known);
    let topic = map.and_then(|map| {
        let folder = cand.folder.file_name().and_then(|name| name.to_str());
        map.topic(
            &cand.name,
            read.front_topic.as_deref(),
            if cand.knowledge { folder } else { None },
        )
    });
    Piece {
        id,
        project,
        kind: cand.kind,
        title: hide_labels(&read.title, &layout.labels),
        fallback: generic(&read.title).then(|| hide_labels(&read.name_title, &layout.labels)),
        answer: hide_labels(&read.answer, &layout.labels),
        topic,
        lane: read.front_lane.clone(),
        date: read.date.clone(),
        at: read.at,
        picture: cand.picture,
        root: cand.root,
        folder: cand.folder,
        main: cand.main,
        single: cand.single,
        about: cand.about,
    }
}

/// The project a piece shows under: its own notes' project; else the front matter's project when that is a known key or
/// name; else the known project whose key or name is whole words in the piece's name (the longest key wins); else the
/// owner, or none for a shared piece of a folder in no project.
fn project_of(cand: &Cand, read: &Read, known: &[Known]) -> String {
    if let Some(project) = &cand.project {
        return project.clone();
    }
    if let Some(front) = &read.front_project {
        if let Some(project) = known
            .iter()
            .find(|project| project.key == *front || project.name.eq_ignore_ascii_case(front))
        {
            return project.key.clone();
        }
    }
    let name = format!(" {} ", norm(&cand.name));
    known
        .iter()
        .filter(|project| {
            let key = norm(&project.key);
            let title = norm(&project.name);
            (!key.is_empty() && name.contains(&format!(" {key} ")))
                || (!title.is_empty() && name.contains(&format!(" {title} ")))
        })
        .max_by_key(|project| project.key.len())
        .map_or_else(
            || {
                if cand.owner.as_str() == SHARED_OWNER {
                    String::new()
                } else {
                    cand.owner.clone()
                }
            },
            |project| project.key.clone(),
        )
}

/// `text` with each whole word that is an account label replaced by `an account`.
fn hide_labels(text: &str, labels: &[String]) -> String {
    if labels.is_empty() {
        return text.to_owned();
    }
    map_tokens(text, |token| {
        let core = core(token);
        labels
            .iter()
            .any(|label| label.as_str() == core)
            .then(|| token.replacen(core, "an account", 1))
    })
}

/// Whether `text` is a generic heading (`Report`, `Question and answer`, ...).
pub fn generic(text: &str) -> bool {
    text::generic(text)
}

/// The documents of the archive that hold every word of `text`, under any root of the layout. An archive that cannot be
/// opened holds none.
pub fn document_paths(layout: &Layout, text: &str) -> anyhow::Result<Vec<String>> {
    let Ok(conn) = frank_archive::session_archive::open_read_only(
        &layout.agent_dir,
        layout.archive.as_deref(),
        layout.busy_ms,
    ) else {
        return Ok(Vec::new());
    };
    let mut paths = Vec::new();
    for root in &layout.roots {
        paths.extend(frank_archive::session_archive::search::doc_paths_matching(
            &conn, text, &root.dir,
        )?);
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// The pieces that match `text`, in their order with the title and answer hits first. A piece matches when every word of
/// `text` starts a word of its title, answer or topic, or when one of `docs` lies under it. Empty `text` matches every
/// piece.
pub fn search<'a>(
    pieces: impl IntoIterator<Item = &'a Piece>,
    text: &str,
    docs: &[String],
) -> Vec<&'a Piece> {
    search_with(pieces, text, docs, &HashMap::new())
}

/// The pieces `search` matches, also matching each piece's extra effective title and topic from `extra` (by piece
/// id) as field hits, so title, answer and topic matches still come before doc matches.
pub fn search_with<'a>(
    pieces: impl IntoIterator<Item = &'a Piece>,
    text: &str,
    docs: &[String],
    extra: &HashMap<&str, (String, Option<String>)>,
) -> Vec<&'a Piece> {
    let wanted = words(text);
    let pieces: Vec<&Piece> = pieces.into_iter().collect();
    if wanted.is_empty() {
        return pieces;
    }
    let under: HashSet<&Path> = docs
        .iter()
        .flat_map(|doc| Path::new(doc).ancestors())
        .collect();
    let mut fields = Vec::new();
    let mut files = Vec::new();
    for piece in pieces {
        if field_hit(piece, &wanted, extra.get(piece.id.as_str())) {
            fields.push(piece);
        } else if under.contains(piece.scope()) {
            files.push(piece);
        }
    }
    fields.extend(files);
    fields
}

fn field_hit(
    piece: &Piece,
    wanted: &[String],
    extra: Option<&(String, Option<String>)>,
) -> bool {
    let mut haystack = words(&piece.title);
    haystack.extend(words(&piece.answer));
    if let Some(topic) = &piece.topic {
        haystack.extend(words(topic));
    }
    if let Some((title, topic)) = extra {
        haystack.extend(words(title));
        if let Some(topic) = topic {
            haystack.extend(words(topic));
        }
    }
    wanted
        .iter()
        .all(|word| haystack.iter().any(|have| have.starts_with(word.as_str())))
}

/// The file `relative` names under the piece's folder, when it is a regular file under the piece's root with no hidden
/// name, and no `comments` name, below the root. A link that leads out of the root is refused.
pub fn file(piece: &Piece, relative: &str) -> Option<PathBuf> {
    let root = fs::canonicalize(&piece.root).ok()?;
    let path = fs::canonicalize(piece.folder.join(relative)).ok()?;
    if !path.is_file() {
        return None;
    }
    let below = path.strip_prefix(&root).ok()?;
    (!hidden(below)).then_some(path)
}

/// Whether a path below a root walks through a hidden name or the comments store.
fn hidden(below: &Path) -> bool {
    below.components().any(|part| {
        matches!(part, Component::Normal(name) if name.to_string_lossy().starts_with('.') || name == "comments")
    })
}

/// Whether a path is a Markdown file by its extension.
fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
}

/// The content type of a file by its extension.
pub fn content_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "md" | "txt" | "tsv" | "csv" | "rs" | "toml" | "log" | "yaml" | "yml" | "py" | "sh"
        | "ts" | "xml" | "ini" | "cfg" | "conf" => "text/plain; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "avif" => "image/avif",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
}

/// What a piece's page lists: its pictures and its files, names relative to the piece's folder.
pub struct Page {
    pub pictures: Vec<String>,
    /// The main file first, then the rest in name order.
    pub files: Vec<String>,
}

/// The pictures and files of a piece: its folder and one level of subfolders, hidden names left out. A note about the
/// project, a single file that is not Markdown, or a Markdown file straight in the root it is in (not in a folder of
/// its own), has just its own file. A Markdown file in a folder of its own (a path opened from anywhere under a root)
/// lists the pictures and files beside it, without the other Markdown files.
pub fn page(piece: &Piece) -> io::Result<Page> {
    let own = piece
        .main
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    if piece.single && (piece.about || !is_markdown(&piece.main) || piece.folder == piece.root) {
        return Ok(Page {
            pictures: Vec::new(),
            files: vec![own],
        });
    }
    let mut names = Vec::new();
    for entry in entries(&piece.folder)?
        .into_iter()
        .filter(|entry| inside(&piece.root, &entry.path))
    {
        if entry.is_file {
            names.push(entry.name);
        } else if entry.is_dir {
            for inner in entries(&entry.path)?
                .into_iter()
                .filter(|inner| inner.is_file && inside(&piece.root, &inner.path))
            {
                names.push(format!("{}/{}", entry.name, inner.name));
            }
        }
    }
    let (mut pictures, mut files): (Vec<String>, Vec<String>) = names
        .into_iter()
        .filter(|name| !piece.single || !is_markdown(Path::new(name)))
        .partition(|name| scan::is_picture(name));
    if piece.single {
        files.push(own.clone());
    }
    files.sort_by(|a, b| (*a != own).cmp(&(*b != own)).then_with(|| a.cmp(b)));
    pictures.sort();
    Ok(Page { pictures, files })
}

/// The main file's text without its front matter, with the private values hidden. `None` for an HTML page.
pub fn text(piece: &Piece) -> io::Result<Option<String>> {
    if is_html(&piece.main) {
        return Ok(None);
    }
    let bytes = fs::read(&piece.main)?;
    Ok(Some(mask(read::body(&String::from_utf8_lossy(&bytes)))))
}

/// The paragraph of the main file that starts with the plain words of `part` (its heading, a newline, then the first 300
/// characters of the paragraph's plain words), as plain text with the private values hidden. The words of `part` when no
/// paragraph of the file starts with them or the file cannot be read.
pub fn paragraph(piece: &Piece, part: &str) -> Option<String> {
    let (heading, words_text) = part.split_once('\n').unwrap_or(("", part));
    let want = norm(words_text);
    if want.is_empty() {
        return None;
    }
    let found = if is_html(&piece.main) {
        None
    } else {
        fs::read(&piece.main).ok().and_then(|bytes| {
            let blocks = read::blocks(read::body(&String::from_utf8_lossy(&bytes)));
            read::paragraph_starting(&blocks, heading, &want)
        })
    };
    found
        .map(|para| mask(&plain(&para)))
        .or_else(|| Some(mask(&plain(words_text.trim()))))
}

/// The comment file of a piece: `comments/<id without r:>.jsonl` in the root folder the piece is in.
pub fn comments_path(piece: &Piece) -> PathBuf {
    piece
        .root
        .join("comments")
        .join(format!("{}.jsonl", piece.id.trim_start_matches("r:")))
}

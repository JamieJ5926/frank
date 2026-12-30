//! The projects the panel feed publishes. Every sidebar tab and the portal read the same table.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use frank_panel_wire::project::{
    colour_index, folder_hidden, hidden_folders, home_folder, lane_folder, note_projects,
    notes_found, parse_note_rows, plan_in, plan_is_parked, readable_name, stated_index_name,
};
use frank_panel_wire::{LaneInfo, ProjectInfo, SessionRowView};
use frank_settings::panel::PanelSettings;

use super::{PanelFeed, discover};

#[derive(Default)]
struct Node {
    folders: Vec<String>,
    lead: Option<String>,
    row_name: Option<String>,
    notes: Option<String>,
    index_name: Option<String>,
    parked: bool,
    repo: Option<PathBuf>,
    origin: Option<String>,
    chat_label: Option<String>,
    chat: Option<String>,
    machine: Option<String>,
    last_used: u64,
}

fn identity(folder: &str) -> (PathBuf, Option<String>) {
    let repo = frank_rpc::project::project_root(Path::new(folder));
    let origin = discover::origin_of(&repo);
    (repo, origin)
}

/// Filesystem lookups shared by all matches on one tick.
#[derive(Default)]
struct Paths {
    identities: HashMap<String, (PathBuf, Option<String>)>,
    canonical: HashMap<String, PathBuf>,
}

impl Paths {
    fn identity(&mut self, folder: &str) -> &(PathBuf, Option<String>) {
        self.identities
            .entry(folder.to_owned())
            .or_insert_with(|| identity(folder))
    }

    fn same(&mut self, a: &str, b: &str) -> bool {
        if Path::new(a) == Path::new(b) {
            return true;
        }
        for path in [a, b] {
            if !self.canonical.contains_key(path) {
                let resolved = Path::new(path)
                    .canonicalize()
                    .unwrap_or_else(|_| PathBuf::from(path));
                self.canonical.insert(path.to_owned(), resolved);
            }
        }
        self.canonical[a] == self.canonical[b]
    }
}

impl Node {
    fn add(&mut self, folder: &str) {
        if !self.folders.iter().any(|own| own == folder) {
            self.folders.push(folder.to_owned());
        }
    }

    fn matches_repo(&self, repo: &Path, origin: Option<&str>) -> bool {
        self.repo.as_deref() == Some(repo)
            || origin.is_some_and(|url| !url.is_empty() && self.origin.as_deref() == Some(url))
    }

    fn overlaps(&self, other: &Self, paths: &mut Paths) -> bool {
        other
            .repo
            .as_deref()
            .is_some_and(|repo| self.matches_repo(repo, other.origin.as_deref()))
            || self
                .notes
                .as_deref()
                .zip(other.notes.as_deref())
                .is_some_and(|(a, b)| paths.same(a, b))
            || self
                .folders
                .iter()
                .any(|a| other.folders.iter().any(|b| paths.same(a, b)))
    }

    fn priority(&self) -> (bool, bool, &str) {
        let folder = self.lead.as_ref().unwrap_or(&self.folders[0]);
        (
            self.lead.is_none(),
            self.repo.as_deref() != Some(Path::new(folder)),
            folder,
        )
    }

    fn merge(&mut self, other: Self) {
        for folder in other.folders {
            self.add(&folder);
        }
        self.lead = self.lead.take().or(other.lead);
        self.row_name = self.row_name.take().or(other.row_name);
        if self.notes.is_none() {
            self.parked = other.parked;
        }
        self.notes = self.notes.take().or(other.notes);
        self.index_name = self.index_name.take().or(other.index_name);
        self.repo = self.repo.take().or(other.repo);
        self.origin = self.origin.take().or(other.origin);
        self.chat = self.chat.take().or(other.chat);
        self.chat_label = self.chat_label.take().or(other.chat_label);
        self.machine = self.machine.take().or(other.machine);
        self.last_used = self.last_used.max(other.last_used);
    }
}

fn roots(
    lanes: &[LaneInfo],
    sessions: &[SessionRowView],
    configured: &[String],
    hidden: &[PathBuf],
) -> Vec<PathBuf> {
    // Only the folders of lanes and registered root chats name a projects folder; an ordinary chat never does.
    let parents = lanes
        .iter()
        .filter_map(|lane| home_folder(lanes, lane).or_else(|| lane_folder(lane)))
        .chain(
            sessions
                .iter()
                .filter(|session| session.root.is_some())
                .map(|session| session.project.as_str()),
        )
        .filter_map(|folder| Path::new(folder).parent().map(Path::to_owned));
    let configured = configured
        .iter()
        .filter_map(|entry| frank_fs::path_utils::expand_tilde(entry).ok());
    let mut roots: BTreeSet<_> = parents.chain(configured).collect();
    let temp = std::env::temp_dir();
    let real_temp = temp.canonicalize().unwrap_or_else(|_| temp.clone());
    let allowed = |root: &Path| {
        root != temp
            && root != real_temp
            && !root.to_string_lossy().starts_with('.')
            && root.file_name().is_some_and(|name| {
                !name.to_string_lossy().starts_with('.')
                    && !name.to_string_lossy().starts_with("lane-")
            })
            && !folder_hidden(hidden, &root.to_string_lossy())
    };
    roots.retain(|root| allowed(root) && root.canonicalize().map_or(true, |real| allowed(&real)));
    roots.into_iter().collect()
}

/// A folder held by several projects belongs to the deepest one. Only try git for a miss.
fn locate(nodes: &[Node], folder: &str, paths: &mut Paths) -> Option<usize> {
    nodes
        .iter()
        .enumerate()
        .flat_map(|(index, node)| {
            node.folders
                .iter()
                .filter(move |own| Path::new(folder).starts_with(own))
                .map(move |own| (Path::new(own).components().count(), index))
        })
        .max()
        .map(|(_, index)| index)
        .or_else(|| {
            let (repo, origin) = paths.identity(folder);
            nodes
                .iter()
                .position(|node| node.matches_repo(repo, origin.as_deref()))
        })
}

/// Only lanes and registered chats can introduce projects without a notes folder.
fn register<'a>(
    nodes: &'a mut Vec<Node>,
    folder: &str,
    paths: &mut Paths,
    plan_files: &[String],
) -> &'a mut Node {
    if let Some(index) = locate(nodes, folder, paths) {
        return &mut nodes[index];
    }
    let (repo, origin) = paths.identity(folder);
    let found = notes_found(Path::new(folder), plan_files);
    let (notes, index_name, parked) = found.map_or((None, None, false), |found| {
        let parked = found.plan.as_deref().is_some_and(plan_is_parked);
        (
            Some(found.dir.to_string_lossy().into_owned()),
            found.name,
            parked,
        )
    });
    nodes.push_mut(Node {
        folders: vec![folder.to_owned()],
        repo: Some(repo.clone()),
        origin: origin.clone(),
        index_name,
        notes,
        parked,
        ..Node::default()
    })
}

/// Follow all connections before discarding secondary origins or notes paths: either may
/// be the only link to a third checkout. The preferred node supplies each field first.
fn coalesce(mut nodes: Vec<Node>, paths: &mut Paths) -> Vec<Node> {
    let mut projects = Vec::new();
    while let Some(seed) = nodes.pop() {
        let mut group = vec![seed];
        let mut at = 0;
        while at < group.len() {
            let mut i = 0;
            while i < nodes.len() {
                if group[at].overlaps(&nodes[i], paths) {
                    group.push(nodes.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            at += 1;
        }
        group.sort_by(|a, b| a.priority().cmp(&b.priority()));
        if let Some(primary) = group.into_iter().reduce(|mut primary, other| {
            primary.merge(other);
            primary
        }) {
            projects.push(primary);
        }
    }
    projects
}

impl PanelFeed {
    pub(super) fn projects(
        &self,
        lanes: &[LaneInfo],
        sessions: &[SessionRowView],
    ) -> Option<Vec<ProjectInfo>> {
        let panel = self
            .settings
            .as_ref()
            .map(|settings| settings.get::<PanelSettings>());
        let rows = parse_note_rows(panel.map_or(&[][..], |panel| panel.notes.as_slice()));
        let hidden = hidden_folders(&rows);
        let noted = note_projects(&rows, |folder| Path::new(folder).is_dir());
        let plan_files = panel.map_or(&[][..], |panel| panel.plan_files.as_slice());
        let roots = panel.map_or_else(Vec::new, |panel| {
            roots(lanes, sessions, &panel.projects_folders, &hidden)
        });
        let mut paths = Paths::default();
        let mut nodes = Vec::new();
        for found in self.discover.scan(&roots, plan_files) {
            paths.identities.insert(
                found.folder.clone(),
                (found.repo.clone(), found.origin.clone()),
            );
            nodes.push(Node {
                folders: vec![found.folder],
                notes: found.notes,
                index_name: found.name,
                parked: found.parked,
                repo: Some(found.repo),
                origin: found.origin,
                ..Node::default()
            });
        }
        for group in &noted {
            // A row's notes folder counts only when it is there; a missing one leaves a discovered vault in place.
            let chosen = group
                .folders
                .iter()
                .find_map(|folder| {
                    rows.iter()
                        .filter(|row| row.folder == Path::new(folder))
                        .find_map(|row| row.notes.as_deref().map(Path::to_path_buf))
                })
                .filter(|notes| notes.is_dir());
            let row_notes = chosen
                .as_ref()
                .map(|notes| notes.to_string_lossy().into_owned());
            let row_index = chosen.as_deref().and_then(stated_index_name);
            let row_parked = chosen
                .as_deref()
                .and_then(|notes| plan_in(notes, plan_files))
                .is_some_and(|plan| plan_is_parked(&plan));
            let (repo, origin) = paths.identity(&group.folder);
            let row = Node {
                folders: group.folders.clone(),
                lead: Some(group.folder.clone()),
                row_name: group.name.clone(),
                notes: row_notes.clone(),
                index_name: row_index.clone(),
                parked: row_parked,
                repo: Some(repo.clone()),
                origin: origin.clone(),
                ..Node::default()
            };
            if let Some(node) = nodes
                .iter_mut()
                .find(|node| node.overlaps(&row, &mut paths))
            {
                // The first notes row joining a project sets its notes over the discovered ones, with that folder's
                // own index name and parked mark. A later row of the same project keeps the first row's choice.
                if node.lead.is_none()
                    && let Some(row_notes) = row_notes
                    && node.notes.as_deref() != Some(row_notes.as_str())
                {
                    node.notes = Some(row_notes);
                    node.index_name = row_index;
                    node.parked = row_parked;
                }
                node.merge(row);
                if let Some(at) = node.lead.as_ref().and_then(|lead| {
                    node.folders.iter().position(|folder| folder == lead)
                }) {
                    node.folders[..=at].rotate_right(1);
                }
            } else {
                nodes.push(row);
            }
        }
        let mut labels = HashMap::new();
        for session in sessions {
            if let Some(root) = &session.root
                && root.label != "main"
                && !folder_hidden(&hidden, &session.project)
            {
                labels.insert(session.id.as_str(), root.label.as_str());
            }
        }
        for lane in lanes {
            let own = lane_folder(lane).unwrap_or("");
            let home = home_folder(lanes, lane);
            let folder = home.unwrap_or(own);
            if folder.is_empty()
                || folder_hidden(&hidden, folder)
                || (folder != own && folder_hidden(&hidden, own))
            {
                continue;
            }
            let node = register(&mut nodes, folder, &mut paths, plan_files);
            node.add(folder);
            if folder != own {
                node.add(own);
            }
            if home.is_none() && lane.is_peer() && !lane.host.is_empty() && lane.host != "local" {
                node.machine = node.machine.take().or_else(|| Some(lane.host.clone()));
            }
            node.last_used = node
                .last_used
                .max(lane.started_ms.unwrap_or(0))
                .max(lane.settled_ms.unwrap_or(0));
            if node.chat_label.is_none() {
                node.chat_label = lane
                    .session
                    .as_deref()
                    .and_then(|id| labels.get(id))
                    .map(|label| (*label).to_owned());
            }
        }
        for session in sessions {
            let Some(root) = &session.root else { continue };
            // A registered chat keeps the project of its own folder, not its repository: a project already at that
            // folder or a notes project that holds it. A discovered project that only contains the folder does not take
            // the chat, so a chat opened in a subfolder stays its own project.
            let folder = session.project.as_str();
            if folder.is_empty() || folder_hidden(&hidden, folder) {
                continue;
            }
            // A project whose folder is the chat's own folder wins over a notes project that only holds it.
            let at = nodes
                .iter()
                .position(|node| node.folders.iter().any(|own| own == folder))
                .or_else(|| {
                    nodes.iter().position(|node| {
                        node.lead.is_some()
                            && node
                                .folders
                                .iter()
                                .any(|own| Path::new(folder).starts_with(own))
                    })
                })
                .unwrap_or_else(|| {
                    nodes.push(Node {
                        folders: vec![folder.to_owned()],
                        ..Node::default()
                    });
                    nodes.len() - 1
                });
            let node = &mut nodes[at];
            node.last_used = node.last_used.max(session.last_event_ms);
            if root.label != "main"
                && (node.chat.is_none() || Path::new(folder) == Path::new(&node.folders[0]))
            {
                node.chat = Some(session.id.clone());
                node.chat_label = Some(root.label.clone());
            }
        }
        // Include use of chat-only projects regardless of session order. Never register here.
        for session in sessions {
            if !session.project.is_empty()
                && !folder_hidden(&hidden, &session.project)
                && let Some(index) = locate(&nodes, &session.project, &mut paths)
            {
                nodes[index].last_used = nodes[index].last_used.max(session.last_event_ms);
            }
        }
        nodes.retain(|node| {
            !node
                .folders
                .iter()
                .any(|folder| folder_hidden(&hidden, folder))
        });
        let mut projects = coalesce(nodes, &mut paths);
        projects.sort_by_cached_key(|node| {
            let folder = &node.folders[0];
            let rank = noted
                .iter()
                .position(|group| group.folders.contains(folder))
                .unwrap_or(usize::MAX);
            (rank, Reverse(node.last_used), folder.clone())
        });
        let listed: BTreeSet<&str> = projects
            .iter()
            .map(|node| node.folders[0].as_str())
            .collect();
        let colours: Vec<_> = projects
            .iter()
            .map(|node| colour_index(&node.folders[0], &listed))
            .collect();
        (!projects.is_empty()).then(|| {
            projects
                .into_iter()
                .zip(colours)
                .map(|(node, colour)| {
                    let folder = node.lead.unwrap_or_else(|| node.folders[0].clone());
                    let name = node
                        .row_name
                        .or(node.index_name)
                        .or(node.chat_label)
                        .unwrap_or_else(|| readable_name(&folder));
                    let name = match &node.machine {
                        Some(machine) => format!("{name} ({machine})"),
                        None => name,
                    };
                    ProjectInfo {
                        folder,
                        folders: node.folders,
                        name,
                        colour,
                        chat: node.chat,
                        notes: node.notes,
                        parked: Some(node.parked),
                    }
                })
                .collect()
        })
    }
}

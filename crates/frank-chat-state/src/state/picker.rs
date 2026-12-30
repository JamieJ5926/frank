use std::collections::{HashMap, HashSet};

use anyhow::Result;
use tokio::task::JoinHandle;

use super::input::{SessionView, pick_list};
use super::*;
use frank_chat_remote::remote::{PreviewLine, SessionPreviewReply, SessionSearchReply};
/// The picker an overlay shows: the models for `/model`, the levels for `/thinking`, the sessions
/// for `/resume`, the user messages `/fork` branches from, the themes for `/theme`, and
/// the three choices `/tree` offers before it leaves messages behind, the profiles for `/profile`,
/// and the settled lanes and inbox items `/catchup` lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    Model,
    Thinking,
    Session,
    Fork,
    Login,
    Theme,
    BranchSummary,
    Profile,
    Daemon,
    History,
    Catchup,
}

/// Which sessions the `/resume` picker lists: this project's, or every project's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SessionScope {
    #[default]
    Current,
    All,
}

/// The order the `/resume` picker lists sessions in: by last modified, or by creation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SessionSort {
    #[default]
    Modified,
    Created,
}

/// What the `/tree` browser is waiting on. `Choose` shows the three summary choices; `Custom` reads
/// the summary instructions from the input box; `Label` reads the label for one entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeMove {
    Choose(String),
    Custom(String),
    Label(String),
}

/// One picker row: what is drawn, the text the query is matched against, whether it is the
/// settings' default model (pi's `· default` row), and whether it is the row the chat is on. The
/// current row stays listed under a query that matches nothing else.
#[derive(Debug, Clone)]
pub struct PickRow {
    pub item: SelectItem,
    pub search: String,
    pub default: bool,
    pub current: bool,
}

/// The daemon's body search answer for the `/resume` picker: the paths whose transcript holds
/// `query`, under the scope `all_projects` it ran under.
#[derive(Debug)]
pub struct BodyMatch {
    pub query: String,
    pub paths: HashSet<PathBuf>,
    /// Whether the daemon searched its message index or only the file metadata.
    pub indexed: bool,
    pub all_projects: bool,
}

/// The rename under way: the row being renamed, and the query the box held before the rename put
/// the row's name in it.
#[derive(Debug)]
pub struct RenameDraft {
    pub id: String,
    pub saved_query: String,
}

/// Separates a row id from a query in a preview's cache key. No session id holds it.
const KEY_SEP: char = '\u{1f}';

/// The key a preview is cached under: the row, and the query its hit reads when there is one.
pub fn preview_key(id: &str, query: Option<&str>) -> String {
    format!("{id}{KEY_SEP}{}", query.unwrap_or_default())
}

/// What the `/resume` picker holds beyond its rows: the body search, the preview, the rename and the
/// armed delete, and the job slots those run in. Each open clears the view with [`SessionPick::open`];
/// a job in flight keeps its slot and lands whenever it ends.
#[derive(Debug, Default)]
pub struct SessionPick {
    /// The daemon path each row id names, from the listings the rows were read from.
    pub paths: HashMap<String, PathBuf>,
    /// The last body search answer held.
    pub body: Option<BodyMatch>,
    /// Whether a body search is running, the scope it runs under, and the query the box moved to
    /// while it ran, which the next search sends.
    pub search_in_flight: bool,
    pub search_all: bool,
    pub pending_query: Option<String>,
    /// Whether the highlighted row's preview shows in the hint row.
    pub preview: bool,
    /// Each preview answered, by [`preview_key`].
    pub previews: HashMap<String, SessionPreviewReply>,
    /// The row a ctrl+d armed to delete, waiting for its confirmation.
    pub armed_delete: Option<String>,
    pub rename: Option<RenameDraft>,
    /// A message the hint row shows until the next key: a failed job, or a refused delete.
    pub notice: Option<String>,
    /// The job slots the picker's work runs in, polled by the app loop beside the switch. The
    /// preview's slot also holds the cache key its answer is stored under.
    pub search_job: Option<JoinHandle<Result<SessionSearchReply>>>,
    pub preview_job: Option<(String, JoinHandle<Result<SessionPreviewReply>>)>,
    pub rename_job: Option<JoinHandle<Result<String>>>,
    pub delete_job: Option<JoinHandle<Result<Vec<PathBuf>>>>,
}

impl SessionPick {
    /// Clears the view for a fresh open of the `/resume` picker. The jobs keep their slots.
    pub fn open(&mut self) {
        self.body = None;
        self.preview = false;
        self.previews.clear();
        self.armed_delete = None;
        self.rename = None;
        self.notice = None;
    }

    /// The query a preview reads a hit for: `query`, when the held body answer lists `path`.
    pub fn hit_query(&self, path: &Path, query: &str, all_projects: bool) -> Option<String> {
        let body = self.body.as_ref()?;
        (body.query == query && body.all_projects == all_projects && body.paths.contains(path))
            .then(|| query.to_owned())
    }

    /// The rows of `items` whose path the held body answer lists, in `items` order. Empty when the
    /// answer is for another query or scope.
    pub fn body_rows(&self, items: &[PickRow], query: &str, all_projects: bool) -> Vec<PickRow> {
        let Some(body) = self
            .body
            .as_ref()
            .filter(|body| body.query == query && body.all_projects == all_projects)
        else {
            return Vec::new();
        };
        items
            .iter()
            .filter(|row| {
                self.paths
                    .get(&row.item.value)
                    .is_some_and(|path| body.paths.contains(path))
            })
            .cloned()
            .collect()
    }
}

/// The hint row of the `/resume` picker: the rename or the armed delete while one is open, the
/// notice, the highlighted row's preview while it is on, and the picker's hint otherwise.
fn session_hint(
    list: &SelectList,
    items: &[PickRow],
    query: &str,
    pick: &SessionPick,
    texts: &frank_theme::chat_theme::Look,
    all_projects: bool,
) -> String {
    if pick.rename.is_some() {
        return texts.session_rename_hint.clone();
    }
    if let Some(id) = &pick.armed_delete {
        let name = items
            .iter()
            .find(|row| row.item.value == *id)
            .map_or("", |row| row.item.label.as_str());
        return texts.session_delete_hint.replace("{name}", name);
    }
    if let Some(notice) = &pick.notice {
        return notice.clone();
    }
    if pick.preview
        && let Some(row) = list.selected()
        && let Some(path) = pick.paths.get(&row.value)
    {
        let hit = pick.hit_query(path, query, all_projects);
        if let Some(reply) = pick.previews.get(&preview_key(&row.value, hit.as_deref())) {
            return preview_text(reply, texts);
        }
    }
    texts.pick_hint.clone()
}

/// The preview's hint text: the body hit's line when there is one, else the messages joined, else
/// the empty notice.
fn preview_text(reply: &SessionPreviewReply, texts: &frank_theme::chat_theme::Look) -> String {
    if let Some(hit) = &reply.hit {
        return preview_row(hit, texts);
    }
    if reply.lines.is_empty() {
        return texts.session_preview_empty.clone();
    }
    reply
        .lines
        .iter()
        .map(|line| preview_row(line, texts))
        .collect::<Vec<_>>()
        .join(&texts.session_preview_join)
}

fn preview_row(line: &PreviewLine, texts: &frank_theme::chat_theme::Look) -> String {
    texts
        .session_preview_row
        .replace("{role}", &line.role)
        .replace("{text}", &line.text)
}

impl Pick {
    /// The row a picker shows when its query matches nothing: the `noMatching*` theme text, as
    /// pi's empty list shows it for models and its thinking twin.
    pub(super) fn empty_label(
        self,
        texts: &frank_theme::chat_theme::Look,
        all_projects: bool,
        querying: bool,
    ) -> &str {
        match self {
            Pick::Model => &texts.no_matching_models,
            Pick::Thinking => &texts.no_matching_levels,
            Pick::Theme => &texts.no_matching_themes,
            Pick::Session if querying => &texts.no_matching_sessions,
            Pick::Session if all_projects => &texts.session_empty_all_text,
            Pick::Session => &texts.session_empty_text,
            Pick::Fork => &texts.session_fork_empty,
            Pick::Login => &texts.login_empty_text,
            Pick::BranchSummary => &texts.tree_summary_no_match,
            Pick::Profile => &texts.no_matching_profiles,
            Pick::Daemon => &texts.no_matching_daemon_choices,
            Pick::History => &texts.history_empty_text,
            Pick::Catchup => "nothing new",
        }
    }
}
impl ChatState {
    /// Borrows the input for a picker's query. A picker or `/settings` query in the box is dropped and
    /// a `/tree` prompt's text is set aside; the draft already aside stays.
    pub fn park_draft(&mut self) {
        if matches!(self.overlay, Overlay::Pick { .. } | Overlay::Settings(_)) {
            self.input.park_beneath();
            self.input.take();
        } else if self.tree_custom_pending() || self.tree_label_pending() {
            self.input.set_aside();
        } else {
            self.input.park();
        }
    }

    /// Opens a picker over `items`, showing the rows whose value matches `query`. The query is also the
    /// input's text, so the user sees what the picker filters on; the draft is set aside until the
    /// picker closes. `current` is the value the picker highlights while the query is empty.
    pub fn open_pick(
        &mut self,
        kind: Pick,
        items: Vec<PickRow>,
        query: String,
        current: String,
        max_visible: usize,
    ) {
        // One slot: a picker opened over another keeps the draft already aside.
        if self.input.parked.is_none() {
            self.input.park();
        }
        self.input.replace(vec![query.clone()], 0, 0);
        let list = pick_list(
            kind,
            &items,
            &query,
            if query.is_empty() { &current } else { "" },
            max_visible,
            &self.texts,
            SessionView {
                all_projects: self.session_scope == SessionScope::All,
                body: &[],
                searching: self.session_pick.search_in_flight,
            },
        );
        self.set_popup(Overlay::Pick {
            kind,
            list,
            query,
            current,
            items,
        });
    }

    /// Takes the open picker's query from the input after an edit, then refilters the rows. The
    /// thinking picker keeps the highlighted level while it stays in the rows, as pi's
    /// `ThinkingSelectorComponent.applyFilter` does. The model picker highlights the top row for a
    /// query and keeps the highlighted index, clamped, when the query is empty, as pi's
    /// `ModelSelectorComponent.filterModels` does.
    pub fn sync_pick(&mut self, max_visible: usize) {
        let Overlay::Pick {
            kind,
            list,
            query,
            items,
            ..
        } = &mut self.overlay
        else {
            return;
        };
        *query = self.input.lines()[0].clone();
        let kept_index = list.selected_index();
        let keep = match kind {
            Pick::Thinking | Pick::Theme => list.selected().map(|row| row.value.clone()),
            Pick::Model
            | Pick::Session
            | Pick::Fork
            | Pick::Login
            | Pick::BranchSummary
            | Pick::Profile
            | Pick::Daemon
            | Pick::History
            | Pick::Catchup => None,
        };
        let all_projects = self.session_scope == SessionScope::All;
        let body = if *kind == Pick::Session {
            self.session_pick.body_rows(items, query, all_projects)
        } else {
            Vec::new()
        };
        *list = pick_list(
            *kind,
            items,
            query,
            keep.as_deref().unwrap_or(""),
            max_visible,
            &self.texts,
            SessionView {
                all_projects,
                body: &body,
                searching: self.session_pick.search_in_flight,
            },
        );
        if matches!(
            *kind,
            Pick::Model | Pick::Session | Pick::Fork | Pick::History
        ) && query.is_empty()
        {
            list.select_nearest_row(kept_index);
        }
        self.refresh_session_hint();
    }

    /// Replaces the open picker's rows, keeping the highlighted value when it is still listed and
    /// the top row otherwise. The session picker uses it when its scope or sort changes.
    pub fn replace_pick_rows(&mut self, rows: Vec<PickRow>, max_visible: usize) {
        let Overlay::Pick {
            kind,
            list,
            query,
            items,
            ..
        } = &mut self.overlay
        else {
            return;
        };
        let keep = list.selected().map(|row| row.value.clone());
        *items = rows;
        let all_projects = self.session_scope == SessionScope::All;
        let body = if *kind == Pick::Session {
            self.session_pick.body_rows(items, query, all_projects)
        } else {
            Vec::new()
        };
        *list = pick_list(
            *kind,
            items,
            query,
            keep.as_deref().unwrap_or(""),
            max_visible,
            &self.texts,
            SessionView {
                all_projects,
                body: &body,
                searching: self.session_pick.search_in_flight,
            },
        );
        self.refresh_session_hint();
    }

    /// The open `/resume` picker's query, `None` when another picker or none is open.
    pub fn pick_query(&self) -> Option<&str> {
        match &self.overlay {
            Overlay::Pick {
                kind: Pick::Session,
                query,
                ..
            } => Some(query.as_str()),
            _ => None,
        }
    }

    /// The highlighted row of the open `/resume` picker, `None` when another picker or none is open.
    pub fn highlighted_session(&self) -> Option<&SelectItem> {
        let Overlay::Pick {
            kind: Pick::Session,
            list,
            ..
        } = &self.overlay
        else {
            return None;
        };
        list.selected()
    }

    /// The highlighted `/resume` row's id and daemon path. `None` when the row names no session.
    pub fn highlighted_path(&self) -> Option<(String, PathBuf)> {
        let id = self.highlighted_session()?.value.clone();
        let path = self.session_pick.paths.get(&id)?.clone();
        Some((id, path))
    }

    /// Whether the open picker is the `/resume` picker.
    pub fn session_pick_open(&self) -> bool {
        matches!(
            self.overlay,
            Overlay::Pick {
                kind: Pick::Session,
                ..
            }
        )
    }

    /// Rewrites the `/resume` picker's hint row from its state. Other pickers keep their hint.
    pub fn refresh_session_hint(&mut self) {
        let Overlay::Pick {
            kind: Pick::Session,
            list,
            query,
            items,
            ..
        } = &mut self.overlay
        else {
            return;
        };
        let hint = session_hint(
            list,
            items,
            query,
            &self.session_pick,
            &self.texts,
            self.session_scope == SessionScope::All,
        );
        list.set_hint(Some(hint));
    }

    /// Drops the `/resume` picker's notice at the next key, and redraws the hint row without it.
    pub fn take_pick_notice(&mut self) {
        if self.session_pick.notice.take().is_some() {
            self.refresh_session_hint();
        }
    }

    /// Closes the picker or `/settings`, drops the query the input mirrored and puts the draft back. A
    /// `/tree` prompt gets its text back and keeps the draft aside until it is answered or left.
    pub fn close_pick(&mut self) {
        self.close_keeping_parked();
        if self.tree_custom_pending() || self.tree_label_pending() {
            self.input.restore_aside();
        } else {
            self.input.unpark();
        }
    }

    /// Closes the picker and drops its query, leaving the draft aside for the choice to place.
    fn close_keeping_parked(&mut self) {
        self.overlay = Overlay::Closed;
        self.input.take();
    }

    /// Opens the history search over every distinct prompt the history holds, newest first. The
    /// draft comes back when the search closes, or a chosen prompt is put in its place.
    pub fn open_history_search(&mut self, max_visible: usize) {
        let rows = self
            .input
            .history_rows()
            .into_iter()
            .map(|(index, text)| PickRow {
                item: SelectItem {
                    hint: None,
                    directory: false,
                    value: index.to_string(),
                    label: text.split_whitespace().collect::<Vec<_>>().join(" "),
                    description: None,
                },
                search: text,
                default: false,
                current: false,
            })
            .collect();
        self.park_draft();
        self.open_pick(
            Pick::History,
            rows,
            String::new(),
            String::new(),
            max_visible,
        );
    }

    /// Puts the history entry whose index the search chose in the input, in place of the draft, or
    /// in a `/tree` prompt's box.
    pub fn choose_history(&mut self, index: &str) {
        let Ok(index) = index.parse() else {
            self.close_pick();
            return;
        };
        if self.tree_custom_pending() || self.tree_label_pending() {
            self.input.recall_into_prompt(index);
        } else {
            self.input.recall(index, self.input_history_limit);
        }
    }

    /// Opens the `/tree` browser over the chat body.
    pub fn open_tree(&mut self, list: TreeList) {
        self.overlay = Overlay::Tree {
            list: Box::new(list),
        };
    }

    /// Closes the `/tree` browser and leaves the input as it was.
    pub fn close_tree(&mut self) {
        self.overlay = Overlay::Closed;
    }

    /// Opens the `/home` view over the chat body.
    pub fn open_home(&mut self, view: crate::home::HomeView) {
        if matches!(self.overlay, Overlay::Settings(_)) {
            self.close_pick();
        }
        self.overlay = Overlay::Home(Box::new(view));
    }

    /// Closes the `/home` view and leaves the input as it was.
    pub fn close_home(&mut self) {
        self.overlay = Overlay::Closed;
    }

    /// The `/home` rows for the chat body, `None` when it is closed.
    pub fn home_lines(
        &self,
        width: u16,
        look: &frank_tui_chat::chat::Look,
    ) -> Option<Vec<Line<'static>>> {
        let Overlay::Home(view) = &self.overlay else {
            return None;
        };
        Some(view.list().lines(width, look))
    }

    /// The browser's rows for a screen `height` rows tall, `None` when it is closed.
    pub fn tree_lines(&self, width: u16, height: usize) -> Option<Vec<Line<'static>>> {
        let Overlay::Tree { list } = &self.overlay else {
            return None;
        };
        Some(list.lines(width, height))
    }

    /// Closes the picker and returns the highlighted row's kind and value. The empty-state row has an
    /// empty value; choosing it does nothing and the picker stays open.
    pub fn take_pick(&mut self) -> Option<(Pick, String)> {
        let Overlay::Pick { kind, list, .. } = &self.overlay else {
            return None;
        };
        let value = list.selected()?.value.clone();
        if value.is_empty() {
            return None;
        }
        let kind = *kind;
        match kind {
            // Their choice places the draft itself, or a `/tree` custom prompt keeps it aside.
            Pick::History | Pick::Session | Pick::Fork | Pick::BranchSummary => {
                self.close_keeping_parked();
            }
            Pick::Model
            | Pick::Thinking
            | Pick::Login
            | Pick::Theme
            | Pick::Profile
            | Pick::Daemon
            | Pick::Catchup => self.close_pick(),
        }
        Some((kind, value))
    }
}

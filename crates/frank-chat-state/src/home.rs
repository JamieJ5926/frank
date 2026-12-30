//! The `/home` view: every daemon session and every detached agent or lane, re-derived from the
//! chat's daemon feed on each refresh. It keeps no copy of daemon state. It holds the rows the last
//! refresh drew, the typed filter, the list selection and the one armed cancel.

use frank_tui_chat::chat::footer::usd_text;
use frank_tui_chat::chat::{ActivityKind, FooterActivity, FooterLook, SelectItem, SelectList};
use frank_panel_wire::{
    ActivityView, AgentInfo, JobState, PanelState, SessionPhase, SessionRowView, SubagentState,
};

/// One row of the home list: a daemon session, or an agent under it, or a parentless lane.
#[derive(Debug, Clone, PartialEq)]
pub enum HomeRow {
    Session(SessionRowView),
    Agent(Box<AgentInfo>),
}

/// The typed filter line. `Typing` takes keys; `Applied` keeps the rows narrowed after Enter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Filter {
    Off,
    Typing(String),
    Applied(String),
}

impl Filter {
    fn text(&self) -> &str {
        match self {
            Filter::Off => "",
            Filter::Typing(text) | Filter::Applied(text) => text,
        }
    }
}

/// What a key asks the chat to do. The view itself only changes its own list and filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeAction {
    None,
    Close,
    /// Attach the chat to this session, as `/resume` does.
    Attach(String),
    NewSession,
    /// A notice for the chat to show: the first `x` asks, or a row cannot be used.
    Notice(String),
    /// The second `x` on a session row: cancel that session's running turn.
    CancelSession(String),
    /// The second `x` on an agent row: cancel that daemon lane.
    CancelLane(String),
}

/// The home list state. `rows` are the unfiltered rows of the last refresh; `list` shows the
/// filtered subset.
#[derive(Debug)]
pub struct HomeView {
    rows: Vec<HomeRow>,
    filter: Filter,
    list: SelectList,
    /// The `value` of the row the first `x` armed.
    cancel_armed: Option<String>,
}

const MAX_VISIBLE: usize = 12;

impl HomeView {
    pub fn new(feed: &PanelState, footer: &FooterLook) -> Self {
        let mut view = Self {
            rows: rows(feed),
            filter: Filter::Off,
            list: SelectList::new(Vec::new(), MAX_VISIBLE),
            cancel_armed: None,
        };
        view.rebuild_list(None, footer);
        view
    }

    /// Re-derives the rows from `feed`. The selection stays on the same row when it survives.
    pub fn refresh(&mut self, feed: &PanelState, footer: &FooterLook) {
        let selected = self.selected_value();
        self.rows = rows(feed);
        if let Some(armed) = &self.cancel_armed
            && !self.rows.iter().any(|row| &value(row) == armed)
        {
            self.cancel_armed = None;
        }
        self.rebuild_list(selected.as_deref(), footer);
    }

    pub fn list(&self) -> &SelectList {
        &self.list
    }

    pub fn filter(&self) -> &Filter {
        &self.filter
    }

    pub fn cancel_armed(&self) -> bool {
        self.cancel_armed.is_some()
    }

    /// The row under the cursor, if any.
    pub fn selected_row(&self) -> Option<&HomeRow> {
        let value = self.selected_value()?;
        self.rows.iter().find(|row| self::value(row) == value)
    }

    /// Routes one key. `id` is the key id (`up`, `enter`, `escape`, `x`, ...), `typed` the typed
    /// character when the key is text.
    pub fn key(
        &mut self,
        id: Option<&str>,
        typed: Option<char>,
        footer: &FooterLook,
    ) -> HomeAction {
        if let Filter::Typing(_) = self.filter {
            return self.filter_key(id, typed, footer);
        }
        if let Some(armed) = self.cancel_armed.take()
            && id == Some("x")
        {
            return self.cancel_action(&armed);
        }
        match (id, typed) {
            (Some("up"), _) => {
                self.list.move_up();
                HomeAction::None
            }
            (Some("down"), _) => {
                self.list.move_down();
                HomeAction::None
            }
            (Some("enter"), _) => self.enter(),
            (Some("escape"), _) => match self.filter {
                Filter::Applied(_) => {
                    self.set_filter(Filter::Off, footer);
                    HomeAction::None
                }
                _ => HomeAction::Close,
            },
            (Some("n"), _) => HomeAction::NewSession,
            (Some("/"), _) | (None, Some('/')) => {
                let text = self.filter.text().to_owned();
                self.set_filter(Filter::Typing(text), footer);
                HomeAction::None
            }
            (Some("x"), _) => self.arm(),
            _ => HomeAction::None,
        }
    }

    fn filter_key(
        &mut self,
        id: Option<&str>,
        typed: Option<char>,
        footer: &FooterLook,
    ) -> HomeAction {
        let Filter::Typing(mut text) = std::mem::replace(&mut self.filter, Filter::Off) else {
            return HomeAction::None;
        };
        match (id, typed) {
            (Some("escape"), _) => self.set_filter(Filter::Off, footer),
            (Some("enter"), _) => {
                let next = if text.is_empty() {
                    Filter::Off
                } else {
                    Filter::Applied(text)
                };
                self.set_filter(next, footer);
            }
            (Some("backspace"), _) => {
                text.pop();
                self.set_filter(Filter::Typing(text), footer);
            }
            (Some("up"), _) => {
                self.filter = Filter::Typing(text);
                self.list.move_up();
            }
            (Some("down"), _) => {
                self.filter = Filter::Typing(text);
                self.list.move_down();
            }
            (_, Some(c)) if !c.is_control() => {
                text.push(c);
                self.set_filter(Filter::Typing(text), footer);
            }
            _ => self.filter = Filter::Typing(text),
        }
        HomeAction::None
    }

    fn set_filter(&mut self, filter: Filter, footer: &FooterLook) {
        self.filter = filter;
        let selected = self.selected_value();
        self.rebuild_list(selected.as_deref(), footer);
    }

    fn arm(&mut self) -> HomeAction {
        let Some(row) = self.selected_row() else {
            return HomeAction::None;
        };
        let (armed, notice) = match row {
            HomeRow::Session(session) => (
                Some(value(row)),
                format!(
                    "Press x again to cancel the running turn of session {}",
                    session.id
                ),
            ),
            HomeRow::Agent(agent) => match &agent.lane {
                Some(lane) => (
                    Some(value(row)),
                    format!("Press x again to cancel lane {lane} ({})", agent.role),
                ),
                None => (None, format!("Agent {} has no lane to cancel", agent.id)),
            },
        };
        if armed.is_some() {
            self.cancel_armed = armed;
        }
        HomeAction::Notice(notice)
    }

    fn cancel_action(&mut self, armed: &str) -> HomeAction {
        let Some(row) = self.rows.iter().find(|row| value(row) == armed) else {
            return HomeAction::Notice("That row is gone".to_owned());
        };
        match row {
            HomeRow::Session(session) => HomeAction::CancelSession(session.id.clone()),
            HomeRow::Agent(agent) => match &agent.lane {
                Some(lane) => HomeAction::CancelLane(lane.clone()),
                None => HomeAction::Notice(format!("Agent {} has no lane to cancel", agent.id)),
            },
        }
    }

    fn enter(&mut self) -> HomeAction {
        match self.selected_row() {
            None => HomeAction::None,
            Some(HomeRow::Session(session)) => HomeAction::Attach(session.id.clone()),
            Some(HomeRow::Agent(agent)) => match (&agent.parent, &agent.lane) {
                (Some(parent), _) => HomeAction::Attach(parent.clone()),
                (None, Some(lane)) => {
                    HomeAction::Notice(format!("Show this lane with frank lane show {lane}"))
                }
                (None, None) => HomeAction::Notice(format!("Agent {} has no lane", agent.id)),
            },
        }
    }

    fn selected_value(&self) -> Option<String> {
        self.list.selected().map(|item| item.value.clone())
    }

    /// The rows the filter lets through, in list order.
    fn shown(&self) -> impl Iterator<Item = &HomeRow> {
        let needle = self.filter.text().to_lowercase();
        self.rows
            .iter()
            .filter(move |row| needle.is_empty() || matches_filter(row, &needle))
    }

    fn rebuild_list(&mut self, keep: Option<&str>, footer: &FooterLook) {
        let items: Vec<SelectItem> = self.shown().map(|row| item(row, footer)).collect();
        let index = keep.and_then(|keep| items.iter().position(|item| item.value == keep));
        let mut list = SelectList::new(items, MAX_VISIBLE);
        if let Some(index) = index {
            list.select_index(index);
        }
        self.list = list;
    }
}

/// The rows of `feed`: sessions newest-first, each followed by its agents, then the parentless
/// agents (detached lanes).
pub fn rows(feed: &PanelState) -> Vec<HomeRow> {
    let mut sessions: Vec<SessionRowView> = feed
        .sessions
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter(|session| session.state != SessionPhase::Unloaded)
        .collect();
    sessions.sort_by_key(|session| std::cmp::Reverse(session.last_event_ms));
    let agents: Vec<AgentInfo> = feed
        .agents
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter(|agent| agent.state == SubagentState::Running)
        .collect();
    let mut rows = Vec::with_capacity(sessions.len() + agents.len());
    for session in &sessions {
        rows.push(HomeRow::Session(session.clone()));
        for agent in agents
            .iter()
            .filter(|a| a.parent.as_deref() == Some(session.id.as_str()))
        {
            rows.push(HomeRow::Agent(Box::new(agent.clone())));
        }
    }
    for agent in agents.iter().filter(|a| a.parent.is_none()) {
        rows.push(HomeRow::Agent(Box::new(agent.clone())));
    }
    rows
}

/// The footer's daemon activity: the running sessions other than `own`, and the running agents.
pub fn activity(feed: &PanelState, own: Option<&str>) -> (usize, usize) {
    let sessions = feed
        .sessions
        .iter()
        .flatten()
        .filter(|s| own != Some(s.id.as_str()) && s.state.is_active())
        .count();
    let agents = feed
        .agents
        .iter()
        .flatten()
        .filter(|a| a.state == SubagentState::Running)
        .count();
    (sessions, agents)
}

/// The footer's activity segment: the machine's background activities from the feed, folded one
/// row per kind with the oldest start of that kind, then this chat's own background jobs, whose
/// `jobs` is the running count and its elapsed time. `now_ms` is epoch milliseconds on the chat's
/// machine.
pub fn footer_activities(
    feed: Option<&PanelState>,
    own: Option<&str>,
    jobs: Option<(usize, u64)>,
    now_ms: u64,
) -> Vec<FooterActivity> {
    let mut out: Vec<FooterActivity> = Vec::new();
    // This chat's own jobs: the feed's `jobs` section when the document is this session's (its
    // rows carry a live `runtimeMs`, and no running row means none runs - the mirror the caller
    // passes only refreshes at a turn's end, so it would hold a finished job as running). When
    // the document is another session's, the mirror count stands.
    let mut doc_jobs: Option<(usize, u64)> = None;
    let mut doc_is_ours = false;
    if let Some(feed) = feed {
        doc_is_ours = own == feed.session.id.as_deref();
        if doc_is_ours {
            let running: Vec<u64> = feed
                .jobs
                .iter()
                .flatten()
                .filter(|job| job.state == JobState::Running)
                .filter_map(|job| job.runtime_ms)
                .collect();
            if !running.is_empty() {
                doc_jobs = Some((running.len(), running.into_iter().max().unwrap_or(0) / 1000));
            }
        }
        for kind in [
            ActivityKind::Update,
            ActivityKind::Gate,
            ActivityKind::Build,
        ] {
            let rows: Vec<&ActivityView> = feed
                .activities
                .iter()
                .flatten()
                .filter(|item| wire_kind(item) == kind)
                .collect();
            if rows.is_empty() {
                continue;
            }
            let started_ms = rows.iter().map(|item| item.started_ms).min().unwrap_or(0);
            out.push(FooterActivity {
                kind,
                count: rows.len(),
                remote: rows.iter().filter(|item| item.remote.is_some()).count(),
                elapsed_secs: now_ms.saturating_sub(started_ms) / 1000,
            });
        }
    }
    if let Some((count, elapsed_secs)) = if doc_is_ours {
        doc_jobs
    } else {
        doc_jobs.or(jobs)
    } {
        out.push(FooterActivity {
            kind: ActivityKind::Jobs,
            count,
            remote: 0,
            elapsed_secs,
        });
    }
    out
}

/// The wire kind of one feed row, as the footer names it.
fn wire_kind(item: &ActivityView) -> ActivityKind {
    match item.kind {
        frank_panel_wire::ActivityKind::Update => ActivityKind::Update,
        frank_panel_wire::ActivityKind::Gate => ActivityKind::Gate,
        frank_panel_wire::ActivityKind::Build => ActivityKind::Build,
    }
}

fn value(row: &HomeRow) -> String {
    match row {
        HomeRow::Session(session) => format!("session:{}", session.id),
        HomeRow::Agent(agent) => format!("agent:{}", agent.id),
    }
}

fn item(row: &HomeRow, footer: &FooterLook) -> SelectItem {
    match row {
        HomeRow::Session(session) => {
            let mut parts = vec![phase_label(session.state), age_label(session.last_event_ms)];
            if session.children > 0 {
                parts.push(format!("{} children", session.children));
            }
            if let Some(tokens) = session.tokens {
                parts.push(format!("{tokens} tok"));
            }
            if let Some(nano) = session.cost_nano_usd {
                parts.push(usd_text(nano, footer));
            }
            parts.push(session.project.clone());
            parts.push(session.model.clone().unwrap_or_default());
            parts.retain(|part| !part.is_empty());
            SelectItem {
                value: value(row),
                label: session.name.clone().unwrap_or_else(|| session.id.clone()),
                description: Some(parts.join(" · ")),
                hint: None,
                directory: false,
            }
        }
        HomeRow::Agent(agent) => SelectItem {
            value: value(row),
            label: match &agent.parent {
                Some(_) => format!("  └ {}", agent.role),
                None => format!("lane {}", agent.role),
            },
            description: Some(
                [
                    format!("{:?}", agent.state).to_lowercase(),
                    agent.model.clone().unwrap_or_default(),
                    agent.last_event.clone().unwrap_or_default(),
                ]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" · "),
            ),
            hint: None,
            directory: false,
        },
    }
}

fn phase_label(phase: SessionPhase) -> String {
    phase.name().replace('_', " ")
}

fn age_label(last_event_ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |span| span.as_millis() as u64);
    let secs = now.saturating_sub(last_event_ms) / 1000;
    match secs {
        0..=59 => format!("{secs}s ago"),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

fn matches_filter(row: &HomeRow, needle: &str) -> bool {
    let haystack = match row {
        HomeRow::Session(session) => format!(
            "{} {} {} {}",
            session.name.as_deref().unwrap_or(""),
            session.project,
            session.model.as_deref().unwrap_or(""),
            phase_label(session.state)
        ),
        HomeRow::Agent(agent) => format!("{} {:?}", agent.role, agent.state),
    };
    haystack.to_lowercase().contains(needle)
}

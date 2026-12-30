use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use super::Pane;
use frank_commands::provider_admin::{self, KeyStore, ProviderRow, ProviderSource, SystemKeyStore};

#[derive(Default)]
enum Mode {
    #[default]
    Browse,
    Fetched {
        for_row: String,
        ids: Vec<String>,
        checked: Vec<bool>,
        cursor: usize,
    },
}

struct State {
    home: PathBuf,
    store: Arc<dyn KeyStore + Send + Sync>,
    rows: Vec<ProviderRow>,
    selected: usize,
    expanded: BTreeSet<String>,
    mode: Mode,
    status: String,
    refresh: Option<mpsc::Receiver<Result<Vec<ProviderRow>, String>>>,
    refresh_started: bool,
    last_refresh: Option<std::time::Instant>,
    fetch: Option<mpsc::Receiver<Result<Vec<String>, String>>>,
    add: Option<mpsc::Receiver<Result<ProviderRow, String>>>,
}
impl State {
    fn new() -> Self {
        Self {
            home: std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default(),
            store: Arc::new(SystemKeyStore::default()),
            rows: Vec::new(),
            selected: 0,
            expanded: BTreeSet::new(),
            mode: Mode::Browse,
            status: "loading providers".to_owned(),
            refresh: None,
            refresh_started: false,
            last_refresh: None,
            fetch: None,
            add: None,
        }
    }
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::new()))
}

fn lock_state() -> std::sync::MutexGuard<'static, State> {
    state().lock().unwrap_or_else(|poison| poison.into_inner())
}

fn aliases() -> Result<Vec<(String, String)>, String> {
    let script = crate::panel_assets::path_value("proxy_aliases_script")?;
    provider_admin::proxy_aliases(&script)
}

fn refresh() {
    let mut state = lock_state();
    if state.refresh.is_some() {
        return;
    }
    let home = state.home.clone();
    let store = Arc::clone(&state.store);
    let (tx, rx) = mpsc::channel();
    state.refresh = Some(rx);
    state.refresh_started = true;
    state.last_refresh = Some(std::time::Instant::now());
    state.status = "loading providers".to_owned();
    std::thread::spawn(move || {
        let rows = aliases()
            .and_then(|aliases| provider_admin::list(&home, store.as_ref(), &aliases));
        let _ = tx.send(rows);
    });
}

fn poll() {
    let mut state = lock_state();
    if let Some(rx) = state.refresh.take() {
        match rx.try_recv() {
            Ok(Ok(rows)) => {
                state.rows = rows;
                state.selected = state.selected.min(state.rows.len().saturating_sub(1));
                state.status.clear();
            }
            Ok(Err(problem)) => state.status = problem,
            Err(mpsc::TryRecvError::Empty) => state.refresh = Some(rx),
            Err(mpsc::TryRecvError::Disconnected) => {
                state.status = "provider refresh failed".to_owned()
            }
        }
    }
    if let Some(rx) = state.fetch.take() {
        match rx.try_recv() {
            Ok(Ok(ids)) => {
                let selected_row = state
                    .rows
                    .iter()
                    .find(|row| row.name == fetched_row_name(&state.mode));
                let active = selected_row.map(|row| &row.active);
                let checked = ids
                    .iter()
                    .map(|id| active.is_some_and(|active| active.contains(id)))
                    .collect();
                state.mode = Mode::Fetched {
                    for_row: fetched_row_name(&state.mode),
                    ids,
                    checked,
                    cursor: 0,
                };
                state.status.clear();
            }
            Ok(Err(error)) => state.status = error,
            Err(mpsc::TryRecvError::Empty) => state.fetch = Some(rx),
            Err(mpsc::TryRecvError::Disconnected) => state.status = "model fetch failed".to_owned(),
        }
    }
    if let Some(rx) = state.add.take() {
        match rx.try_recv() {
            Ok(Ok(_)) => {
                state.status = "provider saved".to_owned();
                drop(state);
                refresh();
            }
            Ok(Err(error)) => state.status = error,
            Err(mpsc::TryRecvError::Empty) => state.add = Some(rx),
            Err(mpsc::TryRecvError::Disconnected) => {
                state.status = "provider save failed".to_owned()
            }
        }
    }
}

/// The rows a caller publishes before paint, in place of the `providers.d` read `refresh` starts.
pub fn publish_rows(rows: Vec<ProviderRow>) {
    let mut state = lock_state();
    state.rows = rows;
    state.selected = state.selected.min(state.rows.len().saturating_sub(1));
    state.refresh_started = true;
    state.status.clear();
}

fn fetched_row_name(mode: &Mode) -> String {
    match mode {
        Mode::Fetched { for_row, .. } => for_row.clone(),
        _ => String::new(),
    }
}

fn render_lines(state: &State, pane: Pane) -> Vec<Line<'static>> {
    let selected_row = (pane == Pane::Tab).then_some(state.selected);
    let header = match pane {
        Pane::Tab => "Providers · r refresh · Enter expand",
        Pane::Embedded => "Providers",
    };
    let mut lines = vec![Line::from(header)];
    for (index, row) in state.rows.iter().enumerate() {
        let expanded = state.expanded.contains(&row.name);
        let marker = if expanded { "▾" } else { "▸" };
        let (endpoint, key) = if row.source == ProviderSource::ProxyAlias {
            ("proxy alias", "n/a")
        } else {
            (
                row.endpoint.as_str(),
                if row.key_set { "set" } else { "missing" },
            )
        };
        let line = Line::from(format!("{marker} {}  {endpoint}  key: {key}", row.name));
        lines.push(if Some(index) == selected_row {
            line.style(Style::default().bg(Color::DarkGray))
        } else {
            line
        });
        if expanded {
            if row.source == ProviderSource::ProxyAlias {
                for alias in &row.available {
                    lines.push(Line::from(format!("  alias {alias}")));
                }
            } else {
                for model in &row.active {
                    lines.push(Line::from(format!("  [x] {model}")));
                }
            }
        }
    }
    match &state.mode {
        Mode::Browse => {}
        Mode::Fetched {
            ids,
            checked,
            cursor,
            ..
        } => {
            lines.push(Line::from(
                "Fetched models · Space toggles · Enter saves · Esc cancels",
            ));
            for (index, id) in ids.iter().enumerate() {
                let marker = if pane == Pane::Tab && *cursor == index { ">" } else { " " };
                let checked = if checked.get(index).copied().unwrap_or(false) {
                    "x"
                } else {
                    " "
                };
                lines.push(Line::from(format!("{marker} [{checked}] {id}")));
            }
        }
    }
    if !state.status.is_empty() {
        lines.push(Line::from(state.status.clone()));
    }
    lines
}

fn start_save_active(for_row: String, ids: Vec<String>) {
    let mut state = lock_state();
    let home = state.home.clone();
    let (tx, rx) = mpsc::channel();
    state.add = Some(rx);
    state.status = "saving active models…".to_owned();
    state.mode = Mode::Browse;
    drop(state);
    std::thread::spawn(move || {
        let result = provider_admin::save_active(&home, &for_row, &ids).map(|_| ProviderRow {
            name: for_row,
            source: ProviderSource::Descriptor,
            endpoint: String::new(),
            key_env: String::new(),
            key_set: false,
            active: ids,
            available: Vec::new(),
            editable: true,
        });
        let _ = tx.send(result);
    });
}

pub fn render(frame: &mut Frame<'_>, area: Rect, pane: Pane) {
    poll();
    let mut state = lock_state();
    let now = std::time::Instant::now();
    let due = state
        .last_refresh
        .is_some_and(|last| now.duration_since(last) >= std::time::Duration::from_secs(10));
    let should_refresh = !state.refresh_started
        || (matches!(state.mode, Mode::Browse) && due && state.refresh.is_none());
    if should_refresh {
        state.refresh_started = true;
        drop(state);
        refresh();
        state = lock_state();
    }
    let lines = render_lines(&state, pane);
    frame.render_widget(Paragraph::new(lines), area);
}

pub fn editing() -> bool {
    matches!(
        lock_state().mode,
        Mode::Fetched { .. }
    )
}

pub fn handle_key(key: KeyCode) -> bool {
    poll();
    let mut state = lock_state();
    match &mut state.mode {
        Mode::Fetched {
            for_row,
            ids,
            checked,
            cursor,
        } => {
            match key {
                KeyCode::Esc => {
                    state.mode = Mode::Browse;
                    state.status = "cancelled".to_owned();
                }
                KeyCode::Up => *cursor = cursor.saturating_sub(1),
                KeyCode::Down => *cursor = (*cursor + 1).min(ids.len().saturating_sub(1)),
                KeyCode::Char(' ') => {
                    if let Some(value) = checked.get_mut(*cursor) {
                        *value = !*value;
                    }
                }
                KeyCode::Enter => {
                    let for_row = for_row.clone();
                    let selected = ids
                        .iter()
                        .zip(checked.iter())
                        .filter(|&(_id, checked)| *checked).map(|(id, _checked)| id.clone())
                        .collect();
                    drop(state);
                    start_save_active(for_row, selected);
                }
                _ => {}
            }
            return true;
        }
        Mode::Browse => {}
    }

    match key {
        KeyCode::Char('r') => {
            drop(state);
            refresh();
        }
        KeyCode::Up | KeyCode::Char('k') => state.selected = state.selected.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => {
            state.selected = (state.selected + 1).min(state.rows.len().saturating_sub(1))
        }
        KeyCode::Enter | KeyCode::Right => {
            if let Some(row) = state.rows.get(state.selected) {
                let name = row.name.clone();
                if !state.expanded.insert(name.clone()) {
                    state.expanded.remove(&name);
                }
            }
        }
        KeyCode::Left => {
            if let Some(name) = state.rows.get(state.selected).map(|row| row.name.clone()) {
                state.expanded.remove(&name);
            }
        }
        _ => return false,
    }
    true
}


use std::cell::Cell;
use std::sync::{LazyLock, Mutex};

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::ui::kit;

/// One skill visible to the Skills tab. `installed` says the host's own
/// loaded-skill name list contains this entry; a disk scan alone never
/// sets it, so an on-disk skill the run did not load stays `false`.
#[derive(Clone)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    /// Which root the entry was scanned from: `"project"` when the
    /// resolved skill root sits under the host cwd, `"home"` for the agent
    /// tree (`$FRANK_AGENT_DIR` else `~/.frank/agent`).
    pub source: &'static str,
    /// True only when the host's actual loaded-skill names contain this
    /// entry. Extension-provided names are the sole source of truth.
    pub installed: bool,
}

/// Typed inventory of Frank's loaded skills, published by the host at
/// startup and on `/reload`; the Skills tab renders this cache only.
#[derive(Clone)]
pub struct SkillInventory {
    pub entries: Vec<SkillEntry>,
    /// True when the run's loaded catalog contributed no project-source
    /// entries; likewise `home_missing` for home-source entries. These
    /// cover entry-source availability only: they say nothing about
    /// which roots exist on disk or were scanned.
    pub project_missing: bool,
    pub home_missing: bool,
    /// True when the host actually installed the scanned content into the
    /// prompt (reload installed-state or the startup prompt build). False
    /// means the entries are filtered-available only: present on disk and
    /// passed through the profile filters, but the host reported no
    /// installed catalog. Rendering never claims loaded state for them.
    pub installed: bool,
}

#[derive(Clone)]
struct Skills {
    entries: Vec<SkillEntry>,
    project_missing: bool,
    home_missing: bool,
    installed: bool,
    loaded: bool,
}

static SKILLS_CACHE: LazyLock<Mutex<Skills>> = LazyLock::new(|| {
    Mutex::new(Skills {
        entries: Vec::new(),
        project_missing: false,
        home_missing: false,
        installed: false,
        loaded: false,
    })
});
thread_local! {
    static SELECTED: Cell<usize> = const { Cell::new(0) };
    static FILTER: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

fn cached_skills() -> Skills {
    SKILLS_CACHE.lock().map(|skills| skills.clone()).unwrap_or(Skills {
        entries: Vec::new(),
        project_missing: false,
        home_missing: false,
        installed: false,
        loaded: false,
    })
}

pub fn publish_inventory(inventory: SkillInventory) {
    if let Ok(mut cached) = SKILLS_CACHE.lock() {
        *cached = Skills {
            entries: inventory.entries,
            project_missing: inventory.project_missing,
            home_missing: inventory.home_missing,
            installed: inventory.installed,
            loaded: true,
        };
    }
}

pub fn render(frame: &mut Frame<'_>, area: Rect) {
    let skills = cached_skills();
    let filter = FILTER.with(|filter| filter.borrow().to_lowercase());
    let visible: Vec<_> = skills
        .entries
        .iter()
        .filter(|skill| {
            filter.is_empty()
                || skill.name.to_lowercase().contains(&filter)
                || skill.description.to_lowercase().contains(&filter)
        })
        .collect();
    let project = skills.entries.iter().filter(|s| s.source == "project").count();
    let home = skills.entries.len() - project;
    let installed_count = skills.entries.iter().filter(|s| s.installed).count();
    let available_count = skills.entries.len() - installed_count;
    let mut selected = SELECTED.with(Cell::get);
    if !visible.is_empty() {
        selected = selected.min(visible.len() - 1);
        SELECTED.with(|cell| cell.set(selected));
    } else {
        selected = 0;
    }
    let width = area.width as usize;
    let filter_text = if filter.is_empty() {
        "filter".to_string()
    } else {
        format!("filter: {filter}")
    };
    let mine_text = format!(
        "project {project} + home {home} · installed {installed_count} + available {available_count}"
    );
    let mut lines = vec![
        kit::section_header("Skills", width, ""),
        Line::from(kit::row("", &mine_text, width)),
        Line::from(kit::row("/", &filter_text, width)),
        Line::raw(""),
    ];
    if !skills.loaded {
        lines.push(Line::from(Span::styled(
            "Loading skills…",
            Style::default().fg(kit::DIM),
        )));
    } else if visible.is_empty() {
        lines.push(Line::from(Span::styled(
            if skills.entries.is_empty() {
                "No skills found"
            } else {
                "No matching skills"
            },
            Style::default().fg(kit::DIM),
        )));
    }
    for (index, skill) in visible.iter().enumerate() {
        let state = if skill.installed { "[installed]" } else { "[available]" };
        let source = format!("[{}]", skill.source);
        let prefix = format!("{} {state} {source} ", skill.name);
        let description = kit::clip(
            &skill.description,
            width.saturating_sub(kit::cell_width(&prefix) + 2),
        );
        let tag_style = if skill.installed {
            Style::default().fg(Color::Rgb(95, 215, 95))
        } else {
            Style::default().fg(kit::DIM)
        };
        let mut line = Line::from(vec![
            kit::state_dot(if skill.installed { "done" } else { "queue" }),
            Span::raw(" "),
            Span::styled(
                skill.name.clone(),
                Style::default().fg(Color::Rgb(220, 220, 220)),
            ),
            Span::styled(format!(" {state} "), tag_style),
            Span::styled(format!("{source} "), Style::default().fg(kit::DIM)),
            Span::styled(description, Style::default().fg(kit::DIM)),
        ]);
        if index == selected {
            for span in &mut line.spans {
                span.style = span.style.bg(Color::Indexed(237));
            }
        }
        lines.push(line);
    }
    // The missing flags only say the loaded catalog contributed no
    // entries of that source; they cannot distinguish an unscanned root
    // from an empty one, so the wording stays generic.
    if skills.project_missing && skills.home_missing {
        lines.push(Line::from(Span::styled(
            "No project or home catalog entries",
            Style::default().fg(kit::DIM),
        )));
    } else if skills.project_missing {
        lines.push(Line::from(Span::styled(
            "No project catalog entries",
            Style::default().fg(kit::DIM),
        )));
    } else if skills.home_missing {
        lines.push(Line::from(Span::styled(
            "No home catalog entries",
            Style::default().fg(kit::DIM),
        )));
    }
    if skills.loaded && !skills.installed {
        lines.push(Line::from(Span::styled(
            "available only: host published no installed catalog",
            Style::default().fg(kit::DIM),
        )));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

pub fn handle_key(key: KeyCode) -> bool {
    match key {
        KeyCode::Char('/') => FILTER.with(|filter| filter.borrow_mut().clear()),
        KeyCode::Backspace => FILTER.with(|filter| {
            filter.borrow_mut().pop();
        }),
        KeyCode::Esc => FILTER.with(|filter| filter.borrow_mut().clear()),
        KeyCode::Char('j') | KeyCode::Down => {
            SELECTED.with(|selected| selected.set(selected.get().saturating_add(1)))
        }
        KeyCode::Char('k') | KeyCode::Up => {
            SELECTED.with(|selected| selected.set(selected.get().saturating_sub(1)))
        }
        KeyCode::Char(c) if !c.is_control() => FILTER.with(|filter| filter.borrow_mut().push(c)),
        _ => return false,
    }
    true
}

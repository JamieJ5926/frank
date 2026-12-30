use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::ui::kit;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookInvocation {
    pub name: String,
    pub fired: u64,
    pub denied: u64,
}

static MCP_SESSIONS: Mutex<BTreeMap<u64, Vec<(String, usize)>>> = Mutex::new(BTreeMap::new());

fn sessions() -> std::sync::MutexGuard<'static, BTreeMap<u64, Vec<(String, usize)>>> {
    MCP_SESSIONS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn published_mcp() -> Vec<(String, usize)> {
    let merged: BTreeMap<String, usize> = sessions().values().flatten().cloned().collect();
    merged.into_iter().collect()
}

pub fn mcp_tools(server: &str) -> Option<usize> {
    published_mcp().into_iter().find(|(name, _)| name == server).map(|(_, tools)| tools)
}


pub fn hook_invocations() -> Vec<HookInvocation> {
    crate::ui::tabs::hooks::hook_live::rows()
        .into_iter()
        .filter(|row| row.fired > 0)
        .map(|row| HookInvocation {
            name: row.name,
            fired: row.fired,
            denied: row.denied,
        })
        .collect()
}

type PluginLock = (PathBuf, SystemTime, Option<serde_json::Value>);
static PLUGIN_LOCK: OnceLock<Mutex<Option<PluginLock>>> = OnceLock::new();

pub fn plugin_enabled(name: &str) -> Option<bool> {
    let home = std::env::var_os("HOME")?;
    let path = PathBuf::from(home)
        .join(".omp")
        .join("plugins")
        .join("omp-plugins.lock.json");
    let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
    let mut cached = PLUGIN_LOCK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if !matches!(cached.as_ref(), Some((cached_path, cached_modified, _)) if cached_path == &path && cached_modified == &modified)
    {
        let value = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        *cached = Some((path.clone(), modified, value));
    }

    cached
        .as_ref()?
        .2
        .as_ref()?
        .get("plugins")?
        .get(name)?
        .get("enabled")?
        .as_bool()
}

pub(super) fn plugin_enabled_span(name: &str, state: &str) -> Option<Span<'static>> {
    let enabled = plugin_enabled(if state.is_empty() { name } else { state })?;
    Some(Span::styled(
        if enabled { "  enabled" } else { "  disabled" },
        Style::default().fg(kit::DIM),
    ))
}

pub(super) fn enabled_plugin_count(plugins: &[(&str, &str)], live: bool) -> usize {
    if !live {
        return plugins.len();
    }
    plugins
        .iter()
        .filter(|(name, state)| {
            plugin_enabled(if state.is_empty() { name } else { state }) != Some(false)
        })
        .count()
}

pub(super) fn published_mcp_rows(configured: &[String]) -> Vec<Line<'static>> {
    published_mcp()
        .into_iter()
        .filter(|(name, _)| !configured.iter().any(|server| server == name))
        .map(|(name, count)| {
            Line::from(vec![
                kit::state_dot("queue"),
                Span::raw(" "),
                Span::styled(name, Style::default().fg(Color::Rgb(220, 220, 220))),
                Span::styled(format!("  {count} tools"), Style::default().fg(kit::DIM)),
            ])
        })
        .collect()
}

pub(super) fn invocations_block(live: bool) -> Vec<Line<'static>> {
    let invocations = if live { hook_invocations() } else { Vec::new() };
    if invocations.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![
        Line::default(),
        Line::from(Span::styled("Invocations", Style::default().fg(kit::DIM))),
    ];
    for invocation in invocations {
        let denied = if invocation.denied > 0 {
            format!(" · {} denied", invocation.denied)
        } else {
            String::new()
        };
        lines.push(Line::from(Span::styled(
            format!("  {}  {} fired{denied}", invocation.name, invocation.fired),
            Style::default().fg(Color::Rgb(220, 220, 220)),
        )));
    }
    lines
}

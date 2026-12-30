use std::cell::Cell;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime};

use crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use ratatui::Frame;

use crate::extension_sources::{SourceRow, claude_home, opencode_plugins, pi_extensions, skill_files};
use crate::ui::kit;

use super::extensions_runtime as runtime;

thread_local! {
    static SELECTED: Cell<usize> = const { Cell::new(0) };
    static DETAIL: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone)]
pub struct Entry {
    pub kind: String,
    pub name: String,
    pub provides: String,
    pub path: String,
    pub note: String,
    pub state: String,
    pub identity: String,
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn hooks_dir() -> Option<PathBuf> {
    Some(crate::panel_assets::agent_dir().join("hooks"))
}

fn skills_dir() -> Option<PathBuf> {
    Some(crate::panel_assets::agent_dir().join("skills"))
}

fn managed_skills_dir() -> Option<PathBuf> {
    Some(crate::panel_assets::agent_dir().join("managed-skills"))
}
fn own_skills_dir() -> Option<PathBuf> {
    home_dir().map(|home| home.join(".frank/skills"))
}

fn display_path(path: &Path) -> String {
    if let Some(home) = home_dir()
        && let Ok(relative) = path.strip_prefix(&home) {
            return format!("~/{}", relative.display());
        }
    path.display().to_string()
}

fn listing_path(path: &Path) -> bool {
    path.components().all(|component| {
        let component = component.as_os_str();
        component != ".DS_Store" && component != "_disabled"
    })
}

fn stamp_paths_under(root: &Path, depth: usize) -> Vec<PathBuf> {
    if depth > TREE_WALK_MAX_DEPTH {
        return Vec::new();
    }
    if !listing_path(root) {
        return Vec::new();
    }
    let mut paths = Vec::new();
    if root.is_dir() {
        paths.push(root.to_path_buf());
    }
    let Ok(entries) = fs::read_dir(root) else {
        return paths;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !listing_path(&path) {
            continue;
        }
        if path.is_dir() {
            paths.extend(stamp_paths_under(&path, depth + 1));
        } else if path.is_file() {
            paths.push(path);
        }
    }
    paths
}
const PLUGIN_WALK_SKIP: &[&str] = &[
    "sessions",
    "wt",
    "node_modules",
    ".git",
    "target",
    "cache",
    "logs",
    "run",
];
const TREE_WALK_MAX_DEPTH: usize = 5;

fn is_plugin_manifest(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "plugin.json")
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == ".cursor-plugin")
}

fn plugin_manifest_files(root: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = plugin_stamp_paths(root)
        .into_iter()
        .filter(|path| !path.is_dir() && is_plugin_manifest(path))
        .collect();
    files.sort();
    files
}

fn plugin_stamp_paths(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, paths: &mut Vec<PathBuf>) {
        if depth > TREE_WALK_MAX_DEPTH {
            return;
        }
        paths.push(dir.to_path_buf());
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if path.is_dir() {
                if !listing_path(&path)
                    || path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| PLUGIN_WALK_SKIP.contains(&name))
                {
                    continue;
                }
                walk(&path, depth + 1, paths);
            } else if is_plugin_manifest(&path) {
                paths.push(path);
            }
        }
    }
    let mut paths = Vec::new();
    walk(root, 0, &mut paths);
    paths
}
fn plugin_entries_uncached() -> Vec<Entry> {
    let Some(root) = home_dir().map(|home| home.join(".omp/agent")) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    plugin_manifest_files(&root)
        .into_iter()
        .filter_map(|path| {
            let canonical = fs::canonicalize(&path).ok()?;
            if !seen.insert(canonical) {
                return None;
            }
            let manifest: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
            let name = manifest
                .get("displayName")
                .or_else(|| manifest.get("name"))?
                .as_str()?
                .to_owned();
            let package_name = manifest
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
            let version = manifest
                .get("version")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
            let source = path.parent().unwrap_or(&path);
            let state = PLUGIN_STATE.to_owned();
            Some(Entry {
                kind: "plugin".into(),
                name,
                provides: manifest
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                path: display_path(source),
                note: version,
                state,
                identity: package_name,
            })
        })
        .collect()
}

const PLUGIN_STATE: &str = "listed, not loaded";

fn hook_entries_uncached() -> Vec<Entry> {
    let Some(root) = hooks_dir() else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for group in ["pre", "post"] {
        let directory = root.join(group);
        let Ok(files) = fs::read_dir(&directory) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if !listing_path(&path) || !path.is_file() {
                continue;
            }
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("hook")
                .to_owned();
            result.push(Entry {
                kind: "omp hook".into(),
                name,
                provides: group.into(),
                path: display_path(&path),
                note: String::new(),
                state: "n/a".into(),
                identity: String::new(),
            });
        }
    }
    result.sort_by(|a, b| a.path.cmp(&b.path));
    result
}

fn skill_entries_uncached(path: &Path, label: &str) -> Vec<Entry> {
    let Ok(children) = fs::read_dir(path) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for child in children.flatten() {
        let directory = child.path();
        let manifest = directory.join("SKILL.md");
        if !listing_path(&directory) || !directory.is_dir() || !manifest.is_file() {
            continue;
        }
        let Some(name) = directory
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
        else {
            continue;
        };
        let description = fs::read_to_string(&manifest)
            .ok()
            .and_then(|content| {
                content.lines().find_map(|line| {
                    line.strip_prefix("description:")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
            })
            .unwrap_or_default();
        result.push(Entry {
            kind: "skill".into(),
            name,
            provides: description,
            path: display_path(&manifest),
            note: label.into(),
            state: "n/a".into(),
            identity: String::new(),
        });
    }
    result.sort_by(|a, b| a.name.cmp(&b.name));
    result
}
/// Frank's own skills under `~/.frank/skills`, as `skill_files::scan` reads them.
fn frank_skill_entries_uncached(root: &Path) -> Vec<Entry> {
    skill_files::scan(root)
        .unwrap_or_default()
        .into_iter()
        .map(|skill| Entry {
            kind: "skill".into(),
            name: skill.name,
            provides: skill.description,
            path: display_path(&skill.file),
            note: "frank".into(),
            state: "n/a".into(),
            identity: String::new(),
        })
        .collect()
}

/// Foreign harness extensions, read from each harness's own folder by the `extension_sources` modules: pi TS
/// modules under `~/.pi/agent/extensions`, opencode JS plugins under `~/.config/opencode`, Claude Code's home under
/// `~/.claude`, and jcode skills under `~/.jcode/skills`.
fn foreign_extension_entries_uncached() -> Vec<Entry> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    let mut result = Vec::new();
    let mut push = |source: &str, root: &Path, rows: Vec<SourceRow>| {
        for row in rows {
            result.push(Entry {
                kind: format!("{source} extension"),
                name: row.name,
                provides: String::new(),
                path: display_path(root),
                note: format!("{} tools", row.tools),
                state: "n/a".into(),
                identity: String::new(),
            });
        }
    };
    let pi_root = home.join(".pi/agent/extensions");
    push("pi", &pi_root, pi_extensions::rows(&pi_root));
    let opencode_root = home.join(".config/opencode");
    push("opencode", &opencode_root, opencode_plugins::rows(&opencode_root));
    let claude_root = home.join(".claude");
    push("Claude Code", &claude_root, claude_home::rows(&claude_root));
    // A jcode skill is exposed as one tool.
    let jcode_root = home.join(".jcode/skills");
    let jcode_rows: Vec<SourceRow> = skill_files::scan(&jcode_root)
        .unwrap_or_default()
        .into_iter()
        .map(|skill| SourceRow {
            name: skill.name,
            tools: 1,
        })
        .collect();
    push("jcode", &jcode_root, jcode_rows);
    result
}

fn entries_uncached(plugin_entries: &[Entry]) -> Vec<Entry> {
    let mut result = plugin_entries.to_vec();
    result.extend(hook_entries_uncached());
    if let Some(path) = skills_dir() {
        result.extend(skill_entries_uncached(&path, "omp"));
    }
    if let Some(path) = managed_skills_dir() {
        result.extend(skill_entries_uncached(&path, "managed"));
    }
    if let Some(path) = own_skills_dir() {
        result.extend(frank_skill_entries_uncached(&path));
    }
    result.extend(foreign_extension_entries_uncached());
    result
}

#[derive(Default)]
struct ExtensionSnapshot {
    loaded: bool,
    entries: Vec<Entry>,
    plugins: Vec<Entry>,
    mcp: Vec<Entry>,
}

fn extension_snapshot() -> ExtensionSnapshot {
    let plugins = plugin_entries_uncached();
    ExtensionSnapshot {
        loaded: true,
        entries: entries_uncached(&plugins),
        plugins,
        mcp: mcp_servers_uncached(),
    }
}

/// Replaces the snapshot a host already computed. The host that publishes its own extension rows
/// before each paint is the writer; the disk refresher stays for old Frank's own binary.
pub fn publish_snapshot(loaded: bool, entries: Vec<Entry>, plugins: Vec<Entry>, mcp: Vec<Entry>) {
    let cache = EXTENSIONS_CACHE.get_or_init(|| Mutex::new(Arc::new(ExtensionSnapshot::default())));
    if let Ok(mut cached) = cache.lock() {
        *cached = Arc::new(ExtensionSnapshot { loaded, entries, plugins, mcp });
    }
}

static EXTENSIONS_CACHE: OnceLock<Mutex<Arc<ExtensionSnapshot>>> = OnceLock::new();
static EXTENSIONS_REFRESHER: OnceLock<()> = OnceLock::new();
const EXTENSIONS_REFRESH_INTERVAL: Duration = Duration::from_secs(3);

fn extension_stamp() -> (usize, SystemTime) {
    let Some(home) = home_dir() else {
        return (0, SystemTime::UNIX_EPOCH);
    };
    let roots = [
        home.join(".pi/agent/extensions"),
        home.join(".config/opencode/plugin"),
        home.join(".config/opencode/plugins"),
        home.join(".config/opencode/opencode.json"),
        home.join(".config/opencode/opencode.jsonc"),
        home.join(".claude"),
        home.join(".jcode/skills"),
        crate::panel_assets::agent_dir().join("hooks"),
        crate::panel_assets::agent_dir().join("skills"),
        crate::panel_assets::agent_dir().join("managed-skills"),
        home.join(".frank/skills"),
        home.join(".omp/agent/mcp.json"),
    ];
    roots
        .iter()
        .flat_map(|root| {
            if root.is_file() {
                vec![root.clone()]
            } else {
                stamp_paths_under(root, 0)
            }
        })
        .chain(std::iter::once(home.join(".omp/agent")))
        .chain(plugin_stamp_paths(&home.join(".omp/agent")))
        .filter_map(|path| fs::metadata(path).ok()?.modified().ok())
        .fold((0, SystemTime::UNIX_EPOCH), |(count, max), mtime| {
            (count + 1, max.max(mtime))
        })
}
fn cached_extensions() -> Arc<ExtensionSnapshot> {
    let cache = EXTENSIONS_CACHE.get_or_init(|| Mutex::new(Arc::new(ExtensionSnapshot::default())));
    EXTENSIONS_REFRESHER.get_or_init(|| {
        thread::spawn(|| {
            let mut seen: Option<(usize, SystemTime)> = None;
            loop {
                if !crate::ui::tab_gate::is_visible("Extensions") {
                    crate::ui::tab_gate::wait_visible("Extensions");
                }
                let stamp = extension_stamp();
                if seen != Some(stamp) {
                    let snapshot = extension_snapshot();
                    if let Some(cache) = EXTENSIONS_CACHE.get()
                        && let Ok(mut cached) = cache.lock() {
                            *cached = Arc::new(snapshot);
                        }
                    seen = Some(stamp);
                }
                thread::sleep(EXTENSIONS_REFRESH_INTERVAL);
            }
        });
    });
    cache
        .lock()
        .map(|snapshot| Arc::clone(&snapshot))
        .unwrap_or_else(|_| Arc::new(ExtensionSnapshot::default()))
}

fn entries(test_mode: bool) -> Vec<Entry> {
    if test_mode {
        return entries_uncached(&plugin_entries_uncached());
    }
    cached_extensions().entries.to_vec()
}

fn section(title: &str, width: usize, right: &str) -> Line<'static> {
    kit::section_header(title, width, right)
}

fn plugins(width: usize, selected: usize, plugins: &[Entry], offset: usize, live: bool) -> Vec<Line<'static>> {
    let total = plugins.len();
    let loaded = plugins.iter().filter(|plugin| plugin.state == "loaded").count();
    let enabled = runtime::enabled_plugin_count(&plugins.iter().map(|plugin| (plugin.name.as_str(), plugin.identity.as_str())).collect::<Vec<_>>(), live);
    let mut lines = vec![
        section("Plugins", width, &format!("{loaded}/{total} loaded · {enabled}/{total} enabled")),
        Line::default(),
    ];
    for (index, plugin) in plugins.iter().enumerate() {
        let mut spans = vec![
            Span::styled("● ", Style::default().fg(Color::Rgb(95, 215, 95))),
            Span::styled(plugin.name.clone(), Style::default().fg(Color::Rgb(220, 220, 220))),
        ];
        if !plugin.note.is_empty() {
            spans.push(Span::styled(format!("  v{}", plugin.note), Style::default().fg(kit::DIM)));
        }
        if let Some(status) = live.then(|| runtime::plugin_enabled_span(&plugin.name, &plugin.identity)).flatten() {
            spans.push(status);
        }
        spans.push(Span::styled(format!("  {}", plugin.state), Style::default().fg(kit::DIM)));
        spans.push(Span::styled(format!("  {}", plugin.path), Style::default().fg(kit::DIM)));
        if selected == offset + index {
            for span in &mut spans { span.style = span.style.bg(Color::Indexed(237)); }
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::default());
    lines
}

fn harnesses(width: usize, selected: usize, entries: &[Entry]) -> Vec<Line<'static>> {
    let extensions = entries.iter().enumerate().filter(|(_, e)| e.kind == "omp hook" || e.kind == "skill").collect::<Vec<_>>();
    let hooks = extensions.iter().filter(|(_, entry)| entry.kind == "omp hook");
    let pre_hooks = hooks.clone().filter(|(_, entry)| entry.provides == "pre").count();
    let post_hooks = hooks.filter(|(_, entry)| entry.provides == "post").count();
    let omp_skills = entries.iter().filter(|entry| entry.kind == "skill" && entry.note == "omp").count();
    let own_skills = entries.iter().filter(|entry| entry.kind == "skill" && entry.note == "frank").count();
    let pi_count = entries.iter().filter(|entry| entry.kind == "pi extension").count();
    let opencode_count = entries.iter().filter(|entry| entry.kind == "opencode extension").count();
    let claude_count = entries.iter().filter(|entry| entry.kind == "Claude Code extension").count();
    let jcode_count = entries.iter().filter(|entry| entry.kind == "jcode extension").count();
    let mut lines = vec![section("Harness Extensions", width, "imported"), Line::default()];
    for (origin, rows) in [
        ("Frank", vec![format!("skills · {own_skills}")]),
        ("omp", vec![format!("hooks · pre {pre_hooks} · post {post_hooks}"), format!("skills · {omp_skills}")]),
        ("Claude Code", vec![format!("extensions · {claude_count}")]),
        ("pi", vec![format!("extensions · {pi_count} files")]),
        ("opencode", vec![format!("plugins · {opencode_count}")]),
        ("jcode", vec![format!("skills · {jcode_count}")]),
    ] {
        lines.push(Line::from(Span::styled(origin, Style::default().fg(kit::HEADER).add_modifier(Modifier::BOLD))));
        for (index, name) in rows.iter().enumerate() {
            let prefix = if index + 1 == rows.len() { "  └─ " } else { "  ├─ " };
            let mut line = Line::from(Span::styled(format!("{prefix}{name}"), Style::default().fg(Color::Rgb(220, 220, 220))));
            let selected_row = match (origin, index) {
                ("Frank", 0) => extensions.iter().any(|(entry_index, entry)| selected == *entry_index && entry.note == "frank"),
                ("omp", 0) => extensions.iter().any(|(entry_index, entry)| selected == *entry_index && entry.kind == "omp hook"),
                ("omp", 1) => extensions.iter().any(|(entry_index, entry)| selected == *entry_index && entry.kind == "skill" && entry.note == "omp"),
                _ => false,
            };
            if selected_row {
                line.spans.iter_mut().for_each(|span| span.style = span.style.bg(Color::Indexed(237)));
            }
            lines.push(line);
        }
    }
    lines.push(Line::default());
    lines
}

fn mcp_config_files() -> Vec<PathBuf> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    [home.join(".omp/agent/mcp.json")]
        .into_iter()
        .filter(|path| path.is_file())
        .collect()
}

fn mcp_servers_uncached() -> Vec<Entry> {
    let prefs = crate::prefs::ChatPrefs::load(&crate::prefs::prefs_path_for_session(None));
    let mut result = Vec::new();
    for path in mcp_config_files() {
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(config) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        // Only a recognized wrapper key holds servers; a bare top-level
        // object would treat metadata keys as servers.
        let servers = config
            .get("mcpServers")
            .or_else(|| config.get("mcp_servers"))
            .and_then(serde_json::Value::as_object);
        let Some(servers) = servers else {
            continue;
        };
        for (name, server) in servers {
            let transport = if server.get("url").and_then(serde_json::Value::as_str).is_some() {
                "http"
            } else if server.get("command").and_then(serde_json::Value::as_str).is_some() {
                "stdio"
            } else {
                ""
            };
            result.push(Entry {
                kind: "mcp".into(),
                name: name.clone(),
                provides: transport.to_owned(),
                path: display_path(&path),
                note: "n/a tools · n/a latency".into(),
                state: if prefs.extension_disabled(&format!("mcp:{name}")) {
                    "disabled"
                } else {
                    "configured"
                }
                .into(),
                identity: String::new(),
            });
        }
    }
    result
}

fn mcp_lines(
    width: usize,
    selected: usize,
    servers: &[Entry],
    offset: usize,
    live: bool,
) -> Vec<Line<'static>> {
    let mut lines = vec![section("MCP Servers", width, "transport · tools"), Line::default()];
    for (index, server) in servers.iter().enumerate() {
        let mut spans = vec![
            kit::state_dot("queue"),
            Span::raw(" "),
            Span::styled(server.name.clone(), Style::default().fg(Color::Rgb(220, 220, 220))),
        ];
        let tools = if live { runtime::mcp_tools(&server.name) } else { None };
        let transport = server.provides.as_str();
        let text = match (transport, tools) {
            ("", Some(count)) => format!("  {count} tools"),
            (transport, Some(count)) => format!("  {transport}  {count} tools"),
            ("", None) => "  n/a tools".to_owned(),
            (transport, None) => format!("  {transport}  n/a tools"),
        };
        spans.push(Span::styled(text, Style::default().fg(kit::DIM)));
        if selected == offset + index {
            for span in &mut spans { span.style = span.style.bg(Color::Indexed(237)); }
        }
        lines.push(Line::from(spans));
        lines.push(Line::from(Span::styled(format!("    {}", server.state), Style::default().fg(kit::DIM))));
    }
    if live {
        let configured = servers.iter().map(|server| server.name.clone()).collect::<Vec<_>>();
        lines.extend(runtime::published_mcp_rows(&configured));
    }
    lines.push(Line::default());
    lines
}

fn skills(width: usize, selected: usize, entries: &[Entry], offset: usize, live: bool) -> Vec<Line<'static>> {
    let skill_entries = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.kind == "skill");
    let count_of = |source: &str| skill_entries.clone().filter(|(_, e)| e.note == source).count();
    let (omp, managed, frank) = (count_of("omp"), count_of("managed"), count_of("frank"));
    let sources = [("frank", frank, "skills"), ("omp", omp, "skills"), ("managed", managed, "skills")];
    let total = (omp + managed + frank).max(1);
    let mut lines = vec![section("Skills", width, "used today"), Line::default()];
    for (source, count, _) in sources {
        let mut spans = vec![Span::styled(format!("  {source:<13}"), Style::default().fg(kit::DIM))];
        let mut bar = kit::bar(count as f64 / total as f64, width.saturating_sub(25).max(4), &kit::HEAT);
        spans.append(&mut bar.spans);
        spans.push(Span::raw(format!(" {count:>2}")));
        lines.push(Line::from(spans));
    }
    lines.extend(runtime::invocations_block(live));
    lines.push(Line::default());
    for (entry_index, entry) in skill_entries {
        let mut spans = vec![Span::styled(format!("  {:<13}", entry.name), Style::default().fg(Color::Rgb(220, 220, 220)))];
        if selected == offset + entry_index {
            for span in &mut spans { span.style = span.style.bg(Color::Indexed(237)); }
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::default());
    lines
}

fn detail(width: usize, selected: usize, entries: &[Entry]) -> Vec<Line<'static>> {
    let Some(entry) = entries.get(selected) else {
        return Vec::new();
    };
    let mut lines = vec![
        section("Selected Detail", width, &entry.kind),
        Line::default(),
    ];
    lines.push(Line::from(Span::styled(
        entry.name.clone(),
        Style::default()
            .fg(kit::HEADER)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(vec![
        Span::styled("Provides ", Style::default().fg(kit::DIM)),
        Span::raw(entry.provides.clone()),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Path     ", Style::default().fg(kit::DIM)),
        Span::raw(entry.path.clone()),
    ]));
    if entry.state == "failed" {
        lines.push(Line::from(vec![Span::styled("Error    ", Style::default().fg(Color::Rgb(255, 95, 95))), Span::raw(entry.note.clone())]));
    } else if !entry.note.is_empty() && entry.kind != "plugin" && entry.kind != "skill" && entry.kind != "mcp" {
        lines.push(Line::from(vec![Span::styled("Note     ", Style::default().fg(kit::DIM)), Span::raw(entry.note.clone())]));
    } else {
        lines.push(Line::from(Span::styled("Load errors  none", Style::default().fg(kit::DIM))));
    }
    lines
}

fn section_rows(width: usize, snapshot: &ExtensionSnapshot) -> usize {
    if !snapshot.loaded {
        return 3;
    }
    let entries = snapshot.entries.as_slice();
    let plugin_entries = snapshot.plugins.as_slice();
    let mcp_servers = snapshot.mcp.as_slice();
    let selected = SELECTED
        .with(Cell::get)
        .min(entries.len().saturating_sub(1));
    if width >= 100 {
        let gap = 3;
        let left_width = (width - gap) / 2;
        let right_width = width - left_width - gap;
        let left = [
            plugins(left_width, selected, plugin_entries, 0, true),
            harnesses(left_width, selected, entries),
        ]
        .concat();
        let mut right = [
            mcp_lines(
                right_width,
                selected,
                mcp_servers,
                entries.len().saturating_sub(mcp_servers.len()),
                true,
            ),
            skills(right_width, selected, entries, 0, true),
        ]
        .concat();
        if DETAIL.with(Cell::get) {
            right.push(Line::default());
            right.extend(detail(right_width, selected, entries));
        }
        2 + left.len().max(right.len())
    } else {
        let mut rows = 2
            + plugins(width, selected, plugin_entries, 0, true).len()
            + harnesses(width, selected, entries).len()
            + mcp_lines(
                width,
                selected,
                mcp_servers,
                entries.len().saturating_sub(mcp_servers.len()),
                true,
            )
            .len()
            + skills(width, selected, entries, 0, true).len();
        if DETAIL.with(Cell::get) {
            rows += 1 + detail(width, selected, entries).len();
        }
        rows
    }
}
pub fn handle_key(key: KeyCode) -> bool {
    handle_key_with_test_mode(key, false) || super::skills::handle_key(key)
}

pub fn render(frame: &mut Frame<'_>, area: Rect) {
    let parts = Layout::vertical([Constraint::Percentage(60), Constraint::Percentage(40)]).split(area);
    render_body(frame, parts[0]);
    super::hooks::render(frame, parts[1], super::Pane::Embedded);
}

fn render_body(frame: &mut Frame<'_>, area: Rect) {
    let snapshot = cached_extensions();
    let extension_height = section_rows(area.width as usize, &snapshot);
    let first_height = extension_height.min(usize::from(area.height)) as u16;
    render_extensions_section(frame, Rect::new(area.x, area.y, area.width, first_height));
    let remaining = area.height.saturating_sub(first_height);
    if remaining == 0 {
        return;
    }
    Paragraph::new(Line::from(Span::styled(
        "── Skills ──",
        Style::default().fg(kit::HEADER).add_modifier(Modifier::BOLD),
    )))
    .render(
        Rect::new(area.x, area.y + first_height, area.width, 1),
        frame.buffer_mut(),
    );
    super::skills::render(
        frame,
        Rect::new(
            area.x,
            area.y + first_height + 1,
            area.width,
            remaining.saturating_sub(1),
        ),
    );
}
fn render_extensions_section(frame: &mut Frame<'_>, area: Rect) {
    let snapshot = cached_extensions();
    let entries = snapshot.entries.as_slice();
    let plugin_entries = snapshot.plugins.as_slice();
    let mcp_servers = snapshot.mcp.as_slice();
    let width = area.width as usize;
    let height = area.height as usize;
    let selected = SELECTED
        .with(Cell::get)
        .min(entries.len().saturating_sub(1));
    let show_detail = DETAIL.with(Cell::get);
    let head = vec![
        section("Extensions", width, "plugins · harnesses · MCP · skills"),
        Line::default(),
    ];
    let mut lines = head;
    if !snapshot.loaded {
        lines.push(Line::from(Span::styled(
            "Loading extensions…",
            Style::default().fg(kit::DIM),
        )));
        Paragraph::new(lines).render(area, frame.buffer_mut());
        return;
    }
    if width >= 100 {
        let gap = 3usize;
        let left_width = (width - gap) / 2;
        let right_width = width - left_width - gap;
        let left = [
            plugins(left_width, selected, plugin_entries, 0, true),
            harnesses(left_width, selected, entries),
        ]
        .concat();
        let mut right = [
            mcp_lines(
                right_width,
                selected,
                mcp_servers,
                entries.len().saturating_sub(mcp_servers.len()),
                true,
            ),
            skills(right_width, selected, entries, 0, true),
        ]
        .concat();
        if show_detail {
            right.push(Line::default());
            right.extend(detail(right_width, selected, entries));
        }
        let rows = height.saturating_sub(2).min(left.len().max(right.len()));
        Paragraph::new(lines).render(
            Rect {
                x: area.x,
                y: area.y,
                width: area.width,
                height: 2.min(area.height),
            },
            frame.buffer_mut(),
        );
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(left_width as u16),
                Constraint::Length(gap as u16),
                Constraint::Min(0),
            ])
            .split(Rect {
                x: area.x,
                y: area.y + 2,
                width: area.width,
                height: rows as u16,
            });
        Paragraph::new(left).render(chunks[0], frame.buffer_mut());
        Paragraph::new(
            (0..rows)
                .map(|_| {
                    Line::from(vec![
                        Span::raw(" "),
                        Span::styled("│", Style::default().fg(kit::LINE)),
                        Span::raw(" "),
                    ])
                })
                .collect::<Vec<_>>(),
        )
        .render(chunks[1], frame.buffer_mut());
        Paragraph::new(right).render(chunks[2], frame.buffer_mut());
    } else {
        lines.extend(plugins(width, selected, plugin_entries, 0, true));
        lines.extend(harnesses(width, selected, entries));
        lines.extend(mcp_lines(
            width,
            selected,
            mcp_servers,
            entries.len().saturating_sub(mcp_servers.len()),
            true,
        ));
        lines.extend(skills(width, selected, entries, 0, true));
        if show_detail {
            lines.push(Line::default());
            lines.extend(detail(width, selected, entries));
        }
        Paragraph::new(lines).render(area, frame.buffer_mut());
    }
}

fn handle_key_with_test_mode(key: KeyCode, test_mode: bool) -> bool {
    let len = entries(test_mode).len();
    match key {
        KeyCode::Char('j') | KeyCode::Down => {
            SELECTED.with(|selected| selected.set((selected.get() + 1).min(len.saturating_sub(1))))
        }
        KeyCode::Char('k') | KeyCode::Up => {
            SELECTED.with(|selected| selected.set(selected.get().saturating_sub(1)))
        }
        KeyCode::Enter | KeyCode::Char(' ') => DETAIL.with(|detail| detail.set(!detail.get())),
        KeyCode::Char('e') => toggle_selected_enabled(test_mode, len),
        _ => return false,
    }
    true
}
fn toggle_selected_enabled(test_mode: bool, len: usize) {
    if test_mode || len == 0 {
        return;
    }
    let entries = entries(false);
    let selected = SELECTED.with(Cell::get).min(len - 1);
    let Some(key) = entries.get(selected).and_then(entry_key) else {
        return;
    };
    let prefs_path = crate::prefs::prefs_path_for_session(None);
    let mut prefs = crate::prefs::ChatPrefs::load(&prefs_path);
    let disabled = !prefs.extension_disabled(&key);
    prefs.set_extension_disabled(&key, disabled);
    if prefs.save(&prefs_path).is_ok()
        && let Some(cache) = EXTENSIONS_CACHE.get()
            && let Ok(mut cached) = cache.lock() {
                *cached = Arc::new(extension_snapshot());
            }
}

fn entry_key(entry: &Entry) -> Option<String> {
    match entry.kind.as_str() {
        "mcp" => Some(format!("mcp:{}", entry.name)),
        "plugin" => {
            let lock_name = if entry.identity.is_empty() { &entry.name } else { &entry.identity };
            Some(format!("plugin:{lock_name}"))
        }
        _ => None,
    }
}


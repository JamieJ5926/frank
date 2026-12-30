use std::cell::Cell;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime};

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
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

/// What the cursor can stand on, in the order it walks them: a plugin, an omp hook (on its `hooks · pre · post` line), an
/// MCP server, a skill row of the Skills counts, or a row of the lower Skills list. Foreign harness entries are counts only.
#[derive(Clone, Copy)]
enum Stop {
    Plugin(usize),
    Entry(usize),
    Mcp(usize),
    Listed(usize),
}

/// The lines one part of the body paints, and the cursor stops among them, each with its line in that part.
type Section = (Vec<Line<'static>>, Vec<(usize, Stop)>);

/// The Extensions tab's upper pane at one width: its lines, its cursor stops with their lines in drawn order, and the
/// cursor's index among those stops (clamped to the last one; 0 when there are none).
struct Body {
    lines: Vec<Line<'static>>,
    stops: Vec<(usize, Stop)>,
    cursor: usize,
}

impl Body {
    /// The stop the cursor stands on.
    fn stop(&self) -> Option<Stop> {
        self.stops.get(self.cursor).map(|&(_, stop)| stop)
    }
}

/// The width the keys lay the body out at: the stops and their order are the same at every width.
const ONE_COLUMN: usize = 99;

fn section(title: &str, width: usize, right: &str) -> Line<'static> {
    kit::section_header(title, width, right)
}

fn highlight(line: &mut Line<'static>) {
    for span in &mut line.spans {
        span.style = span.style.bg(Color::Indexed(237));
    }
}

/// Highlights the cursor's stop at `index` among the section's own stops, and returns it.
fn highlight_stop(section: &mut Section, index: usize) -> Option<Stop> {
    let &(line, stop) = section.1.get(index)?;
    highlight(&mut section.0[line]);
    Some(stop)
}

/// The sections stacked one under another, their stops moved down to the lines they sit on.
fn join(sections: impl IntoIterator<Item = Section>) -> Section {
    let mut lines = Vec::new();
    let mut stops = Vec::new();
    for (section_lines, section_stops) in sections {
        let at = lines.len();
        stops.extend(section_stops.into_iter().map(|(line, stop)| (at + line, stop)));
        lines.extend(section_lines);
    }
    (lines, stops)
}

/// Two columns side by side, each clipped to its width, with the `│` rule between them on every row.
fn side_by_side(left: Vec<Line<'static>>, right: Vec<Line<'static>>, left_width: usize, right_width: usize) -> Vec<Line<'static>> {
    let rows = left.len().max(right.len());
    let mut left = left;
    let mut right = right;
    left.resize_with(rows, Line::default);
    right.resize_with(rows, Line::default);
    left.into_iter()
        .zip(right)
        .map(|(left, right)| {
            let left = kit::clip_line(left, left_width);
            let pad = left_width.saturating_sub(left.width());
            let mut spans = left.spans;
            spans.push(Span::raw(" ".repeat(pad)));
            spans.push(Span::raw(" "));
            spans.push(Span::styled("│", Style::default().fg(kit::LINE)));
            spans.push(Span::raw(" "));
            spans.extend(kit::clip_line(right, right_width).spans);
            Line::from(spans)
        })
        .collect()
}

fn plugins(width: usize, plugins: &[Entry], live: bool) -> Section {
    let total = plugins.len();
    let loaded = plugins.iter().filter(|plugin| plugin.state == "loaded").count();
    let enabled = runtime::enabled_plugin_count(&plugins.iter().map(|plugin| (plugin.name.as_str(), plugin.identity.as_str())).collect::<Vec<_>>(), live);
    let mut lines = vec![
        section("Plugins", width, &format!("{loaded}/{total} loaded · {enabled}/{total} enabled")),
        Line::default(),
    ];
    let mut stops = Vec::with_capacity(plugins.len());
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
        stops.push((lines.len(), Stop::Plugin(index)));
        lines.push(Line::from(spans));
    }
    lines.push(Line::default());
    (lines, stops)
}

fn harnesses(width: usize, entries: &[Entry]) -> Section {
    let hooks = entries.iter().filter(|entry| entry.kind == "omp hook");
    let pre_hooks = hooks.clone().filter(|entry| entry.provides == "pre").count();
    let post_hooks = hooks.filter(|entry| entry.provides == "post").count();
    // Each omp hook is a cursor stop, and every one of them highlights the hooks count line.
    let hook_stops: Vec<Stop> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.kind == "omp hook")
        .map(|(index, _)| Stop::Entry(index))
        .collect();
    let omp_skills = entries.iter().filter(|entry| entry.kind == "skill" && entry.note == "omp").count();
    let own_skills = entries.iter().filter(|entry| entry.kind == "skill" && entry.note == "frank").count();
    let pi_count = entries.iter().filter(|entry| entry.kind == "pi extension").count();
    let opencode_count = entries.iter().filter(|entry| entry.kind == "opencode extension").count();
    let claude_count = entries.iter().filter(|entry| entry.kind == "Claude Code extension").count();
    let jcode_count = entries.iter().filter(|entry| entry.kind == "jcode extension").count();
    let mut lines = vec![section("Harness Extensions", width, "imported"), Line::default()];
    let mut stops = Vec::new();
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
            if (origin, index) == ("omp", 0) {
                stops.extend(hook_stops.iter().map(|&stop| (lines.len(), stop)));
            }
            lines.push(Line::from(Span::styled(format!("{prefix}{name}"), Style::default().fg(Color::Rgb(220, 220, 220)))));
        }
    }
    lines.push(Line::default());
    (lines, stops)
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

fn mcp_lines(width: usize, servers: &[Entry], live: bool) -> Section {
    let mut lines = vec![section("MCP Servers", width, "transport · tools"), Line::default()];
    let mut stops = Vec::with_capacity(servers.len());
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
        stops.push((lines.len(), Stop::Mcp(index)));
        lines.push(Line::from(spans));
        lines.push(Line::from(Span::styled(format!("    {}", server.state), Style::default().fg(kit::DIM))));
    }
    if live {
        let configured = servers.iter().map(|server| server.name.clone()).collect::<Vec<_>>();
        lines.extend(runtime::published_mcp_rows(&configured));
    }
    lines.push(Line::default());
    (lines, stops)
}

fn skills(width: usize, entries: &[Entry], live: bool) -> Section {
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
    let mut stops = Vec::new();
    for (entry_index, entry) in skill_entries {
        stops.push((lines.len(), Stop::Entry(entry_index)));
        lines.push(Line::from(Span::styled(format!("  {:<13}", entry.name), Style::default().fg(Color::Rgb(220, 220, 220)))));
    }
    lines.push(Line::default());
    (lines, stops)
}

/// The Selected Detail of the cursor's stop: a lower-list skill shows its name, description and source, any other stop its
/// entry. Empty when the stop names nothing.
fn detail(width: usize, stop: Stop, snapshot: &ExtensionSnapshot, listed: &[(usize, super::skills::SkillEntry)]) -> Vec<Line<'static>> {
    if let Stop::Listed(index) = stop {
        let Some((_, skill)) = listed.get(index) else {
            return Vec::new();
        };
        return vec![
            section("Selected Detail", width, "skill"),
            Line::default(),
            Line::from(Span::styled(skill.name.clone(), Style::default().fg(kit::HEADER).add_modifier(Modifier::BOLD))),
            Line::from(vec![Span::styled("Provides ", Style::default().fg(kit::DIM)), Span::raw(skill.description.clone())]),
            Line::from(vec![Span::styled("Source   ", Style::default().fg(kit::DIM)), Span::raw(skill.source)]),
        ];
    }
    let Some(entry) = stop_entry(stop, snapshot) else {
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

/// The entry a stop names, when it names one of the snapshot's entries (a lower-list row names a skill, not an entry).
fn stop_entry(stop: Stop, snapshot: &ExtensionSnapshot) -> Option<&Entry> {
    match stop {
        Stop::Plugin(index) => snapshot.plugins.get(index),
        Stop::Entry(index) => snapshot.entries.get(index),
        Stop::Mcp(index) => snapshot.mcp.get(index),
        Stop::Listed(_) => None,
    }
}

/// The Extensions tab's whole upper pane at `width` cells, with the cursor at `requested` (clamped). The Skills list is
/// built from the same cache the Skills tab reads, filtered by the Skills filter.
fn body(snapshot: &ExtensionSnapshot, width: usize, requested: usize) -> Body {
    let entries = snapshot.entries.as_slice();
    let wide = snapshot.loaded && width >= 100;
    let gap = 3;
    let left_width = width.saturating_sub(gap) / 2;
    let right_width = width.saturating_sub(left_width + gap);
    let mut left: Section = if !snapshot.loaded {
        (vec![Line::from(Span::styled("Loading extensions…", Style::default().fg(kit::DIM)))], Vec::new())
    } else if wide {
        join([plugins(left_width, &snapshot.plugins, true), harnesses(left_width, entries)])
    } else {
        join([
            plugins(width, &snapshot.plugins, true),
            harnesses(width, entries),
            mcp_lines(width, &snapshot.mcp, true),
            skills(width, entries, true),
        ])
    };
    let mut right: Section = if wide {
        join([mcp_lines(right_width, &snapshot.mcp, true), skills(right_width, entries, true)])
    } else {
        (Vec::new(), Vec::new())
    };
    let left_count = left.1.len();
    let section_stops = left_count + right.1.len();
    let mut list = super::skills::list(width);
    let total = section_stops + list.rows.len();
    let cursor = requested.min(total.saturating_sub(1));
    let mut found = None;
    if cursor < left_count {
        found = highlight_stop(&mut left, cursor);
    } else if cursor < section_stops {
        found = highlight_stop(&mut right, cursor - left_count);
    } else if let Some(line) = list.rows.get(cursor - section_stops).map(|&(line, _)| line) {
        highlight(&mut list.lines[line]);
        found = Some(Stop::Listed(cursor - section_stops));
    }
    if let Some(stop) = found && DETAIL.with(Cell::get) {
        let detail_width = if wide { right_width } else { width };
        let extra = detail(detail_width, stop, snapshot, &list.rows);
        let target = if wide { &mut right } else { &mut left };
        target.0.push(Line::default());
        target.0.extend(extra);
    }
    let mut lines = vec![section("Extensions", width, "plugins · harnesses · MCP · skills"), Line::default()];
    let base = lines.len();
    let mut stops: Vec<(usize, Stop)> = left
        .1
        .iter()
        .chain(&right.1)
        .map(|&(line, stop)| (base + line, stop))
        .collect();
    if wide {
        lines.extend(side_by_side(left.0, right.0, left_width, right_width));
    } else {
        lines.extend(left.0);
    }
    lines.push(Line::from(Span::styled("── Skills ──", Style::default().fg(kit::HEADER).add_modifier(Modifier::BOLD))));
    let listed_at = lines.len();
    stops.extend(list.rows.iter().enumerate().map(|(index, &(line, _))| (listed_at + line, Stop::Listed(index))));
    lines.extend(list.lines);
    Body { lines, stops, cursor }
}

/// The body the keys walk, laid out one column wide.
fn cursor_body(snapshot: &ExtensionSnapshot) -> Body {
    body(snapshot, ONE_COLUMN, SELECTED.with(Cell::get))
}

/// The body line of the cursor when the tab is painted `width` cells wide, two columns narrower when the last paint
/// overflowed the panel (`overflowed`), as `render_scratch_scrolled` paints it then.
pub(super) fn cursor_line(width: u16, overflowed: bool) -> Option<usize> {
    let width = if overflowed { width.saturating_sub(2) } else { width };
    let snapshot = cached_extensions();
    let upper = body(&snapshot, usize::from(width), SELECTED.with(Cell::get));
    upper.stops.get(upper.cursor).map(|&(line, _)| line)
}

pub fn handle_key(key: KeyCode, page: usize) -> bool {
    // A key that opens or changes the cursor's row only brings back a row the wheel scrolled off screen, and stops there.
    if matches!(key, KeyCode::Enter | KeyCode::Char(' ' | 'e')) && super::reveal_hidden_cursor() {
        return true;
    }
    match key {
        KeyCode::Char('j' | 'k') | KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End => {
            move_cursor(key, page)
        }
        KeyCode::Enter | KeyCode::Char(' ') => {
            DETAIL.with(|detail| detail.set(!detail.get()));
            true
        }
        KeyCode::Char('e') => {
            let snapshot = cached_extensions();
            toggle_selected_enabled(cursor_body(&snapshot).stop(), &snapshot);
            true
        }
        _ => super::skills::handle_key(key),
    }
}

/// Moves the cursor one stop, a page, or to either end. A move that leaves the cursor where it was returns false, so the
/// page scroll takes the key.
fn move_cursor(key: KeyCode, page: usize) -> bool {
    let snapshot = cached_extensions();
    let upper = cursor_body(&snapshot);
    let last = upper.stops.len().saturating_sub(1);
    let at = upper.cursor;
    let next = match key {
        KeyCode::Char('j') | KeyCode::Down => (at + 1).min(last),
        KeyCode::Char('k') | KeyCode::Up => at.saturating_sub(1),
        KeyCode::PageDown => at.saturating_add(page).min(last),
        KeyCode::PageUp => at.saturating_sub(page),
        KeyCode::Home => 0,
        KeyCode::End => last,
        _ => at,
    };
    SELECTED.with(|selected| selected.set(next));
    next != at
}

pub fn render(frame: &mut Frame<'_>, area: Rect) {
    let snapshot = cached_extensions();
    let upper = body(&snapshot, usize::from(area.width), SELECTED.with(Cell::get));
    kit::paint_stacked(
        frame,
        area,
        |frame, area| frame.render_widget(Paragraph::new(upper.lines), area),
        |frame, area| super::hooks::render(frame, area, super::Pane::Embedded),
    );
}

fn toggle_selected_enabled(stop: Option<Stop>, snapshot: &ExtensionSnapshot) {
    let Some(key) = stop.and_then(|stop| stop_entry(stop, snapshot)).and_then(entry_key) else {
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

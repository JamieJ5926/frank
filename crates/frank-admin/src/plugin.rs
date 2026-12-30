use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use frank_runtime::runtime::setup::{Setup, plugins_dir};
use frank_loader::plugins as claude;

pub enum PluginCommand<'a> {
    Install(&'a OsStr),
    List,
    Remove(&'a str),
}

/// The lines to print and the warning lines, for one `/plugin` verb.
pub fn command(
    trust: Option<bool>,
    command: PluginCommand<'_>,
) -> Result<(Vec<String>, Vec<String>)> {
    let setup = Setup::load(trust)?;
    let root = plugins_dir(&setup.agent_dir);
    match command {
        PluginCommand::Install(source) => {
            // The chat surface has no lane_guarded wrapper; only the CLI wraps it. List is read-only.
            frank_config::app::refuse_lane_live_write(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV, &setup.app)?;
            let line = if Path::new(source).exists() {
                install_path(&root, source)?
            } else if let Some(source) = source.to_str() {
                let is_git_url = source.ends_with(".git")
                    || source.starts_with("git@")
                    || source.contains("://");
                if !is_git_url {
                    bail!("not a plugin path or git url: {source}");
                }
                install_git(&setup.agent_dir, &root, source)?
            } else {
                bail!("not a plugin path or git url: {}", source.display());
            };
            Ok((vec![line], Vec::new()))
        }
        PluginCommand::List => {
            let (lines, diagnostics) = listing(&setup.agent_dir, &setup.plugin_roots()?)?;
            Ok((lines, diagnostics))
        }
        PluginCommand::Remove(name) => {
            // The same guard Install takes: the chat surface has no lane_guarded wrapper.
            frank_config::app::refuse_lane_live_write(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV, &setup.app)?;
            remove(&setup.agent_dir, &root, name).map(|line| (vec![line], Vec::new()))
        }
    }
}

pub fn run(trust: Option<bool>, command: PluginCommand<'_>) -> Result<()> {
    let (lines, diagnostics) = self::command(trust, command)?;
    for line in diagnostics {
        eprintln!("frank: warning: {line}");
    }
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

/// The chat and headless surface: `""` lists, `add <source>` installs, `remove <name>` removes.
pub fn text(trust: Option<bool>, rest: &str) -> String {
    let rest = rest.trim();
    if rest.is_empty() {
        return match Setup::load(trust) {
            Ok(setup) => match setup.plugin_roots() {
                Ok(roots) => report(&setup.agent_dir, &roots),
                Err(error) => format!("Cannot list plugins: {error}"),
            },
            Err(error) => format!("Cannot list plugins: {error}"),
        };
    }
    let (verb, argument) = match rest.split_once(char::is_whitespace) {
        Some((verb, argument)) => (verb, argument.trim()),
        None => (rest, ""),
    };
    let command = match (verb, argument.is_empty()) {
        ("add", false) => PluginCommand::Install(OsStr::new(argument)),
        ("remove", false) => PluginCommand::Remove(argument),
        _ => return "Usage: /plugin [add <path|git-url> | remove <name>]".to_owned(),
    };
    let action = if verb == "add" { "install" } else { "remove" };
    match self::command(trust, command) {
        Ok((lines, warnings)) => lines
            .into_iter()
            .chain(warnings.into_iter().map(|line| format!("warning: {line}")))
            .collect::<Vec<_>>()
            .join("\n"),
        Err(error) => format!("Cannot {action} plugin: {error:#}"),
    }
}

/// Link a plugin folder at `source` into the plugins dir, named by its manifest.
fn install_path(root: &Path, source: &OsStr) -> Result<String> {
    let source = fs::canonicalize(source).context("cannot resolve plugin directory")?;
    let name = claude::manifest_name_result(&source).map_err(anyhow::Error::msg)?;
    check_name(&name)?;
    fs::create_dir_all(root)?;
    let target = root.join(&name);
    if target.exists() || fs::symlink_metadata(&target).is_ok() {
        bail!("plugin is already installed: {name}");
    }
    symlink(&source, &target)?;
    Ok(format!("Installed {name} from {}", source.display()))
}

/// Clone a git plugin into `<agent dir>/plugin-sources` and link it, named by its manifest.
fn install_git(agent_dir: &Path, root: &Path, source: &str) -> Result<String> {
    let trimmed = source.trim_end_matches('/');
    let url_name = trimmed
        .rsplit(['/', ':'])
        .next()
        .unwrap_or(trimmed)
        .trim_end_matches(".git");
    check_name(url_name)?;
    let sources = agent_dir.join("plugin-sources");
    fs::create_dir_all(&sources)?;
    let clone = sources.join(url_name);
    let link = root.join(url_name);
    if clone.exists() || link.exists() || fs::symlink_metadata(&link).is_ok() {
        bail!("plugin is already installed: {url_name}");
    }
    let output = std::process::Command::new("git")
        .args(["clone", "--depth", "1", "--"])
        .arg(source)
        .arg(&clone)
        .output()
        .context("cannot run git")?;
    if !output.status.success() {
        if clone.exists() {
            let _ = fs::remove_dir_all(&clone);
        }
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    // Every failure past the clone leaves no half install behind: the clone goes, so a retry
    // is not locked out by `plugin is already installed`.
    let line = install_cloned(root, &clone, source);
    if line.is_err() {
        let _ = fs::remove_dir_all(&clone);
    }
    line
}

/// The post-clone half of a git install: the manifest gate, the name and the link.
fn install_cloned(root: &Path, clone: &Path, source: &str) -> Result<String> {
    let name = claude::manifest_name_result(clone).map_err(anyhow::Error::msg)?;
    check_name(&name)?;
    fs::create_dir_all(root)?;
    let target = root.join(&name);
    if target.exists() || fs::symlink_metadata(&target).is_ok() {
        bail!("plugin is already installed: {name}");
    }
    let clone = fs::canonicalize(clone).context("cannot resolve the cloned plugin")?;
    symlink(&clone, &target)?;
    Ok(format!("Installed {name} from {source}"))
}

/// Remove a link, and its clone when the link points into `plugin-sources`.
fn remove(agent_dir: &Path, root: &Path, name: &str) -> Result<String> {
    check_name(name)?;
    let target = root.join(name);
    let metadata = fs::symlink_metadata(&target)
        .with_context(|| format!("plugin is not installed: {name}"))?;
    if !metadata.file_type().is_symlink() {
        bail!("refusing to remove a non-link plugin");
    }
    let link = fs::read_link(&target)?;
    fs::remove_file(target)?;
    // Both sides resolved: the raw link text may be relative, so an unresolved prefix compare
    // could read a path from another cwd and `remove_dir_all` it there.
    match fs::canonicalize(&link).ok().zip(fs::canonicalize(agent_dir.join("plugin-sources")).ok()) {
        Some((clone, sources)) if clone.starts_with(&sources) => {
            fs::remove_dir_all(clone)?;
        }
        _ => {}
    }
    Ok(format!("Removed {name}"))
}

fn symlink(source: &Path, target: &Path) -> Result<()> {
    #[cfg(unix)]
    std::os::unix::fs::symlink(source, target).context("cannot link plugin")?;
    #[cfg(not(unix))]
    std::os::windows::fs::symlink_dir(source, target).context("cannot link plugin")?;
    Ok(())
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'.' || c == b'_')
        || name == "."
        || name == ".."
    {
        bail!("invalid plugin name: {name}");
    }
    Ok(())
}

fn entries(root: &Path) -> Result<Vec<PathBuf>> {
    let read = match fs::read_dir(root) {
        Ok(read) => read,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut paths = read
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}

/// Every plugin folder, both kinds: the skill plugin links in `<agent>/plugins`, then the Claude
/// plugins found under `claude_roots`. Returns the lines and the Claude discovery diagnostics.
pub fn listing(agent_dir: &Path, claude_roots: &[PathBuf]) -> Result<(Vec<String>, Vec<String>)> {
    let mut lines = Vec::new();
    for path in entries(&plugins_dir(agent_dir))? {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        // The loader reads every child of the plugins dir as a plugin, so a folder that is not a
        // link is listed too, not an error that hides the rest.
        lines.push(match fs::read_link(&path) {
            Ok(target) => format!("{name}: skill plugin link, {}", target.display()),
            Err(_) if path.is_dir() => format!("{name}: skill plugin folder, {}", path.display()),
            Err(_) => format!("{name}: not loaded, {}", path.display()),
        });
    }
    let (plugins, diagnostics) = claude::discover(claude_roots);
    for plugin in &plugins {
        lines.push(format!(
            "{}: claude plugin, {}",
            plugin.name,
            plugin.root.display()
        ));
        let provides = plugin.provides();
        if provides.is_empty() {
            lines.push("  provides: nothing".to_owned());
        } else {
            lines.push(format!("  provides: {provides}"));
        }
        for (kind, dir) in plugin_dirs(plugin) {
            lines.push(format!("  {kind}: {}", dir.display()));
        }
    }
    Ok((lines, diagnostics))
}

/// The resource directories a Claude plugin supplies, for the listing.
fn plugin_dirs(plugin: &claude::Plugin) -> Vec<(&'static str, &PathBuf)> {
    [
        ("skills", &plugin.skills),
        ("commands", &plugin.commands),
        ("agents", &plugin.agents),
    ]
    .into_iter()
    .filter_map(|(kind, dir)| dir.as_ref().map(|dir| (kind, dir)))
    .collect()
}

/// The `/plugin` report: `listing`, with its diagnostics, or a line saying why it could not list.
pub fn report(agent_dir: &Path, claude_roots: &[PathBuf]) -> String {
    match listing(agent_dir, claude_roots) {
        Ok((lines, diagnostics)) if lines.is_empty() && diagnostics.is_empty() => {
            "No plugins are installed.".to_owned()
        }
        Ok((lines, diagnostics)) => lines
            .into_iter()
            .chain(
                diagnostics
                    .into_iter()
                    .map(|line| format!("warning: {line}")),
            )
            .collect::<Vec<_>>()
            .join("\n"),
        Err(error) => format!("Cannot list plugins: {error}"),
    }
}

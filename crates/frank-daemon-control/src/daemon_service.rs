//! `frank daemon install-service`: the launchd agent (macOS) or systemd user unit (Linux) that runs
//! `frank daemon start --foreground` and restarts it after a crash only. A clean exit stays down,
//! so `frank daemon stop` is not undone by the service manager.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

const LABEL: &str = "com.frank.daemon";

/// The launchd property list for the daemon. `KeepAlive` restarts it only after a non-zero exit;
/// `env` is the environment the daemon starts with, and an empty one adds no `EnvironmentVariables`.
pub fn unit_text_macos(frank: &Path, env: &[(String, String)], restart_secs: u64) -> String {
    let mut text = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{}</string>
    <string>daemon</string>
    <string>start</string>
    <string>--foreground</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ThrottleInterval</key>
  <integer>{restart_secs}</integer>
"#,
        xml_escape(&frank.display().to_string())
    );
    if !env.is_empty() {
        text.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n");
        for (name, value) in env {
            text.push_str(&format!(
                "    <key>{}</key>\n    <string>{}</string>\n",
                xml_escape(name),
                xml_escape(value)
            ));
        }
        text.push_str("  </dict>\n");
    }
    text.push_str("</dict>\n</plist>\n");
    text
}

/// The systemd user unit for the daemon: restarted on failure only, after `restart_secs`. `env` is
/// the environment the daemon starts with, the same entries the launchd plist carries. Each field is
/// quoted so a path with spaces stays one word; systemd reads `%` as a specifier and `$` as a variable
/// in `ExecStart`, so a literal `$` in the path is doubled.
pub fn unit_text_systemd(frank: &Path, env: &[(String, String)], restart_secs: u64) -> String {
    let mut text = format!(
        "[Unit]\nDescription=Frank daemon\n\n[Service]\nExecStart={} daemon start --foreground\n",
        systemd_word(&frank.display().to_string().replace('$', "$$"))
    );
    for (name, value) in env {
        text.push_str(&format!(
            "Environment={}\n",
            systemd_word(&format!("{name}={value}"))
        ));
    }
    text.push_str(&format!(
        "Restart=on-failure\nRestartSec={restart_secs}\n\n[Install]\nWantedBy=default.target\n"
    ));
    text
}

/// One systemd word in double quotes, with `%`, `\` and `"` escaped.
fn systemd_word(text: &str) -> String {
    let escaped = text
        .replace('%', "%%")
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Write the service unit for this platform, then load it. Returns the unit file's path. The
/// frank binary is the running one, and `restart_secs` is `daemon.serviceRestartSecs`.
pub fn install(restart_secs: u64) -> Result<PathBuf, String> {
    let frank = std::env::current_exe().map_err(|error| format!("locate frank: {error}"))?;
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    if cfg!(target_os = "macos") {
        install_launchd(&frank, &home, restart_secs)
    } else if cfg!(unix) {
        install_systemd(&frank, &home, restart_secs)
    } else {
        Err("install-service supports macOS and Linux only".to_owned())
    }
}

/// The environment a service starts with: the install command's `FRANK_CODING_AGENT_DIR` and `HOME`,
/// so the service serves the directory the operator installed it from, plus its `PATH` when that is
/// set and non-empty, so the service starts tools from the installing shell's path rather than the
/// service manager's default. An unset or empty `PATH` is omitted, with no bare default.
fn captured_env() -> Vec<(String, String)> {
    ["FRANK_CODING_AGENT_DIR", "HOME", "PATH"]
        .into_iter()
        .filter_map(|name| {
            std::env::var(name).ok().and_then(|value| {
                if name == "PATH" && value.is_empty() {
                    None
                } else {
                    Some((name.to_owned(), value))
                }
            })
        })
        .collect()
}

fn install_launchd(frank: &Path, home: &Path, restart_secs: u64) -> Result<PathBuf, String> {
    let path = home
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"));
    write_unit(
        &path,
        &unit_text_macos(frank, &captured_env(), restart_secs),
    )?;
    let domain = format!("gui/{}", getuid());
    let service = format!("{domain}/{LABEL}");
    // A service not loaded yet has nothing to boot out; that error is expected on a first install.
    let _ = run("launchctl", &[OsStr::new("bootout"), OsStr::new(&service)]);
    run(
        "launchctl",
        &[
            OsStr::new("bootstrap"),
            OsStr::new(&domain),
            path.as_os_str(),
        ],
    )?;
    Ok(path)
}

fn install_systemd(frank: &Path, home: &Path, restart_secs: u64) -> Result<PathBuf, String> {
    let path = home.join(".config/systemd/user/frank-daemon.service");
    write_unit(
        &path,
        &unit_text_systemd(frank, &captured_env(), restart_secs),
    )?;
    run(
        "systemctl",
        &[OsStr::new("--user"), OsStr::new("daemon-reload")],
    )?;
    run(
        "systemctl",
        &[
            OsStr::new("--user"),
            OsStr::new("enable"),
            OsStr::new("--now"),
            OsStr::new("frank-daemon.service"),
        ],
    )?;
    Ok(path)
}

fn write_unit(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
    }
    frank_fs::durable_write::durable_write(path, text.as_bytes())
        .map_err(|error| format!("write {}: {error:#}", path.display()))
}

/// Run a service-manager command; a non-zero exit is an error carrying its stderr.
fn run(program: &str, args: &[&OsStr]) -> Result<(), String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("run {program}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "{program} {} exited {}: {}",
        args.iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

fn getuid() -> u32 {
    // SAFETY: getuid reads no memory.
    unsafe { libc::getuid() }
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}


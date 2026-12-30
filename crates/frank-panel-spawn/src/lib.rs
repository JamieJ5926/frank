//! Starting the sibling `frank-panel` binary, the one program that serves the side panel.
//!
//! The panel outlives the chat that starts it, so this spawns it detached (`setsid`). The panel
//! process opens its own rotating log. This spawner does not hold that file, because a rename
//! would leave an inherited descriptor filling the rotated copy. A panel already serving
//! `panel.listen` for the same agent directory and the same build is reused rather than started
//! twice, so a second chat opening on the same address joins the first panel instead of failing to
//! bind. A panel from another build is stopped and replaced only when the `frank-panel` binary this
//! chat would start is of this chat's own build (or its build cannot be read), so a chat after an
//! update never leaves the old panel serving. When that binary is itself of another build, a
//! running panel for the same agent directory is left alone and its URL returned, and a panel
//! started with that binary is accepted at that binary's build.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long the ready poll looks before it reports the panel as not started.
const READY_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the ready poll tries the address again.
const POLL: Duration = Duration::from_millis(100);
/// The most of a probe's response that is read, since the listener may be any program.
const PROBE_LIMIT: u64 = 64 * 1024;
/// The program name of the panel, as the process table lists it.
const PANEL_PROGRAM: &str = "frank-panel";

/// What is on `panel.listen`.
enum Probe {
    Nothing,
    /// A panel serving the caller's agent directory. `build` is the `x-frank-build` it sent, `None`
    /// for a panel that predates the header.
    Ours { build: Option<String> },
    /// Any other listener, with the directory it says it serves.
    Other(Option<String>),
}

/// The panel address as a URL, starting the panel when nothing answers on it.
///
/// `listen` is `panel.listen`. A second caller with the same `agent_dir` on the same live address
/// gets that URL back without starting a second process, when the panel there was built from
/// `build`, the build sha this caller runs. A panel from another build is stopped and replaced only
/// when `panel_binary()`, the binary this caller would start, is of `build` or its build cannot be
/// read. When that binary is of another build, the running panel for `agent_dir` is left alone and
/// its URL returned, and a panel started with that binary is accepted at that binary's build. A
/// listener that does not serve `agent_dir` is an error, and is left running. `probe_timeout`
/// (`panel.probeTimeoutMs`) is how long one `/panel/home` probe may wait on each read or write.
pub fn ensure(
    listen: &str,
    log: &Path,
    agent_dir: &Path,
    probe_timeout: Duration,
    build: &str,
) -> Result<String, String> {
    let url = url_for(listen)?;
    let canonical = std::fs::canonicalize(agent_dir).unwrap_or_else(|_| agent_dir.to_path_buf());
    let home = canonical.to_string_lossy();
    let running = match probe(listen, &home, probe_timeout) {
        Probe::Ours {
            build: Some(served),
        } if served == build => return Ok(url),
        Probe::Other(served) => {
            let served = served.map_or_else(
                || "does not say which agent directory it serves".to_owned(),
                |dir| format!("serves the agent directory {dir}"),
            );
            return Err(format!(
                "the process listening on {listen} {served}, not {home}; stop the process on that port"
            ));
        }
        Probe::Ours { .. } => true,
        Probe::Nothing => false,
    };
    let binary = panel_binary()?;
    // The build the started panel will serve: the binary's own, when it reports one.
    let want = panel_build(&binary).unwrap_or_else(|| build.to_owned());
    if running {
        if want != build {
            let line = format!(
                "panel binary {} is build {want}, not this chat's build {build}; the panel on {listen} keeps running\n",
                binary.display()
            );
            // Best effort: the panel keeps serving whether or not the note reaches the log.
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
                .and_then(|mut file| file.write_all(line.as_bytes()));
            return Ok(url);
        }
        replace_panel(listen, &home, probe_timeout, build)?;
    }
    let mut command = Command::new(&binary);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("FRANK_PANEL_LOG", log)
        .env("FRANK_CODING_AGENT_DIR", agent_dir);
    // SAFETY: `lead_session` touches only this child's session, before it execs.
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            frank_proc::process_groups::lead_session()?;
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("start {}: {error}", binary.display()))?;
    let deadline = Instant::now() + READY_TIMEOUT;
    while Instant::now() < deadline {
        // Read before the probe, so a panel that answered as our child exited still counts.
        let exited = child.try_wait();
        if matches!(
            probe(listen, &home, probe_timeout),
            Probe::Ours { build: Some(served) } if served == want
        ) {
            // The panel is serving; this chat no longer owns the child.
            std::mem::forget(child);
            return Ok(url);
        }
        if let Ok(Some(status)) = exited {
            return Err(format!(
                "the panel exited with {status} before serving {listen}; see {}",
                log.display()
            ));
        }
        std::thread::sleep(POLL);
    }
    let _ = child.kill();
    Err(format!(
        "the panel did not serve {listen} within {}s; see {}",
        READY_TIMEOUT.as_secs(),
        log.display()
    ))
}

/// Stops the panel listening on `listen`'s own address, which serves another build, and waits
/// until the address is free or serves `build`. Only a process whose program is `frank-panel` is
/// signalled.
fn replace_panel(listen: &str, home: &str, timeout: Duration, build: &str) -> Result<(), String> {
    let addr = listen
        .parse::<SocketAddr>()
        .map_err(|_| format!("panel.listen {listen:?} is not an IP:port socket address"))?;
    let pids = listeners(addr);
    if pids.is_empty() {
        return match probe(listen, home, timeout) {
            Probe::Nothing => Ok(()),
            Probe::Ours {
                build: Some(served),
            } if served == build => Ok(()),
            _ => Err(format!(
                "the panel on {listen} could not be identified; stop the process on that port"
            )),
        };
    }
    let table = frank_proc::process_table::process_table();
    for &pid in &pids {
        let by_comm = table
            .iter()
            .any(|entry| entry.pid == pid && entry.comm == PANEL_PROGRAM);
        if !by_comm && frank_proc::process_table::arg0(pid).as_deref() != Some(PANEL_PROGRAM) {
            return Err(format!(
                "the process {pid} on {listen} is not {PANEL_PROGRAM}; stop the process on that port"
            ));
        }
    }
    for pid in pids {
        frank_proc::process_groups::term_pid(pid);
    }
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        let state = probe(listen, home, timeout);
        let gone = match &state {
            Probe::Nothing => true,
            Probe::Ours {
                build: Some(served),
            } => served == build,
            _ => false,
        };
        if gone {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "the panel on {listen} from another build did not stop within {}s",
                READY_TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(POLL);
    }
}

/// The pids listening on `addr` (its IP and its port), from `lsof`. Empty when none is listening
/// there or `lsof` cannot run. A listener on another address of the same port is not returned.
fn listeners(addr: SocketAddr) -> Vec<i32> {
    let target = format!("-iTCP:{}", addr.port());
    let Ok(output) = Command::new("lsof")
        .args(["-nP", "-Fpn", target.as_str(), "-sTCP:LISTEN"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    // `-Fpn` prints a `p<pid>` line, then an `n<name>` line for each listening socket of it.
    let bound = addr.to_string();
    let mut pids: Vec<i32> = Vec::new();
    let mut pid: Option<i32> = None;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(field) = line.strip_prefix('p') {
            pid = field.parse().ok();
        } else if let Some(name) = line.strip_prefix('n') {
            if name == bound {
                pids.extend(pid);
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// `http://<listen>/`, the address the chat prints.
fn url_for(listen: &str) -> Result<String, String> {
    let addr: SocketAddr = listen
        .parse()
        .map_err(|_| format!("panel.listen {listen:?} is not an IP:port socket address"))?;
    Ok(format!("http://{addr}/"))
}

/// Ask whatever listens on `listen` which agent directory it serves.
fn probe(listen: &str, home: &str, timeout: Duration) -> Probe {
    let Ok(addr) = listen.parse::<SocketAddr>() else {
        return Probe::Nothing;
    };
    let Ok(stream) = TcpStream::connect_timeout(&addr, POLL) else {
        return Probe::Nothing;
    };
    match served_home(stream, listen, timeout) {
        Some((served, build)) if served == home => Probe::Ours { build },
        served => Probe::Other(served.map(|(served, _)| served)),
    }
}

/// The body of a 200 answer to `GET /panel/home`, with its `x-frank-build` value, or `None` for
/// anything else.
fn served_home(
    mut stream: TcpStream,
    listen: &str,
    timeout: Duration,
) -> Option<(String, Option<String>)> {
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    let request =
        format!("GET /panel/home HTTP/1.1\r\nHost: {listen}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = String::new();
    stream
        .take(PROBE_LIMIT)
        .read_to_string(&mut response)
        .ok()?;
    let (head, body) = response.split_once("\r\n\r\n")?;
    if !head.starts_with("HTTP/1.1 200 ") {
        return None;
    }
    let build = head.lines().skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("x-frank-build")
            .then(|| value.trim().to_owned())
    });
    Some((body.to_owned(), build))
}

/// The build sha `binary --version` prints as `frank-panel <version> (<sha>)`, or `None` when the
/// program does not run or does not print that line.
fn panel_build(binary: &Path) -> Option<String> {
    let output = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().find(|line| line.starts_with("frank-panel "))?;
    let (_, sha) = line.rsplit_once('(')?;
    let sha = sha.strip_suffix(')')?;
    (!sha.is_empty()).then(|| sha.to_owned())
}

fn panel_binary() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("FRANK_PANEL_BIN") {
        return Ok(PathBuf::from(path));
    }
    let current = std::env::current_exe()
        .map_err(|error| format!("resolve the running executable: {error}"))?;
    let sibling = current.with_file_name("frank-panel");
    if sibling.is_file() {
        return Ok(sibling);
    }
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join("frank-panel"))
                .find(|path| path.is_file())
        })
        .ok_or_else(|| {
            format!(
                "cannot find frank-panel beside {} or on PATH",
                current.display()
            )
        })
}

//! One CDP page: launch a headless Chrome, attach a page target, and run the action set against
//! it.
//!
//! Source: old Frank b134a9536, crates/frank_browser/src/cdp.rs. Dropped with the `browser_read`
//! sidecar path: `type_text` and the `evaluate` helper that only it called (the parity `type`
//! action appends through real input instead).

use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

use crate::accessibility::RefState;
use crate::host::{CdpTimeouts, DEFAULT_TREE_DEPTH};
use crate::navigation::NavigationPolicy;
use transport::CdpClient;

#[path = "cdp_transport.rs"]
mod transport;

static PROFILE_ID: AtomicU64 = AtomicU64::new(0);
static SHOT_ID: AtomicU64 = AtomicU64::new(0);
/// One unique incarnation per `CdpPage`; ref tokens embed it so a ref minted on one tab can never
/// resolve against another tab's map.
static INCARNATION: AtomicU64 = AtomicU64::new(1);

/// The binaries and bundle paths probed when the caller names none, in order. This is the probe used by the e2e test.
pub const BROWSER_CANDIDATES: [&str; 4] = [
    "google-chrome",
    "chromium",
    "chromium-browser",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
];

/// The Chrome binary to launch: the configured path when the caller gave one, else the first
/// probe that exists. This is the probe used by the e2e test.
pub fn browser_binary(configured: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(configured) = configured {
        return configured
            .is_file()
            .then(|| configured.to_path_buf())
            .ok_or_else(|| {
                format!(
                    "configured browser path {} is not a file",
                    configured.display()
                )
            });
    }
    for candidate in BROWSER_CANDIDATES {
        if candidate.contains('/') {
            let path = Path::new(candidate);
            if path.is_file() {
                return Ok(path.to_path_buf());
            }
        } else if std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| dir.join(candidate).is_file())
        }) {
            return Ok(PathBuf::from(candidate));
        }
    }
    Err("no Chrome or Chromium binary: the browser is off; install Chrome or Chromium, or set browser.chromePath".to_owned())
}

/// The watchdog's script. It blocks until its stdin reaches EOF, which happens when this process
/// exits for any reason, then SIGKILLs Chrome's process group and removes the profile. The group id
/// and the profile path arrive as positional arguments, never interpolated.
const WATCHDOG_SCRIPT: &str = r#"read _; kill -s KILL -- "-$1"; sleep 0.2; rm -rf -- "$2""#;

/// One headless Chrome for the agent process: its child, the watchdog that kills its process group
/// and removes its profile, and the browser websocket its tabs attach to. Each tab holds an
/// `Arc<Chrome>`; the last one dropped ends Chrome.
pub(crate) struct Chrome {
    child: Mutex<Child>,
    watchdog: Child,
    profile: PathBuf,
    websocket: String,
}

impl Chrome {
    /// Launch a headless Chrome in its own process group and wait for its browser websocket. Any
    /// failure drops the partly built handle, which ends Chrome and removes the profile.
    pub(crate) async fn launch(
        chrome: Option<&Path>,
        cdp_frame_max_bytes: usize,
        timeouts: CdpTimeouts,
    ) -> Result<Self, String> {
        let binary = browser_binary(chrome)?;
        let profile = std::env::temp_dir().join(format!(
            "frank-browser-{}-{}",
            std::process::id(),
            PROFILE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&profile).map_err(|err| err.to_string())?;
        let spawned = Command::new(&binary)
            .args([
                "--headless=new",
                "--remote-debugging-port=0",
                "--no-first-run",
                "--no-default-browser-check",
                "--no-sandbox",
                "--disable-dev-shm-usage",
                "--disable-gpu",
                "--use-mock-keychain",
                "--password-store=basic",
                // Chrome otherwise leaves a code_sign_clone copy behind when Frank ends it with SIGKILL.
                "--disable-features=MacAppCodeSignClone",
                "--proxy-bypass-list=<-loopback>",
                "--proxy-server=direct://",
            ])
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
        let child = match spawned {
            Ok(child) => child,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&profile);
                return Err(format!("launching Chrome: {err}"));
            }
        };
        let watchdog = match spawn_watchdog(child.id(), &profile) {
            Ok(watchdog) => watchdog,
            Err(err) => {
                let mut child = child;
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&profile);
                return Err(format!("starting Chrome watchdog: {err}"));
            }
        };
        let mut launched = Self {
            child: Mutex::new(child),
            watchdog,
            profile,
            websocket: String::new(),
        };
        let websocket = launched
            .devtools_websocket(cdp_frame_max_bytes, timeouts)
            .await?;
        launched.websocket = websocket;
        Ok(launched)
    }

    /// Whether Chrome has exited on its own. Reaping it here is safe: `Drop` reads the cached status.
    pub(crate) fn has_exited(&self) -> Result<bool, String> {
        let mut child = self
            .child
            .lock()
            .map_err(|_| "Chrome handle is poisoned".to_owned())?;
        child
            .try_wait()
            .map(|status| status.is_some())
            .map_err(|err| err.to_string())
    }

    async fn devtools_websocket(
        &self,
        cdp_frame_max_bytes: usize,
        timeouts: CdpTimeouts,
    ) -> Result<String, String> {
        let port_file = self.profile.join("DevToolsActivePort");
        let port = timeout(timeouts.launch, async {
            loop {
                if let Ok(text) = tokio::fs::read_to_string(&port_file).await
                    && let Some(port) = text
                        .lines()
                        .next()
                        .and_then(|line| line.parse::<u16>().ok())
                {
                    return Ok(port);
                }
                if self.has_exited()? {
                    return Err("Chrome exited before DevTools became ready".to_owned());
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| "timed out waiting for Chrome DevTools port".to_owned())??;
        let version =
            http_get(port, "/json/version", timeouts.version, cdp_frame_max_bytes).await?;
        version
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "DevTools version response has no websocket URL".to_owned())
    }
}

/// The one cleanup path. Closing the watchdog's stdin makes it kill Chrome's group and remove the
/// profile; only after the watchdog has finished is Chrome reaped.
impl Drop for Chrome {
    fn drop(&mut self) {
        drop(self.watchdog.stdin.take());
        let _ = self.watchdog.wait();
        if let Ok(child) = self.child.get_mut() {
            let _ = child.wait();
        }
    }
}

/// Start the watchdog for Chrome's process group `pgid`. It runs in its own group, and its stdin is
/// the only write end of its pipe, so it sees EOF when this process dies.
fn spawn_watchdog(pgid: u32, profile: &Path) -> std::io::Result<Child> {
    Command::new("sh")
        .arg("-c")
        .arg(WATCHDOG_SCRIPT)
        .arg("frank-browser-watchdog")
        .arg(pgid.to_string())
        .arg(profile)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

/// Open one tab on the shared Chrome, gated by `policy` before its first URL loads. The tab has its
/// own connection to the browser websocket and its own browser context, so its cookies and logins
/// stay apart from every other tab's.
pub(crate) async fn open_page(
    chrome: &Chrome,
    policy: NavigationPolicy,
    cdp_queue_depth: usize,
    cdp_frame_max_bytes: usize,
    timeouts: CdpTimeouts,
) -> Result<CdpPage, String> {
    let mut client = CdpClient::connect(
        &chrome.websocket,
        policy,
        cdp_queue_depth,
        cdp_frame_max_bytes,
        timeouts,
    )
    .await?;
    let session_id = attach_page(&mut client).await?;
    Ok(CdpPage::new(client, session_id))
}

/// Create the tab's browser context and page on its own connection, attach to the page, and
/// configure it. The context is `disposeOnDetach`, so when this connection closes, whether the tab
/// closes or its setup fails, Chrome disposes the context and its pages.
async fn attach_page(client: &mut CdpClient) -> Result<String, String> {
    let context = client
        .call_startup(
            "Target.createBrowserContext",
            json!({"disposeOnDetach": true}),
        )
        .await?;
    let browser_context_id = context
        .get("browserContextId")
        .and_then(Value::as_str)
        .ok_or_else(|| "DevTools did not return a browser context id".to_owned())?;
    let target = client
        .call_startup(
            "Target.createTarget",
            json!({"url":"about:blank","browserContextId":browser_context_id}),
        )
        .await?;
    let target_id = target
        .get("targetId")
        .and_then(Value::as_str)
        .ok_or_else(|| "DevTools did not return a page target id".to_owned())?
        .to_owned();
    let attached = client
        .call_startup(
            "Target.attachToTarget",
            json!({"targetId":target_id,"flatten":true}),
        )
        .await?;
    let session_id = attached
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| "DevTools did not return a target session id".to_owned())?
        .to_owned();
    configure_page(client, &session_id, true).await?;
    Ok(session_id)
}

/// Enable the domains the action set needs and arm the navigation guard before any URL is loaded.
/// Service workers are bypassed so their stored responses cannot evade the request guard, and
/// auto-attach pauses child targets so an unexpected worker or popup is rejected before it can run.
async fn configure_page(
    client: &mut CdpClient,
    session_id: &str,
    startup: bool,
) -> Result<(), String> {
    if startup {
        client
            .call_startup("Target.setDiscoverTargets", json!({"discover": true}))
            .await?;
    } else {
        client
            .call("Target.setDiscoverTargets", json!({"discover": true}))
            .await?;
    }
    let calls = [
        ("Page.enable", json!({})),
        ("Runtime.enable", json!({})),
        ("DOM.enable", json!({})),
        ("Accessibility.enable", json!({})),
        ("Network.enable", json!({})),
        (
            "Target.setAutoAttach",
            json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}),
        ),
        ("Fetch.enable", json!({"patterns": [{"urlPattern": "*"}]})),
    ];
    for (method, params) in calls {
        if startup {
            client
                .call_session_startup(method, params, session_id)
                .await?;
        } else {
            client.call_session(method, params, session_id).await?;
        }
    }
    // Best effort: some builds drop this experimental method. Auto-attach rejection and Fetch
    // interception above are the enforcing controls.
    let _ = client
        .call_session(
            "Network.setBypassServiceWorker",
            json!({"bypass": true}),
            session_id,
        )
        .await;
    Ok(())
}

async fn http_get(
    port: u16,
    path: &str,
    limit: Duration,
    max_body: usize,
) -> Result<Value, String> {
    timeout(limit, async {
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let mut stream = TcpStream::connect(address)
            .await
            .map_err(|err| err.to_string())?;
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes())
            .await
            .map_err(|err| err.to_string())?;
        let mut response = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let count = stream
                .read(&mut chunk)
                .await
                .map_err(|err| err.to_string())?;
            if count == 0 {
                return Err("DevTools closed HTTP response early".to_owned());
            }
            response.extend_from_slice(&chunk[..count]);
            if let Some(index) = response.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
            if response.len() > 64 * 1024 {
                return Err("DevTools HTTP headers too large".to_owned());
            }
        };
        let header = String::from_utf8_lossy(&response[..header_end]);
        let length = header
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .and_then(|value| value.trim().parse::<usize>().ok())
            })
            .ok_or_else(|| "DevTools HTTP response has no content length".to_owned())?;
        if length > max_body {
            return Err(format!(
                "DevTools HTTP response of {length} bytes exceeds browser.cdpFrameMaxBytes ({max_body})"
            ));
        }
        let body_end = header_end
            .checked_add(length)
            .ok_or_else(|| "DevTools HTTP content length overflows".to_owned())?;
        while response.len() < body_end {
            let count = stream
                .read(&mut chunk)
                .await
                .map_err(|err| err.to_string())?;
            if count == 0 {
                return Err("DevTools HTTP response body ended early".to_owned());
            }
            response.extend_from_slice(&chunk[..count]);
        }
        let body = &response[header_end..body_end];
        serde_json::from_slice(body).map_err(|err| err.to_string())
    })
    .await
    .map_err(|_| "DevTools HTTP request timed out".to_owned())?
}

pub(crate) struct CdpPage {
    client: CdpClient,
    session_id: String,
    refs: RefState,
    epoch: Arc<AtomicU64>,
    observed_epoch: u64,
}

impl CdpPage {
    fn new(client: CdpClient, session_id: String) -> Self {
        let epoch = client.epoch();
        Self {
            client,
            session_id,
            refs: RefState::new(
                INCARNATION.fetch_add(1, Ordering::Relaxed),
                DEFAULT_TREE_DEPTH,
            ),
            epoch,
            observed_epoch: 0,
        }
    }

    /// The committed main-frame URL of this page, from the actor's frame tracking.
    pub(crate) fn url(&self) -> Option<String> {
        self.client.main_url()
    }

    /// Navigate the attached page and wait for the document to finish loading. Refs are
    /// invalidated before the request leaves so stale refs cannot survive the document swap.
    pub(crate) async fn navigate(&mut self, url: &str) -> Result<(), String> {
        self.refs.invalidate();
        let result = self.command("Page.navigate", json!({"url":url})).await?;
        if let Some(error) = result.get("errorText").and_then(Value::as_str) {
            return Err(error.to_owned());
        }
        timeout(self.client.call_timeout(), async {
            loop {
                let result = self.command(
                    "Runtime.evaluate",
                    json!({"expression":"JSON.stringify({readyState:document.readyState,href:location.href})","returnByValue":true}),
                ).await?;
                let state = evaluated_value(&result).and_then(Value::as_str)
                    .ok_or_else(|| "page evaluation returned no navigation state".to_owned())?;
                let state: Value = serde_json::from_str(state).map_err(|err| err.to_string())?;
                let href = state.get("href").and_then(Value::as_str).unwrap_or_default();
                if href.starts_with("chrome-error://") {
                    return Err(format!("navigation failed: {href}"));
                }
                if state.get("readyState").and_then(Value::as_str) == Some("complete") && href != "about:blank" {
                    return Ok(());
                }
                sleep(Duration::from_millis(50)).await;
            }
        }).await.map_err(|_| "timed out waiting for navigation completion".to_owned())?
    }

    pub(crate) async fn extract(&mut self) -> Result<String, String> {
        let result = self
            .command(
                "Runtime.evaluate",
                json!({"expression":"document.body ? document.body.innerText : ''","returnByValue":true,"awaitPromise":true}),
            )
            .await?;
        if let Some(error) = result.get("exceptionDetails") {
            return Err(format!("page evaluation failed: {error}"));
        }
        evaluated_value(&result)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "page evaluation returned no text".to_owned())
    }

    /// Capture the accessibility tree and mint fresh opaque refs for it. The returned value is
    /// `{name, generation, tree}`.
    pub(crate) async fn observe(&mut self, name: &str) -> Result<Value, String> {
        // Sample the document epoch before the AX fetch. If the actor saw a document change during
        // the fetch, the tree may straddle two documents; mint no refs and fail so the caller
        // re-observes rather than handing out refs the stale-ref guard would treat as fresh.
        let epoch = self.epoch.load(Ordering::Relaxed);
        let raw = self
            .command("Accessibility.getFullAXTree", json!({}))
            .await?;
        if self.epoch.load(Ordering::Relaxed) != epoch {
            self.refs.invalidate();
            self.observed_epoch = epoch;
            return Err("page changed while observing; re-run observe".to_owned());
        }
        let tree = self.refs.observe(&raw, name)?;
        // Stamp the pre-fetch epoch so any later document change invalidates.
        self.observed_epoch = epoch;
        Ok(tree)
    }

    pub(crate) async fn click_target(
        &mut self,
        reference: Option<&str>,
        selector: Option<&str>,
    ) -> Result<(), String> {
        let object_id = self.resolve_object(reference, selector).await?;
        let result = self
            .command(
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": "function(){ this.scrollIntoView({block:'center'}); this.click(); }",
                    "returnByValue": true,
                }),
            )
            .await?;
        check_exception(&result, "click")
    }

    /// Focus the target, place the caret at the end when the element supports selection, and
    /// insert the text through real browser input so it appends rather than replaces. Email and
    /// number inputs reject the selection APIs with InvalidStateError, so the caret step is
    /// skipped for them while `Input.insertText` still delivers the text.
    pub(crate) async fn type_target(
        &mut self,
        reference: Option<&str>,
        selector: Option<&str>,
        text: &str,
    ) -> Result<(), String> {
        let object_id = self.resolve_object(reference, selector).await?;
        let focus = self
            .command(
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": "function(){ this.focus(); const tag = this.tagName; const type = (this.type || '').toLowerCase(); const selectable = tag === 'TEXTAREA' || (tag === 'INPUT' && ['text','search','url','tel','password'].includes(type)); if (selectable && typeof this.setSelectionRange === 'function') { this.setSelectionRange(this.value.length, this.value.length); } }",
                    "returnByValue": true,
                }),
            )
            .await?;
        check_exception(&focus, "type")?;
        self.command("Input.insertText", json!({"text": text}))
            .await
            .map(|_| ())
    }

    /// Replace the target's value and emit the input/change behavior a real user edit would.
    pub(crate) async fn fill_target(
        &mut self,
        reference: Option<&str>,
        selector: Option<&str>,
        value: &str,
    ) -> Result<(), String> {
        let object_id = self.resolve_object(reference, selector).await?;
        let result = self
            .command(
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": "function(value){ this.focus(); this.value = value; this.dispatchEvent(new Event('input', {bubbles:true})); this.dispatchEvent(new Event('change', {bubbles:true})); }",
                    "arguments": [{"value": value}],
                    "returnByValue": true,
                }),
            )
            .await?;
        check_exception(&result, "fill")
    }

    /// Optionally focus the target and dispatch a real keydown/keyup pair.
    pub(crate) async fn press_target(
        &mut self,
        reference: Option<&str>,
        selector: Option<&str>,
        key: &str,
    ) -> Result<(), String> {
        if reference.is_some() || selector.is_some() {
            let object_id = self.resolve_object(reference, selector).await?;
            let focus = self
                .command(
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": object_id,
                        "functionDeclaration": "function(){ this.focus(); }",
                        "returnByValue": true,
                    }),
                )
                .await?;
            check_exception(&focus, "press")?;
        }
        let (raw_key_down, code, virtual_key, text, modifiers) =
            key_definition(key).ok_or_else(|| format!("unsupported key {key:?}"))?;
        let mut params = json!({
            "type": if raw_key_down { "rawKeyDown" } else { "keyDown" },
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": virtual_key,
            "nativeVirtualKeyCode": virtual_key,
            "modifiers": modifiers,
        });
        if let Some(text) = text {
            params["text"] = json!(text);
        }
        self.command("Input.dispatchKeyEvent", params.clone())
            .await?;
        params["type"] = json!("keyUp");
        self.command("Input.dispatchKeyEvent", params)
            .await
            .map(|_| ())
    }

    /// Capture a PNG, persist it at the supplied or a generated temp path, and return the actual
    /// path written.
    pub(crate) async fn screenshot(&mut self, path: Option<&str>) -> Result<String, String> {
        let result = self
            .command("Page.captureScreenshot", json!({"format":"png"}))
            .await?;
        let data = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| "screenshot returned no image data".to_owned())?;
        let bytes = base64_decode(data)?;
        let path = match path {
            Some(path) => PathBuf::from(path),
            None => std::env::temp_dir().join(format!(
                "frank-browser-shot-{}-{}.png",
                std::process::id(),
                SHOT_ID.fetch_add(1, Ordering::Relaxed)
            )),
        };
        std::fs::write(&path, &bytes)
            .map_err(|err| format!("writing screenshot {}: {err}", path.display()))?;
        Ok(path.to_string_lossy().into_owned())
    }

    /// Evaluate an expression and return its serializable value; a page exception propagates as an
    /// error.
    pub(crate) async fn evaluate_value(&mut self, expression: &str) -> Result<Value, String> {
        let result = self
            .command(
                "Runtime.evaluate",
                json!({"expression": expression, "returnByValue": true, "awaitPromise": true}),
            )
            .await?;
        if let Some(error) = result.get("exceptionDetails") {
            return Err(format!("page evaluation failed: {error}"));
        }
        Ok(evaluated_value(&result).cloned().unwrap_or(Value::Null))
    }

    /// Invalidate refs if the document changed since the last observe, then resolve either an
    /// opaque ref to a live object id or a selector.
    async fn resolve_object(
        &mut self,
        reference: Option<&str>,
        selector: Option<&str>,
    ) -> Result<String, String> {
        if let Some(reference) = reference {
            let now = self.epoch.load(Ordering::Relaxed);
            if now != self.observed_epoch {
                self.refs.invalidate();
                self.observed_epoch = now;
            }
            let backend_node = self.refs.resolve(reference)?;
            let node = self
                .command("DOM.resolveNode", json!({"backendNodeId": backend_node}))
                .await?;
            return node
                .get("object")
                .and_then(|object| object.get("objectId"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| "resolved DOM node has no object id".to_owned());
        }
        let selector = selector.ok_or_else(|| "action requires a ref or selector".to_owned())?;
        let node = self
            .command(
                "Runtime.evaluate",
                json!({"expression": format!("document.querySelector({})", json!(selector)), "returnByValue": false}),
            )
            .await?;
        if let Some(error) = node.get("exceptionDetails") {
            return Err(format!("selector lookup failed: {error}"));
        }
        node.get("result")
            .and_then(|result| result.get("objectId"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("selector {selector:?} did not match an element"))
    }

    async fn command(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.client
            .call_session(method, params, &self.session_id)
            .await
    }
}

/// The by-value payload of a CDP `Runtime.evaluate` result.
fn evaluated_value(result: &Value) -> Option<&Value> {
    result.get("result")?.get("value")
}

fn check_exception(result: &Value, action: &str) -> Result<(), String> {
    match result.get("exceptionDetails") {
        Some(error) => Err(format!("{action} failed: {error}")),
        None => Ok(()),
    }
}

/// Map a key name to `(raw_key_down, code, virtual_key, text, modifiers)`, or `None` for a key this
/// action cannot reproduce so the caller fails loudly instead of dispatching a silent no-op. Action
/// keys (Enter, Tab, arrows, ...) use a raw keydown, which inserts no text; printable keys use a
/// keydown carrying `text` so the character is actually inserted (Space included). A shifted
/// digit-row symbol is its digit key with the Shift modifier; a character with no US key carries
/// only its text and no virtual key.
fn key_definition(key: &str) -> Option<(bool, String, u32, Option<String>, u32)> {
    let named = match key {
        " " | "Space" => {
            return Some((false, "Space".to_owned(), 32, Some(" ".to_owned()), 0));
        }
        "Enter" => ("Enter", 13u32),
        "Tab" => ("Tab", 9),
        "Escape" | "Esc" => ("Escape", 27),
        "Backspace" => ("Backspace", 8),
        "Delete" => ("Delete", 46),
        "ArrowUp" => ("ArrowUp", 38),
        "ArrowDown" => ("ArrowDown", 40),
        "ArrowLeft" => ("ArrowLeft", 37),
        "ArrowRight" => ("ArrowRight", 39),
        "Home" => ("Home", 36),
        "End" => ("End", 35),
        "PageUp" => ("PageUp", 33),
        "PageDown" => ("PageDown", 34),
        _ => {
            let mut chars = key.chars();
            return match (chars.next(), chars.next()) {
                (Some(single), None) => {
                    let (base, modifiers) = match shifted_digit_base(single) {
                        Some(digit) => (digit, SHIFT_MODIFIER),
                        None => (single, 0),
                    };
                    let (code, virtual_key) = match base {
                        'a'..='z' | 'A'..='Z' => (
                            format!("Key{}", base.to_ascii_uppercase()),
                            base.to_ascii_uppercase() as u32,
                        ),
                        '0'..='9' => (format!("Digit{base}"), base as u32),
                        _ => match punctuation_key_info(base) {
                            ("", _) => (String::new(), 0),
                            (code, virtual_key) => (code.to_owned(), virtual_key as u32),
                        },
                    };
                    Some((
                        false,
                        code,
                        virtual_key,
                        Some(single.to_string()),
                        modifiers,
                    ))
                }
                _ => None,
            };
        }
    };
    Some((true, named.0.to_owned(), named.1, None, 0))
}

/// The CDP `modifiers` bit for Shift.
const SHIFT_MODIFIER: u32 = 8;

/// The digit a shifted digit-row symbol sits on, for a US layout.
fn shifted_digit_base(ch: char) -> Option<char> {
    Some(match ch {
        '!' => '1',
        '@' => '2',
        '#' => '3',
        '$' => '4',
        '%' => '5',
        '^' => '6',
        '&' => '7',
        '*' => '8',
        '(' => '9',
        ')' => '0',
        _ => return None,
    })
}

/// Return the DOM `KeyboardEvent.code` value and Windows virtual-key code for
/// a punctuation / symbol character assuming a US keyboard layout.
///
/// The Windows virtual-key codes (VK_OEM_*) differ from ASCII values for
/// punctuation.  Using the raw ASCII code would misidentify characters – e.g.
/// '.' (ASCII 46) collides with VK_DELETE (0x2E = 46), causing the period to
/// be swallowed.
fn punctuation_key_info(ch: char) -> (&'static str, i32) {
    match ch {
        // VK_OEM_1 (0xBA = 186) — ";:" key on US layout
        ';' | ':' => ("Semicolon", 186),
        // VK_OEM_PLUS (0xBB = 187) — "=+" key
        '=' | '+' => ("Equal", 187),
        // VK_OEM_COMMA (0xBC = 188) — ",<" key
        ',' | '<' => ("Comma", 188),
        // VK_OEM_MINUS (0xBD = 189) — "-_" key
        '-' | '_' => ("Minus", 189),
        // VK_OEM_PERIOD (0xBE = 190) — ".>" key
        '.' | '>' => ("Period", 190),
        // VK_OEM_2 (0xBF = 191) — "/?" key
        '/' | '?' => ("Slash", 191),
        // VK_OEM_3 (0xC0 = 192) — "`~" key
        '`' | '~' => ("Backquote", 192),
        // VK_OEM_4 (0xDB = 219) — "[{" key
        '[' | '{' => ("BracketLeft", 219),
        // VK_OEM_5 (0xDC = 220) — "\\|" key
        '\\' | '|' => ("Backslash", 220),
        // VK_OEM_6 (0xDD = 221) — "]}" key
        ']' | '}' => ("BracketRight", 221),
        // VK_OEM_7 (0xDE = 222) — "'\"" key
        '\'' | '"' => ("Quote", 222),
        _ => ("", 0),
    }
}

fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    fn sextet(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut output = Vec::with_capacity(input.len() / 4 * 3);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in input.bytes() {
        if byte == b'=' || byte.is_ascii_whitespace() {
            continue;
        }
        let Some(value) = sextet(byte) else {
            return Err("screenshot data is not base64".to_owned());
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((buffer >> bits) as u8);
        }
    }
    Ok(output)
}

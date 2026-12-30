//! The tab table and the action dispatch behind `browser_session`.
//!
//! One Chrome per agent process, shared by every tab. Each [`PageSession`] is one gated CDP page in
//! its own browser context, so a named tab's cookies and logins stay apart from the other tabs'.
//! The Chrome ends with the last tab. A caller addresses a tab by `name` (default `main`) or by the
//! generated `id` handle;
//! both resolve to the same session. Closing a tab is idempotent, so a repeated close stays a
//! success.
//!
//! Source: old Frank b134a9536, crates/frank_browser/src/host.rs. The donor's registration seam
//! (`ToolHandler` / `SidecarHost`) is gone: the donor registered into old Frank's registry and
//! spawned a bun child for `browser_read`, and earlier Frank takes one [`AgentTool`] instead
//! ([`crate::tool::session_tool`]) while `browser_read` is served by its bundled TypeScript piece.
//! Also dropped: `script_path`, `from_manifest`, `connect`, `list`, `close`, `read`, `read_args`
//! and the whole sidecar lifetime, none of which a page session uses.
//!
//! [`AgentTool`]: frank_tool_trait::types::AgentTool

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Mutex;

use crate::accessibility::actionable_count;
use crate::cdp::Chrome;
use crate::navigation::NavigationPolicy;

/// The CDP time bounds one launched page runs under, from the `browser.*TimeoutSecs` settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CdpTimeouts {
    /// How long a launched Chrome may take to write its DevTools port file.
    pub launch: Duration,
    /// How long the `/json/version` HTTP request may take.
    pub version: Duration,
    /// How long one CDP call may wait for its reply.
    pub call: Duration,
    /// How long the websocket handshake and the startup calls may take.
    pub startup: Duration,
}
use crate::protocol::{BrowserError, SessionAction};
use crate::session::PageSession;

/// The tab every action addresses when it names neither a `name` nor an `id`.
const DEFAULT_TAB: &str = "main";

/// The deepest accessibility level `observe` walks. The walk recurses once per level, so a deeper
/// tree is refused rather than allowed to overflow the stack. The 520-level test in accessibility.rs
/// shows this depth fits a 2 MiB thread stack in a debug build.
pub(crate) const DEFAULT_TREE_DEPTH: usize = 512;

/// The browser's tabs and the action dispatch. Actions serialize through the per-field mutexes, so
/// no two calls drive one page at once.
pub struct BrowserHost {
    policy: NavigationPolicy,
    /// The configured Chrome binary; `None` probes the known locations at launch time.
    chrome: Option<PathBuf>,
    /// `browser.cdpQueueDepth`: frames each launched page's socket reader may queue for its actor.
    cdp_queue_depth: usize,
    /// `browser.cdpFrameMaxBytes`: largest CDP frame accepted, and the queue's byte budget.
    cdp_frame_max_bytes: usize,
    timeouts: CdpTimeouts,
    /// The shared Chrome. Held weakly: the tabs hold the strong references. Launches run under this
    /// lock, so two opens cannot start two Chromes.
    browser: Mutex<Weak<Chrome>>,
    sessions: Mutex<HashMap<String, PageSession>>,
    /// Named tab index: tab `name` -> open handle.
    names: Mutex<HashMap<String, String>>,
    /// Reverse index: open handle -> the name it was opened with (or itself).
    id_names: Mutex<HashMap<String, String>>,
    /// Handles already closed, so a repeated close stays an idempotent success.
    closed_ids: Mutex<HashSet<String>>,
    closed_names: Mutex<HashSet<String>>,
    next_session: AtomicU64,
}

impl BrowserHost {
    /// A host that launches `chrome` (the `browser.chromePath` setting). `None` probes the known
    /// Chrome and Chromium locations. `cdp_queue_depth` is `browser.cdpQueueDepth`; `timeouts` are
    /// the `browser.*TimeoutSecs` settings.
    pub fn with_chrome_path(
        policy: NavigationPolicy,
        chrome: Option<PathBuf>,
        cdp_queue_depth: usize,
        cdp_frame_max_bytes: usize,
        timeouts: CdpTimeouts,
    ) -> Self {
        Self {
            policy,
            chrome,
            cdp_queue_depth,
            cdp_frame_max_bytes,
            timeouts,
            browser: Mutex::new(Weak::new()),
            sessions: Mutex::new(HashMap::new()),
            names: Mutex::new(HashMap::new()),
            id_names: Mutex::new(HashMap::new()),
            closed_ids: Mutex::new(HashSet::new()),
            closed_names: Mutex::new(HashSet::new()),
            next_session: AtomicU64::new(1),
        }
    }

    /// Dispatch one `browser_session` action and return the line the model reads.
    ///
    /// `open` reports `opened <handle>`; `observe` reports `observed <n> elements at generation
    /// <g>` above the snapshot JSON; the element actions report what they acted on (`clicked ref
    /// <token>`, `typed into selector <css>`, ...); `extract` returns the page text itself.
    pub async fn session(&self, action: SessionAction) -> Result<String, BrowserError> {
        match action {
            SessionAction::Tabs => {
                let sessions = self.sessions.lock().await;
                let names = self.id_names.lock().await;
                let mut tabs: Vec<_> = sessions
                    .keys()
                    .map(|id| serde_json::json!({"id": id, "name": names.get(id).unwrap_or(id)}))
                    .collect();
                tabs.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
                Ok(serde_json::Value::Array(tabs).to_string())
            }
            SessionAction::Open { name, url } => self.open(name, url).await,
            SessionAction::Navigate { name, id, url } | SessionAction::Goto { name, id, url } => {
                self.navigate_to(name, id, url).await
            }
            SessionAction::Observe { name, id } => {
                let tab = self.target_name(name.as_ref(), id.as_ref()).await?;
                self.with_target(name.as_ref(), id.as_ref(), |session| {
                    Box::pin(async move {
                        let snapshot = session.observe(&tab).await?;
                        let generation = snapshot
                            .get("generation")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| "accessibility snapshot has no generation".to_owned())?;
                        let tree = snapshot.get("tree").cloned().unwrap_or(Value::Null);
                        Ok(format!(
                            "observed {} elements at generation {generation}\n{tree}",
                            actionable_count(&tree)
                        ))
                    })
                })
                .await
            }
            SessionAction::Click {
                name,
                id,
                selector,
                reference,
            } => {
                let result = format!(
                    "clicked {}",
                    element_target(reference.as_deref(), selector.as_deref())
                );
                self.with_target(name.as_ref(), id.as_ref(), |session| {
                    Box::pin(async move {
                        session
                            .click_target(reference.as_deref(), selector.as_deref())
                            .await
                            .map(|()| result)
                    })
                })
                .await
            }
            SessionAction::Type {
                name,
                id,
                selector,
                reference,
                text,
            } => {
                let result = format!(
                    "typed into {}",
                    element_target(reference.as_deref(), selector.as_deref())
                );
                self.with_target(name.as_ref(), id.as_ref(), |session| {
                    Box::pin(async move {
                        session
                            .type_target(reference.as_deref(), selector.as_deref(), &text)
                            .await
                            .map(|()| result)
                    })
                })
                .await
            }
            SessionAction::Fill {
                name,
                id,
                selector,
                reference,
                value,
            } => {
                let result = format!(
                    "filled {}",
                    element_target(reference.as_deref(), selector.as_deref())
                );
                self.with_target(name.as_ref(), id.as_ref(), |session| {
                    Box::pin(async move {
                        session
                            .fill_target(reference.as_deref(), selector.as_deref(), &value)
                            .await
                            .map(|()| result)
                    })
                })
                .await
            }
            SessionAction::Press {
                name,
                id,
                selector,
                reference,
                key,
            } => {
                let result = match (reference.as_deref(), selector.as_deref()) {
                    (None, None) => format!("pressed {key}"),
                    (reference, selector) => {
                        format!("pressed {key} on {}", element_target(reference, selector))
                    }
                };
                self.with_target(name.as_ref(), id.as_ref(), |session| {
                    Box::pin(async move {
                        session
                            .press_target(reference.as_deref(), selector.as_deref(), &key)
                            .await
                            .map(|()| result)
                    })
                })
                .await
            }
            SessionAction::Screenshot { name, id, path } => {
                self.with_target(name.as_ref(), id.as_ref(), |session| {
                    Box::pin(async move {
                        let written = session.screenshot(path.as_deref()).await?;
                        Ok(format!("screenshot saved to {written}"))
                    })
                })
                .await
            }
            SessionAction::Evaluate {
                name,
                id,
                expression,
            } => {
                self.with_target(name.as_ref(), id.as_ref(), |session| {
                    Box::pin(async move {
                        let value = session.evaluate(&expression).await?;
                        Ok(format!("evaluated to {value}"))
                    })
                })
                .await
            }
            SessionAction::Extract { name, id } => {
                self.with_target(name.as_ref(), id.as_ref(), |session| {
                    Box::pin(async move { session.extract().await })
                })
                .await
            }
            SessionAction::Close { id, name } => self.close_tab(id, name).await,
        }
    }

    /// The committed main-frame URL of the named or id'd session, read from the live CDP actor.
    /// Resolves the target as the session actions do: an `id` names its tab directly, otherwise the
    /// `name` (default `main`) is looked up in the name index. Only `try_lock` is used, so this never
    /// blocks or panics; contention, an unknown target or a tab with no commit yet gives `None`.
    pub fn page_url_blocking(&self, name: Option<&str>, id: Option<&str>) -> Option<String> {
        let id = match id {
            Some(id) => id.to_owned(),
            None => self
                .names
                .try_lock()
                .ok()?
                .get(name.unwrap_or(DEFAULT_TAB))?
                .clone(),
        };
        let sessions = self.sessions.try_lock().ok()?;
        sessions.get(&id)?.url()
    }

    /// Navigate one tab and report where it went. `navigate` and `goto` are the same action under
    /// two names, so both land here.
    async fn navigate_to(
        &self,
        name: Option<String>,
        id: Option<String>,
        url: String,
    ) -> Result<String, BrowserError> {
        self.refuse_blocked(&url).await?;
        let result = format!("navigated to {url}");
        self.with_target(name.as_ref(), id.as_ref(), |session| {
            Box::pin(async move { session.navigate(&url).await.map(|()| result) })
        })
        .await
    }

    /// Consult the navigation guard before any launch or navigation, so a refusal costs no child.
    async fn refuse_blocked(&self, url: &str) -> Result<(), BrowserError> {
        self.policy
            .check(url, self.timeouts.call, true)
            .await
            .map_err(|reason| {
                BrowserError::transport(format!("browser_session refused {url}: {reason}"))
            })
    }

    /// Open a tab: reuse the page already registered under `name`, else launch one (optionally
    /// navigating to `url`) and return its handle.
    async fn open(
        &self,
        name: Option<String>,
        url: Option<String>,
    ) -> Result<String, BrowserError> {
        let name = name.unwrap_or_else(|| DEFAULT_TAB.to_owned());
        let existing = self.names.lock().await.get(&name).cloned();
        if let Some(existing) = existing {
            if let Some(url) = url {
                self.navigate_to(None, Some(existing.clone()), url).await?;
            }
            return Ok(format!("opened {existing}"));
        }
        if let Some(url) = &url {
            self.refuse_blocked(url).await?;
        }
        let chrome = self.browser().await.map_err(BrowserError::transport)?;
        let mut session = PageSession::open_with_policy(
            chrome,
            self.policy.clone(),
            self.cdp_queue_depth,
            self.cdp_frame_max_bytes,
            self.timeouts,
        )
        .await
        .map_err(BrowserError::transport)?;
        if let Some(url) = &url {
            session
                .navigate(url)
                .await
                .map_err(BrowserError::transport)?;
        }
        let id = format!(
            "browser-{}",
            self.next_session.fetch_add(1, Ordering::Relaxed)
        );
        self.names.lock().await.insert(name.clone(), id.clone());
        self.id_names.lock().await.insert(id.clone(), name);
        self.sessions.lock().await.insert(id.clone(), session);
        Ok(format!("opened {id}"))
    }

    /// The shared Chrome, launched on first use. A Chrome that has exited on its own is replaced.
    async fn browser(&self) -> Result<Arc<Chrome>, String> {
        let mut slot = self.browser.lock().await;
        if let Some(chrome) = slot.upgrade()
            && !chrome.has_exited()?
        {
            return Ok(chrome);
        }
        let chrome = Arc::new(
            Chrome::launch(
                self.chrome.as_deref(),
                self.cdp_frame_max_bytes,
                self.timeouts,
            )
            .await?,
        );
        *slot = Arc::downgrade(&chrome);
        Ok(chrome)
    }

    /// Close a tab by handle or name. Closing an already-closed tab is a success so callers can
    /// close idempotently; an unknown one is an error.
    async fn close_tab(
        &self,
        id: Option<String>,
        name: Option<String>,
    ) -> Result<String, BrowserError> {
        if id.is_some() && name.is_some() {
            return Err(BrowserError::invalid_input(
                "browser_session close takes either name or id, not both",
            ));
        }
        if let Some(id) = id {
            return self.close_by_id(&id).await;
        }
        let name = name.unwrap_or_else(|| DEFAULT_TAB.to_owned());
        // Release the `names` guard before `close_by_id`, which re-locks `names`.
        let open = self.names.lock().await.get(&name).cloned();
        if let Some(id) = open {
            self.close_by_id(&id).await
        } else if self.closed_names.lock().await.contains(&name) {
            Ok(format!("closed {name}"))
        } else {
            Err(BrowserError::invalid_input(format!(
                "unknown browser session name {name:?}"
            )))
        }
    }

    async fn close_by_id(&self, id: &str) -> Result<String, BrowserError> {
        // The sessions guard drops at the end of this statement, before the blocking close.
        let removed = self.sessions.lock().await.remove(id);
        if let Some(session) = removed {
            self.closed_ids.lock().await.insert(id.to_owned());
            if let Some(name) = self.id_names.lock().await.remove(id) {
                // A generated id shares its string with a distinct named tab; drop the name
                // mapping only when it still points at this handle, so closing one tab cannot
                // orphan a live named one, and only record the name closed when a mapping was
                // removed.
                let removed = {
                    let mut names = self.names.lock().await;
                    if names.get(&name).map(String::as_str) == Some(id) {
                        names.remove(&name);
                        true
                    } else {
                        false
                    }
                };
                if removed {
                    self.closed_names.lock().await.insert(name);
                }
            }
            tokio::task::spawn_blocking(move || drop(session))
                .await
                .map_err(|err| BrowserError::transport(err.to_string()))?;
            Ok(format!("closed {id}"))
        } else if self.closed_ids.lock().await.contains(id) {
            Ok(format!("closed {id}"))
        } else {
            Err(BrowserError::invalid_input(format!(
                "unknown browser session id {id:?}"
            )))
        }
    }

    /// The tab name an `observe` reply carries: the registered name, or the handle itself when the
    /// tab was opened without one.
    async fn target_name(
        &self,
        name: Option<&String>,
        id: Option<&String>,
    ) -> Result<String, BrowserError> {
        if let Some(id) = id {
            if name.is_some() {
                return Err(BrowserError::invalid_input(
                    "browser_session target takes either name or id, not both",
                ));
            }
            return Ok(self
                .id_names
                .lock()
                .await
                .get(id)
                .cloned()
                .unwrap_or_else(|| id.clone()));
        }
        Ok(name.map(String::as_str).unwrap_or(DEFAULT_TAB).to_owned())
    }

    /// Resolve a `name`/`id` target to the open tab handle, defaulting to the `main` tab when
    /// neither is supplied.
    async fn resolve_id(
        &self,
        name: Option<&String>,
        id: Option<&String>,
    ) -> Result<String, BrowserError> {
        if let Some(id) = id {
            if name.is_some() {
                return Err(BrowserError::invalid_input(
                    "browser_session target takes either name or id, not both",
                ));
            }
            return Ok(id.clone());
        }
        let name = name.map(String::as_str).unwrap_or(DEFAULT_TAB);
        self.names.lock().await.get(name).cloned().ok_or_else(|| {
            BrowserError::invalid_input(format!("unknown browser session name {name:?}"))
        })
    }

    async fn with_target<F>(
        &self,
        name: Option<&String>,
        id: Option<&String>,
        operation: F,
    ) -> Result<String, BrowserError>
    where
        F: for<'a> FnOnce(
            &'a mut PageSession,
        )
            -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>,
    {
        let id = self.resolve_id(name, id).await?;
        let mut sessions = self.sessions.lock().await;
        let session = sessions.get_mut(&id).ok_or_else(|| {
            BrowserError::invalid_input(format!("unknown browser session id {id:?}"))
        })?;
        operation(session).await.map_err(BrowserError::transport)
    }
}

/// How a result line names the element an action acted on.
fn element_target(reference: Option<&str>, selector: Option<&str>) -> String {
    match (reference, selector) {
        (Some(reference), _) => format!("ref {reference}"),
        (None, Some(selector)) => format!("selector {selector}"),
        (None, None) => "the page focus".to_owned(),
    }
}

//! What plain stdio servers told this process at connect, and the clients built from it without
//! starting a child. A dormant client is a `StdioLink` with no connection, so its first call takes
//! the restart path: `ensure` starts the child and the handshake runs.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use frank_fs::git_worktree::linked_worktree;
use frank_fs::path_utils::expand_tilde;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use super::{Catalog, McpClient, Shared, StdioLink, Transport, effective_timeout, stdio_spec};
use crate::mcp::config::{McpServerConfig, McpTransport};
use crate::mcp::{ConnectTarget, connect_within, lock, mask};
use crate::supervisor::ChildKey;

/// One row's catalog, or the error of the connect that was to fill it.
type Cell = Arc<OnceCell<Result<Arc<Mutex<Catalog>>, String>>>;

/// One entry per row config and [`key_dir`] this process has connected, or is connecting. A failed
/// connect removes its entry, and [`forget`] removes them all. A client's reconnect writes its
/// handshake into the shared catalog.
static CATALOGS: Mutex<Vec<(McpServerConfig, PathBuf, Cell)>> = Mutex::new(Vec::new());

/// Forgets every remembered catalog, so the next lane asks its server again.
pub(in crate::mcp) fn forget() {
    lock(&CATALOGS).clear();
}

/// Connects a plain stdio row once per process and directory. The caller that finds no catalog
/// connects and keeps that connection; callers meanwhile wait for it and share its error. Every
/// other caller gets a dormant client.
pub(in crate::mcp) async fn connect(
    name: &str,
    config: &McpServerConfig,
    target: &ConnectTarget<'_>,
) -> Result<McpClient, String> {
    let cell = cell_for(config, key_dir(config, target.cwd));
    let mut first = None;
    let (slot, leading) = (&mut first, &cell);
    let known = cell
        .get_or_init(move || lead(name, config, target, leading, slot))
        .await;
    if let Some(client) = first {
        return Ok(client);
    }
    dormant(name, config, target, Arc::clone(known.as_ref()?)).await
}

fn cell_for(config: &McpServerConfig, dir: PathBuf) -> Cell {
    let mut catalogs = lock(&CATALOGS);
    if let Some((.., cell)) = catalogs
        .iter()
        .find(|(known, at, _)| known == config && *at == dir)
    {
        return Arc::clone(cell);
    }
    let cell = Cell::default();
    catalogs.push((config.clone(), dir, Arc::clone(&cell)));
    cell
}

/// The directory a catalog belongs to: the row's `cwd`, or else the lane's. A linked worktree takes
/// the same place in its main checkout, so the two share one start, unless the row names a file in
/// either.
fn key_dir(config: &McpServerConfig, cwd: &Path) -> PathBuf {
    let McpTransport::Stdio {
        command,
        args,
        env,
        cwd: server_cwd,
    } = &config.transport
    else {
        return cwd.to_path_buf();
    };
    let canonical = |dir: &Path| fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if let Some(dir) = server_cwd {
        // A `~` that cannot expand fails the connect, which removes the entry.
        let dir = expand_tilde(dir).unwrap_or_else(|_| PathBuf::from(dir));
        return canonical(&cwd.join(dir));
    }
    let here = canonical(cwd);
    let Some(linked) = linked_worktree(&here) else {
        return here;
    };
    let Ok(below) = here.strip_prefix(&linked.root) else {
        return here;
    };
    let there = linked.main.join(below);
    // A command without a `/` is found on `PATH`; an argument or value may follow a `=`.
    let command = Some(command).filter(|command| command.contains('/'));
    let named = command
        .into_iter()
        .chain(args)
        .chain(env.values())
        .flat_map(|value| [Some(value.as_str()), value.split_once('=').map(|(_, v)| v)])
        .flatten()
        .filter(|value| !value.is_empty() && Path::new(value).is_relative())
        .any(|value| here.join(value).exists() || there.join(value).exists());
    if named { here } else { there }
}

/// The connect that fills `cell`. The connected client goes to `first`.
async fn lead(
    name: &str,
    config: &McpServerConfig,
    target: &ConnectTarget<'_>,
    cell: &Cell,
    first: &mut Option<McpClient>,
) -> Result<Arc<Mutex<Catalog>>, String> {
    match connect_within(name, config, target).await {
        Ok(client) => {
            let catalog = Arc::clone(&client.shared.catalog);
            *first = Some(client);
            Ok(catalog)
        }
        Err(error) => {
            lock(&CATALOGS).retain(|(.., other)| !Arc::ptr_eq(other, cell));
            Err(error)
        }
    }
}

/// A client with `catalog` and no child. Its spec and masking are resolved as a connect resolves
/// them.
async fn dormant(
    name: &str,
    config: &McpServerConfig,
    target: &ConnectTarget<'_>,
    catalog: Arc<Mutex<Catalog>>,
) -> Result<McpClient, String> {
    let ConnectTarget {
        app,
        caps,
        children,
        supervisor,
        cwd,
        root_session_id,
        ..
    } = *target;
    let timeout = effective_timeout(config, app);
    let shown = Arc::new(mask::for_connect(&config.transport, app, caps).await);
    let spec = stdio_spec(
        ChildKey::Mcp(Arc::from(name)),
        name,
        &config.transport,
        app,
        caps,
        children,
        cwd,
        root_session_id,
        Vec::new(),
    )
    .await?;
    let shared = Shared {
        catalog,
        ..Shared::new(name, None, caps)
    };
    let link = StdioLink::new(
        spec,
        Arc::clone(supervisor),
        app.clone(),
        timeout,
        CancellationToken::new(),
        shared.clone(),
        children.restart_max,
        shown,
    );
    Ok(McpClient::new(
        Transport::Stdio(Arc::new(link)),
        shared,
        timeout,
    ))
}

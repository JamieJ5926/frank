//! Single-flight refresh of a stored OAuth login, over the provider's own grant: `xai` and
//! `chatgpt` post a form refresh, and every other provider the Claude JSON one.
//!
//! This module holds the single-flight core and the store-backed `fresh_login`. Anthropic rotates refresh tokens, so two
//! refreshes that run at once can leave the store holding a consumed token. Concurrent tasks in one
//! process share a per-store async lock; concurrent processes share a `<store>.lock` file. Either
//! way, the waiter reloads the store under its lock and returns the fresh login when another holder
//! already refreshed it.

use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use super::store::{self, StoredLogin};
use super::{chatgpt, claude, xai};

static REFRESH_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The stores whose access token an API call rejected with a 401. A refresh of such a store runs
/// whatever its expiry says, and the successful refresh clears its mark.
static FORCED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// The refresh timeouts, set once per process from the refresh settings keys (`configure`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshLimits {
    /// The HTTP request timeout of one refresh (`login.refreshRequestSecs`).
    pub request: Duration,
    /// How long a refresh waits for another process to release the store's lock file (`login.refreshLockWaitSecs`).
    pub lock_wait: Duration,
    /// A `<store>.lock` file older than this was left by a process that died (`login.refreshLockStaleSecs`).
    pub lock_stale: Duration,
    /// The poll interval while a refresh waits for the lock file (`login.refreshLockPollMs`).
    pub lock_poll: Duration,
}

static LIMITS: RwLock<Option<RefreshLimits>> = RwLock::new(None);

/// Sets the refresh limits for this process. The caller is the settings load, which has already
/// checked them (`check_ranges`); a second call replaces the first.
pub fn configure(limits: RefreshLimits) {
    *LIMITS.write().unwrap_or_else(|e| e.into_inner()) = Some(limits);
}

/// The configured limits. Panics when `configure` has not run: every process that refreshes a login loads settings first.
fn limits() -> RefreshLimits {
    LIMITS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .expect("refresh limits are configured at settings load (login.refresh* keys)")
}

/// The request timeout of one token call (`login.refreshRequestSecs`), shared by the login exchange.
pub fn request_timeout() -> Duration {
    limits().request
}

fn lock_for(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = REFRESH_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// The sink a refreshed login is handed to.
type ShipSink = Arc<dyn Fn(&StoredLogin) + Send + Sync>;

/// The process's sink for each login it refreshes (`configure_ship`).
static SHIP: RwLock<Option<ShipSink>> = RwLock::new(None);

/// Sets the sink for refreshed logins. The settings load gives it every `[machines]` peer, so each
/// refresh in this process reaches them. A second call replaces the first.
pub fn configure_ship(ship: ShipSink) {
    *SHIP.write().unwrap_or_else(|e| e.into_inner()) = Some(ship);
}

/// Hands `login` to the sink on the blocking pool, because the sink makes ssh-forward calls. A
/// process with no sink ships nothing; a sink that fails is reported, and the next refresh ships again.
pub async fn ship_login(login: StoredLogin) {
    let ship = SHIP.read().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(ship) = ship else { return };
    if let Err(error) = tokio::task::spawn_blocking(move || ship(&login)).await {
        eprintln!("frank: shipping a login failed: {error}");
    }
}

/// Makes the owners' logins current for a received login that needs one: the process's sink asks each
/// `[machines]` peer to ship (`login_ship::configure`). It runs on the blocking pool, and the caller
/// reads the store again afterwards.
pub type PullSink = Arc<dyn Fn(&Path) + Send + Sync>;

/// The process's pull sink (`configure_pull`).
static PULL: RwLock<Option<PullSink>> = RwLock::new(None);

/// Sets the sink that asks the owners to ship their logins. The settings load gives it every `[machines]`
/// peer. A process with no sink does not pull, so a received login past its expiry is refused.
pub fn configure_pull(pull: PullSink) {
    *PULL.write().unwrap_or_else(|e| e.into_inner()) = Some(pull);
}

/// Marks the login at `path` for a refresh on its next use, whatever its expiry says. A provider
/// calls this after the API rejects the access token with a 401.
pub fn force_refresh(path: &Path) {
    forced_set().insert(path.to_path_buf());
}

fn is_forced(path: &Path) -> bool {
    forced_set().contains(path)
}

fn clear_forced(path: &Path) {
    forced_set().remove(path);
}

fn forced_set() -> MutexGuard<'static, HashSet<PathBuf>> {
    FORCED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Returns true when a token that expires at `expires_at_ms` is still usable after `skew_secs` more
/// seconds, measured from `now_ms`.
pub fn expiry_is_fresh(expires_at_ms: i64, skew_secs: u64, now_ms: i64) -> bool {
    let skew_ms = i64::try_from(skew_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
    expires_at_ms > now_ms.saturating_add(skew_ms)
}

/// Run `refresh` under a per-key async lock.
///
/// After acquiring the lock, `reload` fetches the currently stored credentials. If `already_refreshed`
/// accepts them, they are returned directly. Otherwise `refresh` runs with the reloaded state so it
/// can prefer the newest stored refresh token.
pub async fn single_flight<T, Reload, Fresh, Refresh, Fut>(
    key: String,
    reload: Reload,
    already_refreshed: Fresh,
    refresh: Refresh,
) -> Result<T>
where
    Reload: FnOnce() -> Option<T>,
    Fresh: FnOnce(&T) -> bool,
    Refresh: FnOnce(Option<T>) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let lock = lock_for(&key);
    let _guard = lock.lock().await;
    let current = reload();
    if let Some(current) = current {
        if already_refreshed(&current) {
            return Ok(current);
        }
        return refresh(Some(current)).await;
    }
    refresh(None).await
}

/// Returns the login at `path`, refreshing it first when its access token is near expiry. A fresh
/// login is read and returned with no lock and no network call. Errors when no login is stored at
/// `path`, when the refresh endpoint refuses the refresh token, or when the store cannot be written.
pub async fn fresh_login(path: &Path) -> Result<StoredLogin> {
    // Read the mark before the store. The refresh that clears a mark has already written the store by
    // then, so a clear mark here comes with a store read that sees the new login.
    let forced = is_forced(path);
    // A pending rotated token must be written back even when the store path cannot be read.
    if pending_rotated(path).is_some() {
        // The same owner pull as below, for a received login whose stored copy has expired or was marked by a 401.
        if store::read(path)
            .is_ok_and(|login| login.received && (forced || !is_fresh(&login).unwrap_or(false)))
        {
            pull_owners(path).await;
        }
        return single_flight(
            path.display().to_string(),
            || store::read(path).ok(),
            |current| {
                pending_rotated(path).is_none()
                    && !is_forced(path)
                    && is_fresh(current).unwrap_or(false)
            },
            |_| refresh_and_ship(path),
        )
        .await;
    }
    let observed = store::read(path)?;
    if !forced && is_fresh(&observed)? {
        return Ok(observed);
    }
    // A received login that needs a refresh asks its owners to ship first, before the store lock is taken:
    // a slow owner then never holds the lock another process waits on.
    if observed.received {
        pull_owners(path).await;
    }
    single_flight(
        path.display().to_string(),
        || store::read(path).ok(),
        |current| {
            pending_rotated(path).is_none()
                && !is_forced(path)
                && is_fresh(current).unwrap_or(false)
        },
        |_| refresh_and_ship(path),
    )
    .await
}

/// A login is fresh while its access token is usable. The refresh skew only sets when this machine
/// refreshes a login it owns: a received login is never refreshed here, so it is served until it expires.
fn is_fresh(login: &StoredLogin) -> Result<bool> {
    let skew_secs = if login.received {
        0
    } else {
        login.refresh_skew_secs
    };
    Ok(expiry_is_fresh(
        login.expires_at_ms,
        skew_secs,
        store::now_ms()?,
    ))
}

/// Refreshes the store at `path` while holding its lock file. Another process may have refreshed
/// the store while this one waited, so the store is read again under the lock before any request.
/// The bool is whether this call rotated the login; `refresh_and_ship` ships it once the lock is released.
async fn refresh_locked(path: &Path) -> Result<(StoredLogin, bool)> {
    let _lock = LockFile::acquire(path).await?;
    if let Some(restored) = restore_rotated(path)? {
        clear_forced(path);
        return Ok((restored, true));
    }
    let current = store::read(path)?;
    if !is_forced(path) && is_fresh(&current)? {
        return Ok((current, false));
    }
    if current.received {
        return serve_received(path, &current).map(|login| (login, false));
    }
    // The client is built per refresh so the request timeout set at each settings load applies;
    // refreshes are rare.
    let client = reqwest::Client::builder()
        .timeout(limits().request)
        .build()
        .context("building the refresh client")?;
    let (current, refreshed) = match refresh_once(&client, &current).await {
        Ok(refreshed) => (current, refreshed),
        // Another holder may have rotated the refresh token and shipped its login here since this
        // store was read. Read it once: a fresh one is served, a stale one is refreshed in turn.
        Err(error) => {
            let Some(newer) = rotated_since(path, &current) else {
                return Err(error);
            };
            if is_fresh(&newer)? {
                clear_forced(path);
                return Ok((newer, false));
            }
            let refreshed = refresh_once(&client, &newer).await?;
            (newer, refreshed)
        }
    };
    let now = store::now_ms()?;
    let expires_in_ms =
        i64::try_from(refreshed.expires_in.saturating_mul(1000)).unwrap_or(i64::MAX);
    let next = StoredLogin {
        access_token: refreshed.access_token,
        refresh_token: refreshed
            .refresh_token
            .or_else(|| current.refresh_token.clone()),
        account_id: refreshed.account_id.or_else(|| current.account_id.clone()),
        expires_at_ms: now.saturating_add(expires_in_ms),
        received: false,
        ..current
    };
    let previous = current.refresh_token.clone();
    let next = commit_rotated(path, next, previous)?;
    clear_forced(path);
    Ok((next, true))
}

/// The single-flight refresh body: `refresh_locked`, then the ship of a login it rotated. The ship runs
/// after the store lock is released, so a row that does not answer never holds the lock another process
/// waits on.
async fn refresh_and_ship(path: &Path) -> Result<StoredLogin> {
    // The provider consumes the refresh token when it answers, so the refresh runs in its own task:
    // a caller cancelled while the answer is in flight must not drop it and leave the consumed token stored.
    let path = path.to_path_buf();
    tokio::spawn(async move {
        let (login, rotated) = refresh_locked(&path).await?;
        if rotated {
            ship_login(copy_login(&login)).await;
        }
        Ok(login)
    })
    .await
    .map_err(|error| anyhow!("the token refresh task ended: {error}"))?
}

/// The error for a login another machine owns. This machine never refreshes such a login: the refresh
/// rotates the refresh token the owner holds, which would refuse the owner's copy. The message names
/// the check the reader can run, `frank host status`, which shows whether the owner answers.
fn owned_elsewhere(login: &StoredLogin) -> anyhow::Error {
    anyhow!(
        "login {}-{} belongs to another machine, and no fresh copy of it has reached this one; `frank host status` shows whether that machine answers",
        login.provider,
        login.label
    )
}

/// Asks the owners to ship their logins, through the process's pull sink, on the blocking pool. A process
/// with no sink does not pull. The caller reads the store again afterwards.
async fn pull_owners(path: &Path) {
    let pull = PULL.read().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(pull) = pull {
        let store_path = path.to_path_buf();
        if let Err(error) = tokio::task::spawn_blocking(move || pull(&store_path)).await {
            eprintln!("frank: pulling the owner's logins failed: {error}");
        }
    }
}

/// Serves a received login that needs a refresh, once the store is read again: `fresh_login` asked the
/// owners to ship before the store lock was taken, so a fresh login is served and clears the mark a 401
/// left. Otherwise the error names the owner.
fn serve_received(path: &Path, held: &StoredLogin) -> Result<StoredLogin> {
    let newer = store::read(path)?;
    if is_fresh(&newer)? {
        clear_forced(path);
        return Ok(newer);
    }
    Err(owned_elsewhere(held))
}

/// One refresh grant against the endpoint and scope the login was stored with. A received login is
/// refused here whichever path reaches this function.
async fn refresh_once(client: &reqwest::Client, login: &StoredLogin) -> Result<claude::Refreshed> {
    if login.received {
        return Err(owned_elsewhere(login));
    }
    match login.provider.as_str() {
        "chatgpt" => chatgpt::refresh(client, login).await,
        "xai" => xai::refresh(client, login).await,
        _ => claude::refresh(client, login).await,
    }
}

/// The login at `path` when its refresh token is not `used`'s: another holder rotated it since `used`
/// was read.
fn rotated_since(path: &Path, used: &StoredLogin) -> Option<StoredLogin> {
    store::read(path)
        .ok()
        .filter(|stored| stored.refresh_token != used.refresh_token)
}

/// The exclusive `<store>.lock` file. Line 1 holds a random token only this holder knows, and line 2
/// holds this holder's stale age in seconds. A waiter judges staleness by line 2. Dropping the file
/// removes it on every exit path, but never a file another holder has taken over.
struct LockFile {
    path: PathBuf,
    token: String,
}

impl LockFile {
    async fn acquire(store_path: &Path) -> Result<Self> {
        let path = lock_path(store_path);
        let limits = limits();
        let deadline = Instant::now()
            .checked_add(limits.lock_wait)
            .context("login.refreshLockWaitSecs is too large")?;
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    let token = format!("{:016x}", rand::random::<u64>());
                    let body = format!("{token}\n{}", limits.lock_stale.as_secs());
                    if let Err(error) = file.write_all(body.as_bytes()) {
                        let _ = std::fs::remove_file(&path);
                        return Err(error).with_context(|| format!("writing {}", path.display()));
                    }
                    return Ok(Self { path, token });
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    if let Some(token) = stale_token(&path, limits.lock_stale) {
                        reap(&path, &token)?;
                        continue;
                    }
                    if Instant::now() >= deadline {
                        bail!(
                            "timed out after {}s waiting for {}",
                            limits.lock_wait.as_secs(),
                            path.display()
                        );
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    tokio::time::sleep(limits.lock_poll.min(left)).await;
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("creating {}", path.display()));
                }
            }
        }
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        if std::fs::read_to_string(&self.path)
            .is_ok_and(|held| held.lines().next() == Some(self.token.as_str()))
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn lock_path(store_path: &Path) -> PathBuf {
    let mut name = store_path.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// The token of the lock at `path` when it is stale: older than the stale age its holder wrote on the
/// second line (the reader's `lock_stale` for a file that wrote none). An empty file, left by a holder
/// that died before it wrote its token, is stale by age like any other. `None` when the lock is live
/// or gone.
fn stale_token(path: &Path, reader_stale: Duration) -> Option<String> {
    let held = std::fs::read_to_string(path).ok()?;
    let mut lines = held.lines();
    let token = lines.next().unwrap_or_default().to_string();
    let stale = lines
        .next()
        .and_then(|secs| secs.parse::<u64>().ok())
        .map_or(reader_stale, Duration::from_secs);
    let modified = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()?;
    (modified.elapsed().ok()? > stale).then_some(token)
}

/// Removes the stale lock `token` at `path` without removing a lock another holder wrote since the
/// check: the file is renamed aside first and removed only when it still holds `token`. A different
/// lock the rename moved goes back to `path`, unless a third holder already took the path.
fn reap(path: &Path, token: &str) -> Result<()> {
    let aside = PathBuf::from(format!(
        "{}.reap-{:016x}",
        path.display(),
        rand::random::<u64>()
    ));
    match std::fs::rename(path, &aside) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("removing stale {}", path.display()));
        }
    }
    let moved = std::fs::read_to_string(&aside).unwrap_or_default();
    if moved.lines().next().unwrap_or_default() != token {
        match std::fs::hard_link(&aside, path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("restoring {}", path.display()));
            }
        }
    }
    let _ = std::fs::remove_file(&aside);
    Ok(())
}

/// A rotated login whose store write failed, plus the refresh token it replaced.
struct KeptRotated {
    previous_refresh: Option<String>,
    login: StoredLogin,
}

/// A rotated login whose store write failed, held in memory until a write succeeds.
static PENDING_ROTATED: LazyLock<Mutex<HashMap<PathBuf, KeptRotated>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn pending_map() -> MutexGuard<'static, HashMap<PathBuf, KeptRotated>> {
    PENDING_ROTATED.lock().unwrap_or_else(|e| e.into_inner())
}

fn copy_login(login: &StoredLogin) -> StoredLogin {
    StoredLogin {
        provider: login.provider.clone(),
        label: login.label.clone(),
        access_token: login.access_token.clone(),
        refresh_token: login.refresh_token.clone(),
        expires_at_ms: login.expires_at_ms,
        scopes: login.scopes.clone(),
        token_url: login.token_url.clone(),
        client_id: login.client_id.clone(),
        refresh_skew_secs: login.refresh_skew_secs,
        account_email: login.account_email.clone(),
        account_uuid: login.account_uuid.clone(),
        account_id: login.account_id.clone(),
        received: login.received,
    }
}

/// The file beside the store that keeps a rotated login when the store write fails.
fn rescue_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".rotated");
    PathBuf::from(name)
}

fn prev_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".rotated.prev");
    PathBuf::from(name)
}

fn same_grant(left: &StoredLogin, right: &StoredLogin) -> bool {
    left.refresh_token == right.refresh_token && left.access_token == right.access_token
}

/// Keeps `next` in memory and, best effort, beside the store. `previous` is the refresh token the
/// provider just consumed, so a later restore can tell that store from a newer login.
fn remember_rotated(path: &Path, next: &StoredLogin, previous: Option<String>) {
    let copy = copy_login(next);
    let _ = store::write(&rescue_path(path), &copy);
    if let Some(token) = &previous {
        let _ = store::write_private(&prev_path(path), token.as_bytes());
    }
    pending_map().insert(
        path.to_path_buf(),
        KeptRotated {
            previous_refresh: previous,
            login: copy,
        },
    );
}

/// Drops this process's pending login. Removes the rescue file only when it still holds that login,
/// so another process's newer rescue is left in place.
fn forget_rotated(path: &Path, ours: &StoredLogin) {
    pending_map().remove(path);
    let rescue = rescue_path(path);
    if store::read(&rescue).is_ok_and(|saved| same_grant(&saved, ours)) {
        let _ = std::fs::remove_file(&rescue);
        let _ = std::fs::remove_file(prev_path(path));
    }
}

fn pending_rotated(path: &Path) -> Option<StoredLogin> {
    load_kept(path).map(|kept| kept.login)
}

fn load_kept(path: &Path) -> Option<KeptRotated> {
    if let Some(kept) = pending_map().get(path) {
        return Some(KeptRotated {
            previous_refresh: kept.previous_refresh.clone(),
            login: copy_login(&kept.login),
        });
    }
    let login = store::read(&rescue_path(path)).ok()?;
    let previous_refresh = std::fs::read_to_string(prev_path(path))
        .ok()
        .filter(|token| !token.is_empty());
    Some(KeptRotated {
        previous_refresh,
        login,
    })
}

// The store write is the success gate: a failed write keeps the rotated token and fails the refresh.
fn commit_rotated(path: &Path, next: StoredLogin, previous: Option<String>) -> Result<StoredLogin> {
    match store::write(path, &next) {
        Ok(()) => {
            forget_rotated(path, &next);
            Ok(next)
        }
        Err(error) => {
            remember_rotated(path, &next, previous);
            Err(error)
        }
    }
}

/// Writes a rotated login that an earlier failed store write kept, unless the store already holds a
/// different grant. Never calls the provider.
fn restore_rotated(path: &Path) -> Result<Option<StoredLogin>> {
    let Some(kept) = load_kept(path) else {
        return Ok(None);
    };
    match store::read(path) {
        Ok(stored) if same_grant(&stored, &kept.login) => {
            forget_rotated(path, &kept.login);
            Ok(Some(stored))
        }
        Ok(stored) if stored.refresh_token != kept.previous_refresh => {
            forget_rotated(path, &kept.login);
            Ok(None)
        }
        _ => commit_rotated(path, kept.login, kept.previous_refresh).map(Some),
    }
}


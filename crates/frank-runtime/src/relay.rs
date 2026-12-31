//! The key holder's relay server: a peer machine's `RelayProvider` connects to a unix socket,
//! sends one JSON request line and reads event lines back, then one `done` line, or one
//! `refused` line before any event. Wire shapes live beside the client in
//! `frank_ai::relay`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::pin::pin;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use frank_ai::accounts::{Route, Spend};
use frank_ai::cache::{CacheOptions, CacheRetention};
use frank_ai::catalog::{
    ModelRow, RELAY_ROWS_FILE, USER_MODELS_FILE, clamp_level, find_in_rows, load_merged,
    providers_with_env_credential, supported_levels,
};
use frank_ai::idle::IdleTimeout;
use frank_ai::provider::Endpoint;
use frank_ai::retry::ProviderError;
use frank_ai::stream::{StreamOptions, ThinkingBudgets};
use frank_archive::accounts;
use frank_archive::index::{Job, Location};
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::put_relay_rows::PutRelayRows;
use frank_rpc::forward::{ForwardSpec, SpecError, local_socket};
use frank_rpc::lane_client::{Connector, call_within_if};
use frank_rpc::protocol::PUT_RELAY_ROWS;
use frank_session::session::entries::CallEntry;
use frank_settings::Settings;
use frank_settings::lanes::LanesSettings;
use frank_settings::metrics::MetricsSettings;
use frank_settings::providers::{AccountsSettings, ThinkingBudgets as SettingsThinkingBudgets};
use frank_settings::relay::RelaySettings;
use frank_settings::remote::Machine;
use frank_settings::rpc::RpcSettings;
use frank_types::{
    AssistantMessage, AssistantMessageEvent, Call, Context, FailureCode, Ledger, Purpose,
    StopReason, ThinkingLevel, fnv1a_64, now_iso8601, now_ms,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use crate::generation::{Generation, Kept, Watched};

/// The directory under `daemon.dir` holding one relay socket per machine.
pub const RELAY_DIR: &str = "relay";

/// The relay listener socket path for machine `name` on this key holder:
/// `<daemon.dir>/relay/<name>.sock`.
pub fn socket_path(daemon_dir: &Path, name: &str) -> PathBuf {
    daemon_dir.join(RELAY_DIR).join(format!("{name}.sock"))
}

/// The reverse forward that binds `relay_socket` on the relay machine and carries it back to this
/// key holder's relay listener at [`socket_path`].
pub fn forward_spec(
    daemon_dir: &Path,
    name: &str,
    ssh: &str,
    relay_socket: &Path,
) -> Result<ForwardSpec, SpecError> {
    ForwardSpec::relay(name, ssh, &socket_path(daemon_dir, name), relay_socket)
}

/// Ships the catalog rows this key holder can serve to `machine`'s `relay_socket` over the forward
/// the daemon keeps to it, when the machine sets one. Each row is its `Model` with headers cleared, so
/// no credential header leaves this machine; `credentialCommand` and `accounts` live on the catalog
/// row and are never sent. A row is skipped when it is itself relayed, or when the route
/// [`RelayServer`] would build for it fails: its provider is off, or its accounts are undefined or
/// all disabled. No credential command runs. An empty list is still sent, so it replaces the peer's
/// old rows. A daemon that does not name [`PUT_RELAY_ROWS`] receives nothing and returns an error.
pub async fn ship_rows(
    agent_dir: &Path,
    daemon_dir: &Path,
    machine: &Machine,
    settings: &Settings,
) -> Result<()> {
    ship_rows_for(agent_dir, daemon_dir, machine, settings, None).await
}

/// Like [`ship_rows`], but refuse before sending if the carried chat's model cannot ship.
pub async fn ship_rows_for(
    agent_dir: &Path,
    daemon_dir: &Path,
    machine: &Machine,
    settings: &Settings,
    required_model: Option<&str>,
) -> Result<()> {
    let Some(relay_socket) = machine.relay_socket.as_ref() else {
        return Ok(());
    };
    let auth_dir = accounts::auth_dir(settings.auth_dir.as_deref());
    let loaded = accounts::load(agent_dir, auth_dir)?;
    let cooldown = settings.get::<AccountsSettings>().cooldown_policy();
    let mut rows = Vec::new();
    let mut missing = required_model;
    for row in load_merged(agent_dir)? {
        let required = missing.filter(|selector| {
            selector.split_once('/') == Some((row.model.provider.as_str(), row.model.id.as_str()))
        });
        if row.relay.is_some() {
            if let Some(model) = required {
                anyhow::bail!("the key holder cannot relay {model}: it is itself a relayed row");
            }
            continue;
        }
        if let Err(error) = accounts::route_for_row(
            &row,
            &loaded.file,
            agent_dir,
            None,
            cooldown,
            &settings.disabled_providers,
        ) {
            if let Some(model) = required {
                anyhow::bail!("the key holder cannot relay {model}: {error:#}");
            }
            continue;
        }
        let mut model = row.model;
        model.headers.clear();
        rows.push(model);
        if required.is_some() {
            missing = None;
        }
    }
    if let Some(model) = missing {
        anyhow::bail!("model {model} is not in the key holder's catalog");
    }
    let max_reply_bytes = settings.get::<RpcSettings>().reply_max_bytes;
    let timeout = Duration::from_secs(settings.get::<LanesSettings>().call_timeout_secs);
    let connector = Connector::Peer {
        name: machine.name.clone(),
        socket: local_socket(daemon_dir, &machine.name),
    };
    let op = Op::PutRelayRows(PutRelayRows {
        relay_socket: relay_socket.clone(),
        rows,
    });
    tokio::task::spawn_blocking(move || {
        call_within_if(&connector, op, timeout, max_reply_bytes, PUT_RELAY_ROWS)
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .map(|_| ())
            .ok_or_else(|| anyhow::anyhow!("the peer daemon does not take relay rows ({PUT_RELAY_ROWS})"))
    })
    .await
    .map_err(|error| anyhow::anyhow!("relay row ship aborted: {error}"))?
}

/// Ships the key holder's rows to `machine`'s `relaySocket` at placement, when it sets one, logging
/// a failure rather than stopping the placement.
pub async fn ship_relays(
    agent_dir: &Path,
    daemon_dir: &Path,
    machine: &Machine,
    settings: &Settings,
) {
    if let Err(error) = ship_rows(agent_dir, daemon_dir, machine, settings).await {
        eprintln!(
            "frank-daemon: relay rows not shipped to {}: {error:#}",
            machine.name
        );
    }
}

/// Builds the relay provider the stream path hands a relayed row's request to, from the
/// `relay_connect_timeout_ms` setting, and publishes it for this process. The settings load calls
/// this before a request runs; a later call replaces the provider.
pub fn install_provider(settings: &frank_settings::Settings) {
    frank_ai::relay::install(frank_ai::relay::RelayProvider::new(
        settings.get::<RelaySettings>().relay_connect_timeout_ms,
    ));
}

/// The one request line the peer sends: the model call the key holder runs.
#[derive(Deserialize)]
struct Request {
    v: u32,
    model: String,
    context: Context,
    level: ThinkingLevel,
    options: RequestOptions,
    #[serde(default)]
    lane: String,
    /// The peer's conversation digest; empty when the call runs outside a session.
    #[serde(default)]
    session: String,
    purpose: Purpose,
    #[serde(default)]
    attempt: u16,
    /// The account label of the conversation's last reply; older peers send none.
    #[serde(default)]
    account: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestOptions {
    json_object: bool,
    fast_mode: bool,
    /// The cache lifetime the peer asks for; older peers send none.
    #[serde(default)]
    cache_retention: Option<CacheRetention>,
}

/// One reply line: an event, the final done, or a refusal before any event.
#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Reply<'a> {
    Event { event: &'a AssistantMessageEvent },
    Done { done: Done<'a> },
    Refused { refused: Refused },
}

#[derive(Serialize)]
struct Done<'a> {
    message: &'a AssistantMessage,
    calls: &'a [Call],
}

/// The refusal the key holder answers the call with before any event.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Refused {
    code: FailureCode,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_ms: Option<u64>,
    no_retry: bool,
}

/// What is kept for a (machine, model) call: its route, what its accounts have spent, and when it
/// last served one.
struct KeptRoute {
    /// `None` once the generation it was built from is gone, until the next call builds it again.
    route: Option<std::rc::Rc<RefCell<Route>>>,
    spend: Spend,
    last_used: Instant,
}

/// Serves relayed model calls for the key holder. One call per accepted connection: it resolves
/// the named row in this holder's own catalog, keeps one route per (machine, model) until it is
/// idle past `relay.routeIdleSecs`, and streams the reply back. A peer's lanes share that route, so
/// an account's usage cap is one cap for the peer, not one per lane. Each call reads the global
/// settings layer of the live generation for its request line, and again after it gets its slot, so
/// a settings or account change applies to the next call; a new generation drops every kept route
/// and keeps what its accounts have spent.
pub struct RelayServer {
    agent_dir: PathBuf,
    /// The live generation this holder's settings are read from.
    generation: Box<dyn Fn() -> Result<Arc<Generation>>>,
    /// The lane this holder lists for a `(machine, peer lane)` pair it mirrors, or `None`. See `holder_lane`.
    mirror_lane: Box<dyn Fn(&str, &str) -> Option<String>>,
    routes: RefCell<HashMap<(String, String), KeptRoute>>,
    /// The generation `routes` were built from; see `route`.
    routes_from: RefCell<Option<Arc<Generation>>>,
    /// The merged catalog rows of `agent_dir`, by the providers whose key variable is set; see
    /// `find_row`.
    catalog: Kept<Vec<String>, Arc<[ModelRow]>>,
    /// Sequence for the entry ids of recorded calls; see `record_calls`.
    next_entry: Cell<u64>,
}

impl RelayServer {
    pub fn new(
        agent_dir: PathBuf,
        generation: Box<dyn Fn() -> Result<Arc<Generation>>>,
        mirror_lane: Box<dyn Fn(&str, &str) -> Option<String>>,
    ) -> Self {
        Self {
            agent_dir,
            generation,
            mirror_lane,
            routes: RefCell::new(HashMap::new()),
            routes_from: RefCell::new(None),
            catalog: Kept::default(),
            next_entry: Cell::new(0),
        }
    }

    /// Serves one accepted connection. The stream is generic over tokio's `AsyncRead + AsyncWrite`
    /// because `frank-runtime`'s tokio features leave out `net`; the daemon passes its `UnixStream`.
    ///
    /// A call holds one of `permits` from when its request passes validation until this returns.
    /// A refused request takes none, so a listener with every slot taken still answers it at once.
    /// If `permits` is closed before the call gets its slot, the connection is closed unanswered.
    ///
    /// `httpIdleTimeoutMs` bounds the whole request line, and each reply line's write on its own: a
    /// peer that misses either deadline is closed, and a call it stalls is cancelled and gives up
    /// its slot. 0 sets no deadline.
    pub async fn serve<S>(&self, stream: S, machine: String, permits: &Semaphore) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (limit, idle) = {
            let generation = (self.generation)()?;
            let settings = &generation.setup.global_only.settings;
            let relay = settings.get::<RelaySettings>();
            (
                usize::try_from(relay.relay_request_limit).unwrap_or(usize::MAX),
                settings.idle_timeout(),
            )
        };
        let mut raw = Vec::new();
        let mut complete = false;
        let mut too_large = false;
        let mut chunk = [0u8; 8192];
        let read_line = async {
            while !complete && !too_large {
                let read = reader.read(&mut chunk).await?;
                if read == 0 {
                    break;
                }
                for &byte in &chunk[..read] {
                    if byte == b'\n' {
                        complete = true;
                        break;
                    }
                    raw.push(byte);
                    if raw.len() > limit {
                        too_large = true;
                        break;
                    }
                }
            }
            std::io::Result::Ok(())
        };
        let Some(read) = within(idle, read_line).await else {
            // No whole request line in time.
            return Ok(());
        };
        read?;
        if too_large {
            return refuse(
                &mut writer,
                idle,
                FailureCode::Rejected,
                format!("relay request line exceeds relay.requestLimit ({limit} bytes)"),
            )
            .await;
        }
        if !complete {
            // The peer closed before sending a whole request line.
            return Ok(());
        }
        let request: Request = match serde_json::from_slice(&raw) {
            Ok(request) => request,
            Err(error) => {
                return refuse(
                    &mut writer,
                    idle,
                    FailureCode::Rejected,
                    format!("invalid relay request: {error}"),
                )
                .await;
            }
        };
        if request.v != 1 {
            return refuse(
                &mut writer,
                idle,
                FailureCode::Rejected,
                format!("unsupported relay protocol version {}", request.v),
            )
            .await;
        }
        let row = match self.find_row(&request.model) {
            Ok(row) => row,
            Err(error) => {
                return refuse(
                    &mut writer,
                    idle,
                    FailureCode::Rejected,
                    format!("{error:#}"),
                )
                .await;
            }
        };
        if row.relay.is_some() {
            return refuse(
                &mut writer,
                idle,
                FailureCode::Rejected,
                format!(
                    "model '{}' is itself a relayed row; this key holder does not relay it again",
                    row.model.key()
                ),
            )
            .await;
        }
        let Ok(_permit) = permits.acquire().await else {
            return Ok(());
        };
        // Taken after the wait for a slot: a reload during the wait applies to this call.
        let generation = (self.generation)()?;
        let settings = &generation.setup.global_only.settings;
        let idle = settings.idle_timeout();
        let route = match self.route(&generation, &machine, &row) {
            Ok(route) => route,
            Err(error) => {
                return refuse(
                    &mut writer,
                    idle,
                    FailureCode::Rejected,
                    format!("{error:#}"),
                )
                .await;
            }
        };
        let (mut row, mut account, mut level) = {
            let mut route = route.borrow_mut();
            let start = request
                .account
                .clone()
                .or_else(|| session_account(&route, &request.session));
            if let Some(label) = start {
                route.start_on_account(&label);
            }
            route.begin_call();
            route.repick();
            let (row, account) = route.current();
            let row = row.clone();
            let level = clamp_level(request.level, &supported_levels(&row));
            (row, account.cloned(), level)
        };
        let options = stream_options(settings, &request.options);
        let mut calls: Vec<Call> = Vec::new();
        let mut events_sent = false;
        loop {
            let cancel = CancellationToken::new();
            let (tx, mut rx) = mpsc::unbounded_channel::<AssistantMessageEvent>();
            let sent_from = calls.len();
            let result: Result<AssistantMessage> = {
                let mut ledger = Ledger::new(request.attempt, request.purpose, &mut calls);
                let mut emit = |event: AssistantMessageEvent| {
                    let _ = tx.send(event);
                };
                let mut call = pin!(frank_ai::stream::stream(
                    Endpoint {
                        row: &row,
                        account: account.as_ref(),
                    },
                    options,
                    &request.context,
                    level,
                    &cancel,
                    &mut ledger,
                    &mut emit,
                ));
                let mut result = None;
                let mut peer_closed = false;
                let mut sink = [0u8; 128];
                while result.is_none() || !rx.is_empty() {
                    tokio::select! {
                        biased;
                        read = reader.read(&mut sink), if !peer_closed && result.is_none() => {
                            match read {
                                Ok(0) | Err(_) => {
                                    peer_closed = true;
                                    cancel.cancel();
                                }
                                Ok(_) => {}
                            }
                        }
                        event = rx.recv() => {
                            if let Some(event) = event {
                                if write_reply(&mut writer, idle, &Reply::Event { event: &event })
                                    .await
                                    .is_err()
                                {
                                    cancel.cancel();
                                    return Ok(());
                                }
                                events_sent = true;
                            }
                        }
                        reply = &mut call, if result.is_none() => {
                            result = Some(reply);
                        }
                    }
                    if peer_closed && result.is_some() {
                        break;
                    }
                }
                result.unwrap_or_else(|| Err(anyhow::anyhow!("relay call ended without a reply")))
            };
            self.record_calls(
                settings,
                &request.session,
                &self.holder_lane(&machine, &request.lane),
                &machine,
                &calls[sent_from..],
            );
            if cancel.is_cancelled() && result.is_err() {
                // Dropping the stream cancels the call; the peer is gone.
                return Ok(());
            }
            match result {
                Ok(message) => {
                    if !matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
                        route
                            .borrow_mut()
                            .record_usage(&message.usage, &row, account.as_ref());
                    }
                    let reply = Reply::Done {
                        done: Done {
                            message: &message,
                            calls: &calls,
                        },
                    };
                    let _ = write_reply(&mut writer, idle, &reply).await;
                    return Ok(());
                }
                Err(error) => {
                    let provider_failure = error.downcast_ref::<ProviderError>();
                    if let Some(failure) = provider_failure {
                        let retry = {
                            let mut route = route.borrow_mut();
                            let used = account.as_ref().map(|a| a.label.as_str());
                            // Calls share this route, so another may have moved the cursor since
                            // this one was sent; `advance_used` retries only from the failed account.
                            if let Some(label) = used {
                                route.start_on_account(label);
                            }
                            route.advance_used(used, failure, true)
                        };
                        if retry && !events_sent {
                            let (next_row, next_account, next_level) = {
                                let route = route.borrow();
                                let (row, account) = route.current();
                                let row = row.clone();
                                let level = clamp_level(request.level, &supported_levels(&row));
                                (row, account.cloned(), level)
                            };
                            row = next_row;
                            account = next_account;
                            level = next_level;
                            continue;
                        }
                    }
                    let refused = match provider_failure {
                        Some(failure) => Refused {
                            code: failure.code,
                            message: failure.message.clone(),
                            // A rate limit names when the first of the step's accounts is free, not
                            // the wait of the last one tried: the peer waits that long.
                            retry_after_ms: failure
                                .retry_after
                                .map(|wait| {
                                    let soonest = (failure.code == FailureCode::RateLimited)
                                        .then(|| route.borrow().recovers_in(now_ms()))
                                        .flatten();
                                    soonest.map_or(wait, |soonest| wait.min(soonest))
                                })
                                .map(|wait| u64::try_from(wait.as_millis()).unwrap_or(u64::MAX)),
                            no_retry: failure.no_retry,
                        },
                        None => Refused {
                            code: FailureCode::Server,
                            message: format!("{error:#}"),
                            retry_after_ms: None,
                            no_retry: false,
                        },
                    };
                    let _ = write_reply(&mut writer, idle, &Reply::Refused { refused }).await;
                    return Ok(());
                }
            }
        }
    }

    /// `frank_ai::catalog::find` over rows that are parsed again only when an input of
    /// `load_merged` changes: `models.toml`, `relay.toml`, or which providers have their
    /// `credentialEnv` variable set, which decides whether a row without a credential loads. No
    /// setting is an input of this load. The
    /// other inputs are fixed while this server runs: the shipped rows are compiled in, and the
    /// provider rows come from the table the binary installs before it serves. A failed load is
    /// not kept, and `load_merged`'s unread-table warning prints once per load, not once per call.
    fn find_row(&self, id: &str) -> Result<ModelRow> {
        let keyed = providers_with_env_credential()?;
        let rows = match self.catalog.get(&keyed) {
            Some(rows) => rows,
            None => {
                // Stamped before the load, so a write during it is read by the next call.
                let mut watched = Watched::default();
                watched.path(self.agent_dir.join(USER_MODELS_FILE));
                watched.path(self.agent_dir.join(RELAY_ROWS_FILE));
                let rows: Arc<[ModelRow]> = load_merged(&self.agent_dir)?.into();
                self.catalog.keep(keyed, watched, Arc::clone(&rows));
                rows
            }
        };
        find_in_rows(&rows, id)
    }

    /// Writes each call the relayed request made into this holder's metrics index, tagged with the
    /// machine that asked. The session is the peer's conversation digest and the lane the peer's lane
    /// id; `role` is not on the wire, so it stays NULL. Each call takes a fresh entry id, so the copy
    /// rule never drops one as another session's copy. Does nothing when metrics are off.
    fn record_calls(
        &self,
        settings: &Settings,
        session: &str,
        lane: &str,
        machine: &str,
        calls: &[Call],
    ) {
        let metrics = settings.get::<MetricsSettings>();
        if !metrics.enabled || calls.is_empty() {
            return;
        }
        let path = match Location::of(&self.agent_dir, settings).path() {
            Ok(path) => path,
            Err(error) => {
                eprintln!("frank: could not index relayed calls: {error:#}");
                return;
            }
        };
        let sender = frank_archive::index::writer(&path);
        let process = std::process::id();
        let lane = (!lane.is_empty()).then(|| lane.to_owned());
        for call in calls {
            let seq = self.next_entry.get();
            self.next_entry.set(seq + 1);
            let entry = CallEntry {
                id: format!("relay-{process}-{}-{seq}", now_ms()),
                parent_id: None,
                timestamp: now_iso8601(),
                call: call.clone(),
            };
            let _ = sender.send(Job::Call {
                session_id: session.to_owned(),
                lane: lane.clone(),
                role: None,
                machine: Some(machine.to_owned()),
                entry: Box::new(entry),
                slow_index_call_ms: metrics.slow_index_call_ms,
            });
        }
    }

    /// The lane a relayed call is recorded under on this holder: the lane this daemon lists for the
    /// peer's lane when it mirrors one, else the peer's own id. It is read when the call is recorded,
    /// not when the request starts. A call recorded before the placement reply names the mirror (the
    /// spawn ask answers after the peer has started the lane) keeps the peer's id. An empty id stays
    /// empty, so a call no lane made is recorded under none. The lane is a label only: the route and
    /// its usage ledger do not depend on it.
    fn holder_lane(&self, machine: &str, peer_lane: &str) -> String {
        if peer_lane.is_empty() {
            return String::new();
        }
        (self.mirror_lane)(machine, peer_lane).unwrap_or_else(|| peer_lane.to_owned())
    }

    /// The route kept for `(machine, row)`, built on first use and evicted once idle past
    /// `relay.routeIdleSecs`. The route names the row alone: no fallback step. It is shared by every
    /// lane of the machine, so the account's usage ledger is one ledger for the peer. Every kept
    /// route is dropped when `generation` is not the one they were built from, and the next call
    /// builds it from the new one with the same spend; a call already streaming holds its own route,
    /// is not cut, and still counts into that spend.
    fn route(
        &self,
        generation: &Arc<Generation>,
        machine: &str,
        row: &ModelRow,
    ) -> Result<std::rc::Rc<RefCell<Route>>> {
        let settings = &generation.setup.global_only.settings;
        let now = Instant::now();
        let idle = Duration::from_secs(settings.get::<RelaySettings>().relay_route_idle_secs);
        let key = (machine.to_owned(), row.model.key().to_string());
        let mut routes = self.routes.borrow_mut();
        let mut from = self.routes_from.borrow_mut();
        if !from.as_ref().is_some_and(|held| Arc::ptr_eq(held, generation)) {
            for kept in routes.values_mut() {
                kept.route = None;
            }
            *from = Some(Arc::clone(generation));
        }
        routes.retain(|_, kept| now.duration_since(kept.last_used) < idle);
        if let Some(kept) = routes.get_mut(&key)
            && let Some(route) = &kept.route
        {
            kept.last_used = now;
            return Ok(std::rc::Rc::clone(route));
        }
        let auth_dir = accounts::auth_dir(settings.auth_dir.as_deref());
        let loaded = accounts::load(&self.agent_dir, auth_dir)?;
        let cooldown = settings.get::<AccountsSettings>().cooldown_policy();
        let route = accounts::route_for_row(
            row,
            &loaded.file,
            &self.agent_dir,
            None,
            cooldown,
            &settings.disabled_providers,
        )?;
        let spend = routes
            .get(&key)
            .map_or_else(Spend::default, |kept| kept.spend.clone());
        let route = std::rc::Rc::new(RefCell::new(route.with_spend(spend.clone())));
        routes.insert(
            key,
            KeptRoute {
                route: Some(std::rc::Rc::clone(&route)),
                spend,
                last_used: now,
            },
        );
        Ok(route)
    }
}

/// The provider settings one relayed call streams with, read from the call's `settings`; mirrors
/// `runtime::chat`'s `stream_options`, with the request's own `jsonObject`, `fastMode` and, when it
/// names one, `cacheRetention`.
fn stream_options(settings: &Settings, request: &RequestOptions) -> StreamOptions {
    StreamOptions {
        json_object: request.json_object,
        fast_mode: request.fast_mode,
        cache: CacheOptions {
            retention: request.cache_retention.or(settings.cache_retention),
            message_window: settings.cache_message_window,
        },
        idle: settings.idle_timeout(),
        stream_event_max_bytes: settings.http_stream_event_max_bytes,
        thinking: {
            let budgets = settings.get::<SettingsThinkingBudgets>();
            ThinkingBudgets {
                minimal: budgets.minimal,
                low: budgets.low,
                medium: budgets.medium,
                high: budgets.high,
                progress_updates: settings.thinking_progress_updates,
            }
        },
    }
}

/// The account a conversation that names none starts on: one of the current step's enabled
/// accounts by a hash of the session digest, so it is the same after a restart. `None` outside a
/// session or with no enabled account.
fn session_account(route: &Route, session: &str) -> Option<String> {
    if session.is_empty() {
        return None;
    }
    let now = now_ms();
    let enabled = || {
        route.steps[route.hop()]
            .accounts
            .iter()
            .filter(|row| !row.is_disabled_at(now))
    };
    let index = fnv1a_64(session.as_bytes()).checked_rem(enabled().count() as u64)?;
    enabled()
        .nth(usize::try_from(index).ok()?)
        .map(|row| row.label.clone())
}

async fn refuse<W: AsyncWrite + Unpin>(
    writer: &mut W,
    idle: IdleTimeout,
    code: FailureCode,
    message: String,
) -> Result<()> {
    let refused = Refused {
        code,
        message,
        retry_after_ms: None,
        no_retry: true,
    };
    let _ = write_reply(writer, idle, &Reply::Refused { refused }).await;
    Ok(())
}

/// Runs one wait on the peer under `idle`'s budget, counted from now: `None` when it runs out. A
/// disabled budget waits without a deadline.
async fn within<F: Future>(idle: IdleTimeout, wait: F) -> Option<F::Output> {
    match idle.wait().remaining() {
        Some(left) => tokio::time::timeout(left, wait).await.ok(),
        None => Some(wait.await),
    }
}

/// Writes one reply line. Its write deadline starts here, so a long reply that keeps moving is
/// never cut.
async fn write_reply<W: AsyncWrite + Unpin>(
    writer: &mut W,
    idle: IdleTimeout,
    reply: &Reply<'_>,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(reply)?;
    bytes.push(b'\n');
    let write = async {
        writer.write_all(&bytes).await?;
        writer.flush().await
    };
    within(idle, write)
        .await
        .ok_or_else(|| anyhow::anyhow!("relay reply write timed out"))??;
    Ok(())
}

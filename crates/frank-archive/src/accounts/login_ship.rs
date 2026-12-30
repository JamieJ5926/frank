//! One provider login serves every `[machines]` peer. A login's refresh token rotates on every
//! refresh, so a peer that holds an older copy is refused, and a placed lane that starts there fails.
//! The machine that refreshes ships the new store file to each peer, and a refused refresh reads the
//! store once before it fails, so a shipped login is used at once. A login a machine received is never
//! refreshed or shipped on by it, so an expired one asks each `[machines]` row to ship (`ship_logins`)
//! instead: the machine that refreshed the login ships it.
//!
//! Source: none (new code)
//!
//! A peer whose forward drops mid-ship gets one retry on a fresh connection, sent only once the
//! replacement forward accepts connections again: the first attempt's failure is usually the dead
//! forward, not the peer, and `put_login` is idempotent (a re-ship stores the same login), so a
//! retry cannot double-apply. A refusal is never retried: the peer answered, and shipping the same
//! payload again gets the same answer.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use frank_ai::oauth::login::checked_label;
use frank_ai::oauth::refresh;
use frank_ai::oauth::store::{self, StoredLogin};
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::put_login::PutLogin;
use frank_rpc::forward::{ForwardPolicy, local_socket};
use frank_rpc::lane_client::{CallError, Connector, call_until, call_within, call_within_if};
use frank_rpc::protocol::{SHIP_LOGINS, ServerMsg};

use frank_settings::remote::Machine;

/// The providers whose logins are shared. Each has a refresh path in `frank_ai::oauth::refresh`.
const PROVIDERS: [&str; 3] = ["anthropic", "xai", "chatgpt"];

/// Sets the sink for each login this process refreshes: a `put_login` to every `[machines]` row,
/// over the forward the daemon keeps to it. A machine that does not answer is named on stderr, and
/// the login reaches it at the next refresh or placed spawn; a dropped connection is retried once
/// at once ([`put_login_with_retry`]) before that report. Every process that loads settings sets
/// it, so a refresh by a lane's child process ships too.
pub fn configure(
    machines: Vec<Machine>,
    daemon_dir: &Path,
    timeout: Duration,
    max_reply_bytes: usize,
) {
    // A machine with a relay socket gets its models from the placer's relay rows, never a login.
    let machines: Vec<Machine> = machines
        .into_iter()
        .filter(|machine| machine.relay_socket.is_none())
        .collect();
    let daemon_dir = daemon_dir.to_path_buf();
    let pull_dir = daemon_dir.clone();
    let pull_machines = machines.clone();
    refresh::configure_ship(Arc::new(move |login: &StoredLogin| {
        let json = match store::encode(login) {
            Ok(json) => json,
            Err(error) => {
                eprintln!(
                    "frank: login {}-{} not shipped: {error:#}",
                    login.provider, login.label
                );
                return;
            }
        };
        each_peer(&machines, &daemon_dir, |machine, connector| {
            let op = Op::PutLogin(PutLogin { json: json.clone() });
            if let Err(error) = put_login_with_retry(&connector, op, timeout, max_reply_bytes) {
                eprintln!(
                    "frank: login {}-{} not shipped to {}: {error}",
                    login.provider, login.label, machine.name
                );
            }
        });
    }));
    refresh::configure_pull(Arc::new(move |_path: &Path| {
        each_peer(&pull_machines, &pull_dir, |machine, connector| {
            if let Err(error) = call_within_if(
                &connector,
                Op::ShipLogins,
                timeout,
                max_reply_bytes,
                SHIP_LOGINS,
            ) {
                eprintln!("frank: logins not pulled from {}: {error}", machine.name);
            }
        });
    }));
}

/// Ships one login to one peer, retrying once on a fresh connection when the first attempt's
/// link died (`Transport`/`NoAnswer`): a refusal means the peer answered and rejected the payload,
/// so it is returned at once. A dropped connection usually means the forward that carries the
/// peer's socket is restarting, and its supervisor sleeps its initial backoff before it even
/// starts the replacement ssh, which then needs time to bind the socket. Sending the one retry
/// after a fixed sleep would dial before that socket exists and waste the retry on the very
/// failure that caused it, so when the socket is not accepting the retry waits for it — but only
/// for the supervisor's own restart scale (its first two backoff delays), never for the whole
/// call budget: a peer that is simply down must fail the ship fast, not stall every refresh and
/// placed spawn behind it for `lanes.callTimeoutSecs`. The waiting runs on this thread, which is
/// the per-peer thread `each_peer` spawned.
fn put_login_with_retry(
    connector: &Connector,
    op: Op,
    timeout: Duration,
    max_reply_bytes: usize,
) -> Result<ServerMsg, CallError> {
    let first = call_within(connector, op.clone(), timeout, max_reply_bytes);
    let Err(error) = &first else { return first };
    if matches!(error, CallError::Refused { .. }) {
        return first;
    }
    let policy = ForwardPolicy::default();
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return first;
    };
    // Only a forward that is not accepting right now is worth waiting on, and only for the
    // supervisor's restart scale. A peer whose socket accepts (a hung daemon behind a live
    // forward, say) gets its retry at once, exactly as a plain re-dial would: polling a socket
    // that already accepts would only stall the ship without changing what the retry meets. A
    // socket that stays absent past two backoff delays is a peer that is down, not one mid-
    // restart, so the first error stands and the ship fails fast.
    let restart_window = policy.delay(1) + policy.delay(2);
    let wait_until = deadline.min(Instant::now() + restart_window);
    if UnixStream::connect(connector.socket()).is_err()
        && !wait_for_socket(connector.socket(), wait_until, policy.up_poll)
    {
        return first;
    }
    call_until(connector, op, deadline, timeout, max_reply_bytes)
}

/// Whether `socket` accepted a connection before `deadline`, polling every `poll`. A probe that
/// connects and drops carries no `Op`, so it costs the peer's daemon nothing but a handshake the
/// forward already accepts from any local process; a socket that never comes back spends no retry.
fn wait_for_socket(socket: &Path, deadline: Instant, poll: Duration) -> bool {
    loop {
        if UnixStream::connect(socket).is_ok() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(poll.min(deadline - now));
    }
}

/// Runs `send` for each `[machines]` row on its own thread and returns when every row has answered or
/// timed out, so a row that does not answer delays no other row of this send.
fn each_peer(machines: &[Machine], daemon_dir: &Path, send: impl Fn(&Machine, Connector) + Sync) {
    std::thread::scope(|scope| {
        for machine in machines {
            let connector = Connector::Peer {
                name: machine.name.clone(),
                socket: local_socket(daemon_dir, &machine.name),
            };
            let send = &send;
            scope.spawn(move || send(machine, connector));
        }
    });
}

/// Stores a login a peer shipped, as `store::encode` wrote it, marked received: this machine never
/// refreshes it. A login whose access token expires before the stored one's is an older grant, so a
/// late ship never replaces a newer login. The JSON is never quoted in an error, because it holds
/// tokens.
pub fn receive(agent_dir: &Path, json: &str) -> Result<()> {
    let mut login = store::decode(json)?;
    if !PROVIDERS.contains(&login.provider.as_str()) {
        bail!("logins for provider {:?} are not shared", login.provider);
    }
    checked_label(&login.label)?;
    let path = store::path(agent_dir, &login.provider, &login.label);
    if let Ok(stored) = store::read(&path) {
        if stored.expires_at_ms > login.expires_at_ms {
            return Ok(());
        }
        // ChatGPT carries no email or uuid, and two machines can each hold a different account
        // under the same derived label. A shipped login replaces an occupied slot only when
        // both sides carry the same known account id; otherwise the local credential stays.
        if login.provider == "chatgpt"
            && (stored.account_id.is_none()
                || login.account_id.is_none()
                || stored.account_id != login.account_id)
        {
            bail!(
                "the shipped chatgpt login for '{}' does not match the stored login's account, so it was not stored; sign in with --label on each machine for separate accounts",
                login.label
            );
        }
    }
    login.received = true;
    store::write(&path, &login)
}

/// Before a placed lane starts on a peer, makes each shared login in `agent_dir` current and ships
/// it to the peers, so the peer's lane runs on the newest login. A login that cannot be refreshed is
/// named on stderr and skipped; the request that needs it reports the same failure. A received login
/// is skipped, not refreshed: the machine that refreshed it ships it.
pub async fn ship_stored(agent_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(store::dir(agent_dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_shared_file(&name) {
            continue;
        }
        if store::read(&entry.path()).is_ok_and(|login| login.received) {
            continue;
        }
        match refresh::fresh_login(&entry.path()).await {
            // A put_login may land between the read above and the refresh, so the login returned
            // can be received by now. A received login is never shipped onward.
            Ok(login) if !login.received => refresh::ship_login(login).await,
            Ok(_) => {}
            Err(error) => eprintln!("frank: login {name} not shipped: {error:#}"),
        }
    }
}

/// Whether a file name in the store directory is a shared provider login (`<provider>-<label>.json`).
fn is_shared_file(name: &str) -> bool {
    name.ends_with(".json")
        && PROVIDERS.iter().any(|provider| {
            name.strip_prefix(provider)
                .is_some_and(|rest| rest.starts_with('-'))
        })
}


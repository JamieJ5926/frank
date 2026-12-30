// Source: none (new code)
//! `frank chan`: the channel accounts the settings name, and the checks on them. No daemon.
use std::process::ExitCode;

use anyhow::{Result, anyhow};
use frank_chan_store::Store;
use frank_chan_types::DmPolicy;
use frank_runtime::runtime::setup::Setup;
use frank_settings::chan::ChanSettings;

use crate::chan_args::{ChanArgs, ChanCmd, PairingCmd};

pub(crate) async fn run(args: &ChanArgs, trust_override: Option<bool>) -> ExitCode {
    match &args.cmd {
        ChanCmd::Doctor => match doctor(trust_override) {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::FAILURE,
            Err(error) => {
                eprintln!("frank: {error:#}");
                ExitCode::FAILURE
            }
        },
        ChanCmd::Pairing { cmd } => match pairing(cmd, trust_override) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("frank: {error:#}");
                ExitCode::FAILURE
            }
        },
    }
}

/// `frank chan pairing list` prints the live requests of every account. `approve` moves the sender
/// of a live request onto that account's approved list and drops the request. Both read the same
/// store the daemon's router writes, under `chan.dir`.
fn pairing(cmd: &PairingCmd, trust_override: Option<bool>) -> Result<()> {
    // Before `Setup::load`: loading the setup opens the hub, which creates a directory
    // under the agent dir, so the refusal must come first.
    if matches!(cmd, PairingCmd::Approve { .. }) {
        let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?;
        frank_config::app::refuse_lane_live_write(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV, &app)?;
    }
    let setup = Setup::load(trust_override)?;
    let chan = setup.loaded.settings.get::<ChanSettings>();
    let store = Store::new(std::path::absolute(setup.agent_dir.join(&chan.dir))?)?;
    // frank-cli may not depend on frank-types (AGENTS.md layer table), so it reads the same epoch clock std-only.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64;
    match cmd {
        PairingCmd::List => {
            for (id, row) in &chan.accounts {
                let account = row.clone().into_account(id)?;
                for request in store.load_pairing(&account.channel, &account.id)? {
                    if request.is_live(now) {
                        println!("{id}  {}  sender {}", request.code, request.sender.id);
                    }
                }
            }
        }
        PairingCmd::Approve { account, code } => {
            let row = chan
                .accounts
                .get(account)
                .ok_or_else(|| anyhow!("no channel account named {account}"))?;
            let account = row.clone().into_account(account)?;
            let sender_id = store
                .approve_pairing(&account.channel, &account.id, code, now)?
                .ok_or_else(|| anyhow!("no live pairing request with code {code}"))?;
            println!("approved {} on {}", sender_id, account.id.as_str());
        }
    }
    Ok(())
}

/// Prints one line per account, in id order. Returns true when every account is valid and its
/// credential command exits 0. The credential's stdout and argv are never printed.
fn doctor(trust_override: Option<bool>) -> Result<bool> {
    let setup = Setup::load(trust_override)?;
    let chan = setup.loaded.settings.get::<ChanSettings>();
    if chan.accounts.is_empty() {
        println!("no channel accounts configured (chan.accounts is empty)");
        return Ok(true);
    }
    let mut all_ok = true;
    for (id, row) in &chan.accounts {
        // Settings load already refused any row that does not build, so every row here is valid.
        let account = row.clone().into_account(id)?;
        let channel = account.channel.as_str();
        let dm = dm_policy_name(account.dm_policy);
        match frank_chan_store::check_credential(row) {
            Ok(()) => println!("{id}  channel={channel}  dmPolicy={dm}  credential ok"),
            Err(error) => {
                println!("{id}  channel={channel}  dmPolicy={dm}  credential failed: {error:#}");
                all_ok = false;
            }
        }
    }
    Ok(all_ok)
}

/// The `dmPolicy` value as the settings file spells it.
fn dm_policy_name(policy: DmPolicy) -> &'static str {
    match policy {
        DmPolicy::Pairing => "pairing",
        DmPolicy::Allowlist => "allowlist",
        DmPolicy::Open => "open",
        DmPolicy::Disabled => "disabled",
    }
}

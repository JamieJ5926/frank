//! The router's policy decision. Pure: the caller mints a pairing code when it gets `Pair`.

use crate::pairing::{PAIRING_MAX_PENDING, PairingRequest};
use crate::{Account, AllowStore, ChatKind, DmPolicy, GroupPolicy, InboundMessage};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Disabled,
    NotAllowed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Run,
    Pair,
    Ignore,
    Refuse(Reason),
}

pub fn decide(
    acct: &Account,
    msg: &InboundMessage,
    allow: &AllowStore,
    pending: &[PairingRequest],
    now_ms: u64,
) -> Decision {
    let sender = &msg.sender.id;
    let on_list = acct.allow_from.iter().any(|a| a == "*" || a == sender);
    let allowed = on_list || allow.approved.contains(sender);
    match msg.kind {
        ChatKind::Direct => match acct.dm_policy {
            DmPolicy::Disabled => Decision::Refuse(Reason::Disabled),
            DmPolicy::Open => Decision::Run,
            DmPolicy::Allowlist if allowed => Decision::Run,
            DmPolicy::Allowlist => Decision::Refuse(Reason::NotAllowed),
            DmPolicy::Pairing if allowed => Decision::Run,
            DmPolicy::Pairing => {
                // A live request from this sender gets its own code again; only a new sender
                // waits behind a full queue.
                let live: Vec<&PairingRequest> =
                    pending.iter().filter(|p| p.is_live(now_ms)).collect();
                if live.len() >= PAIRING_MAX_PENDING
                    && !live.iter().any(|p| &p.sender.id == sender)
                {
                    Decision::Ignore
                } else {
                    Decision::Pair
                }
            }
        },
        ChatKind::Group | ChatKind::Channel => match acct.group_policy {
            GroupPolicy::Disabled => Decision::Refuse(Reason::Disabled),
            GroupPolicy::Allowlist if !on_list => Decision::Refuse(Reason::NotAllowed),
            GroupPolicy::Open | GroupPolicy::Allowlist
                if acct.require_mention && !msg.mentioned =>
            {
                Decision::Ignore
            }
            GroupPolicy::Open | GroupPolicy::Allowlist => Decision::Run,
        },
    }
}


//! Queueing text on a session's running or queued turn, delivering a message to a session, and
//! resolving which session a `Steer` or `Cancel` addresses.
//!
//! The named session wins; without a name the connection's bound one is used, so `frank daemon
//! cancel` after an attach needs no id. A steer on a session with no turn is refused rather than
//! queued: nothing would drain that text, so a steer after the turn ended would be lost instead
//! of reaching the model. A turn still waiting for a running slot takes a steer too: its chat is
//! already in place, and the loop drains the steer before the turn's first model request.
//!
//! Source: old Frank `crates/frank_daemon/src/steer.rs` at b134a9536. Reshaped: the text goes to
//! `Chat::steer`, which the running turn drains at its next round boundary, and the reply is an
//! acknowledgement rather than the contract crate's `Status` row. A steer that carried a client id
//! is remembered on the entry until the turn drains it as a user message, which is when the
//! daemon echoes the id back.
//!
//! A steer that arrives while a compaction holds the chat is held on the session, unless the
//! chat's command rule would judge its first word; a held steer is checked against the same caps a
//! normal steer meets. When the compaction ends, the held texts go out as the next turn's prompt.
//! They stay held until that turn has sent its message, so a turn that is refused or fails before
//! it lands leaves them for the next compaction end.

use std::rc::Rc;

use frank_runtime::runtime::SteerCaps;
use frank_runtime::templates::judged_command_name;

use crate::registry::{Registry, Resolved, SessionEntry};

/// The session a `Steer` or `Cancel` addresses.
pub fn addressed(
    registry: &Registry,
    named: Option<&str>,
    bound: Option<&str>,
) -> anyhow::Result<Rc<SessionEntry>> {
    let Some(name) = named.or(bound) else {
        anyhow::bail!("no session is named and none is open on this connection");
    };
    match registry.resolve(name) {
        Some(Resolved::Session(entry)) => Ok(entry),
        Some(Resolved::Root(_)) => anyhow::bail!("root `{name}` has no session yet"),
        Some(Resolved::SharedTitle(shared)) => anyhow::bail!("{shared}"),
        None => anyhow::bail!("no session named {name}"),
    }
}

/// Queue `text` on the addressed session's running turn. During a compaction the text is held for
/// the compaction's end instead, when the chat's command rule would not judge it and the held steers
/// stay within the caps.
pub fn steer(
    registry: &Registry,
    named: Option<&str>,
    bound: Option<&str>,
    text: &str,
    client_id: Option<&str>,
    force: bool,
) -> anyhow::Result<()> {
    let entry = addressed(registry, named, bound)?;
    // A compaction holds the chat, so the chat cannot check the text now. A command line is refused
    // here rather than held: at the compaction's end the chat would refuse it as unknown, and no
    // client would hear of it (an earlier issue).
    if entry.compacting() {
        if judged_command_name(text).is_some() {
            anyhow::bail!("a compaction holds the chat; send {text} after it ends");
        }
        let (count, bytes) = entry.held_steers_stats();
        registry
            .steer_caps()
            .admit_into(count, bytes, 0, SteerCaps::text_bytes(text), 0)
            .map_err(|refused| anyhow::anyhow!(refused))?;
        entry.hold_steer(text);
        // An inbox answer held for the compaction's end remembers its ask now, while the question is
        // still open; `deliver_held` reopens the ask once the chat is back.
        hold_answer(&entry, text);
        return Ok(());
    }
    if entry.chat_out() {
        anyhow::bail!("session is busy: a command holds its chat");
    }
    let Some(chat) = entry.chat().filter(|_| entry.running() || entry.queued()) else {
        anyhow::bail!("no turn is running");
    };
    if let Some(line) = chat.unknown_command(text) {
        anyhow::bail!("{line}");
    }
    // A typed message to a registered root chat carries the open questions of its project as a
    // hidden note ahead of it. A daemon notice carries none.
    if !crate::inbox::daemon_notice(text)
        && registry.is_registered_root(&entry)
        && let Some(note) = crate::inbox::open_questions_note(registry, &entry)
    {
        chat.queue_typed_note(note);
    }
    // The chat takes the text first: its refusal (SteerRefused) is the client's error, and only an
    // accepted steer records its client id.
    let queued = match chat.steer_images(text, Vec::new(), force) {
        Ok(queued) => queued,
        Err(refused) => {
            chat.clear_typed_notes();
            return Err(anyhow::anyhow!(refused));
        }
    };
    record_answer_ask(registry, &entry, text, false);
    entry.queue_steer(client_id, text, chat.queued_steer_count());
    entry.announce_queue(None);
    registry.persist_queue(&entry);
    // A typed message sent while an ask round ran goes first: the round is cut and the turn
    // answers the queued message before it ends, before the round resumes. A typed message other
    // than an inbox answer is noted as unlanded, recorded as an ask once the model sees it. A
    // shell's `frank msg` notice is not the user's typed word and keeps steering as before.
    if answer_call(text).is_none() && !text.starts_with("<system-notice>") {
        entry.note_unlanded(&queued);
        registry.defer_for_typed(&entry);
    }
    Ok(())
}

/// Send the steers held while a compaction ran, joined with newlines, as the next turn's prompt.
/// This is the delivery that runs when a compaction ends. The texts stay held until the turn has
/// sent its message, so a refused prompt leaves them for the next compaction end, and a log line
/// says why.
pub fn deliver_held(registry: &Rc<Registry>, entry: &Rc<SessionEntry>) {
    if entry.held_steers_empty() {
        return;
    }
    if let Some(refused) = registry.admission().would_refuse() {
        let _ = crate::log::write_line(&format!(
            "held steers for session {} kept: {refused}",
            entry.id()
        ));
        return;
    }
    let text = entry.held_steers_text();
    let (count, _) = entry.held_steers_stats();
    match registry.prompt_held(entry, text, count) {
        Ok(()) => {
            // Inbox answers held across the compaction reopen their asks now that the chat is back:
            // the held turn that just started settles each ask when it ends.
            for (ask_id, answer) in entry.take_held_answers() {
                registry.answer_ask(entry, &ask_id, &answer, true);
            }
            let _ = crate::log::write_line(&format!(
                "held steers for session {} queued as the next turn ({count} held)",
                entry.id()
            ));
        }
        Err(refusal) => {
            let _ = crate::log::write_line(&format!(
                "held steers for session {} kept for the next compaction end: {refusal}",
                entry.id()
            ));
        }
    }
}

/// The call id and body of an `Answer to question <ask>.<round>: ...` message, when `text` is one.
fn answer_call(text: &str) -> Option<(&str, &str)> {
    text.strip_prefix("Answer to question ")
        .and_then(|rest| rest.split_once(": "))
}

/// Whether the inbox item keyed for `call_id` in the chat `entry` is still open (unanswered).
fn question_open(entry: &SessionEntry, call_id: &str) -> bool {
    let key = format!("ask:{}:{call_id}", entry.id());
    frank_lanes::inbox::shared()
        .list(false)
        .iter()
        .any(|item| item.key.as_deref() == Some(key.as_str()))
}

/// The ask id the folded question `call_id` (`{ask_id}.{round}`) belongs to.
fn ask_of(call_id: &str) -> &str {
    call_id.rsplit_once('.').map_or(call_id, |(ask_id, _)| ask_id)
}

/// Records the inbox answer `text` for the compaction's end: the inbox settles the item before the
/// held text goes out, so the ask is remembered now while its question is still open.
fn hold_answer(entry: &Rc<SessionEntry>, text: &str) {
    let Some((call_id, body)) = answer_call(text) else {
        return;
    };
    if !question_open(entry, call_id) {
        return;
    }
    let answer = body
        .strip_prefix("User provided custom input: ")
        .unwrap_or(body);
    entry.hold_answer(ask_of(call_id), answer);
}

/// Reopens the waiting ask whose inbox question `text` answers, when that question is still open
/// in the user's inbox. Only `Answer to question <ask>.<round>: ...` from an open item is the
/// answer: a defaulted or dismissed question delivers a similar message, and an `Answer to your
/// inbox item` notice is no answer either. Anything else leaves the ask list unchanged; no new ask
/// is added. `own_turn` says the answer starts a turn of its own (or is held for the next turn),
/// which settles the ask; a steer into a running turn leaves it open for a round.
fn record_answer_ask(registry: &Registry, entry: &Rc<SessionEntry>, text: &str, own_turn: bool) {
    let Some((call_id, body)) = answer_call(text) else {
        return;
    };
    if !question_open(entry, call_id) {
        return;
    }
    let answer = body
        .strip_prefix("User provided custom input: ")
        .unwrap_or(body);
    registry.answer_ask(entry, ask_of(call_id), answer, own_turn);
}

/// Hand `text` to the session as a message addressed to it. A session with a turn running or
/// queued takes it as a steer. An idle one is loaded if it is not, and `text` is the prompt of a
/// new turn, which runs with nobody attached and writes to the session's file. A session whose
/// chat a command holds, or that no running slot or queue place is free for, is refused here,
/// because a refusal after the turn started would reach no client.
pub async fn deliver(
    registry: &Rc<Registry>,
    entry: &Rc<SessionEntry>,
    text: &str,
    force: bool,
) -> Result<(), String> {
    if entry.running() || entry.queued() {
        return steer(registry, Some(entry.id()), None, text, None, force)
            .map_err(|error| format!("{error:#}"));
    }
    // An explicit compaction holds the chat until it ends: the message is held for that end, as a
    // steer during a compaction is, and goes out as the next turn's prompt.
    if entry.compacting() {
        if judged_command_name(text).is_some() {
            return Err(format!("a compaction holds the chat; send {text} after it ends"));
        }
        let (count, bytes) = entry.held_steers_stats();
        registry
            .steer_caps()
            .admit_into(count, bytes, 0, SteerCaps::text_bytes(text), 0)
            .map_err(|refused| refused.to_string())?;
        entry.hold_steer(text);
        hold_answer(entry, text);
        return Ok(());
    }
    entry.yield_idle_compaction().await;
    if entry.chat_out() {
        return Err("the session is busy: a command holds its chat".to_owned());
    }
    if let Some(refused) = registry.admission().would_refuse() {
        return Err(refused.to_string());
    }
    // A message to a session whose file a loaded session writes goes to that session, as an open of it does.
    let entry = &registry.joined_writer(Rc::clone(entry));
    registry
        .adopt(entry, None, None, None, None, false, &[])
        .await
        .map_err(|error| format!("{error:#}"))?;
    // An idle chat's staged profile switch (such as a project profile applied on adopt) must
    // land before the message's turn builds its prompt, not after the turn has already run.
    let owed = entry.chat().is_some_and(|chat| chat.reload_pending());
    crate::server::apply_reload(entry, owed).await;
    let sent = registry.prompt(
        entry,
        text.to_owned(),
        Vec::new(),
        None,
        frank_types::hook::PromptSource::Interactive,
        false,
    );
    if sent.is_ok() {
        record_answer_ask(registry, entry, text, true);
    }
    sent
}

//! Ending the daemon's work: a drain, which lets the work it admitted finish, and a handover, which
//! leaves the lanes to the daemon that starts next.
//!
//! A drain is a stop's ending, and it is bounded: `daemon.drainSecs` is the whole budget. A stop
//! cancels every lane as it begins and waits only for the running turns; a turn still running when
//! the budget runs out is cancelled too, so a hung provider delays the stop by seconds rather than
//! forever. A session's descriptor and transcript are untouched either
//! way, so a restarted daemon finds the same sessions, and a lane's row stays in `lanes.tsv` for a
//! revive.
//!
//! A handover is a restart's ending, and it waits for nothing. A lane is a model API loop, so a
//! daemon that waited for one would hold a restart for as long as the lane ran, and a daemon that
//! cancelled one would end work the operator asked to keep. A handover refuses new turns and lanes,
//! stops at once, and lists every running lane for the daemon that starts next, which resumes each
//! listed lane in place. A turn running on a chat session is cut by that
//! exit, so the handover marks the session's descriptor and the next daemon's `resume_cut_turns`
//! continues the turn with no client attached. A chat that owes a wake (results from children it
//! spawned, or a background job still running) is marked the same way, and the next daemon's
//! `resume_owed_children` re-adopts its job journal, re-follows its children and wakes the chat.
//!
//! Source: old Frank `crates/frank_daemon/src/registry/shutdown.rs` at b134a9536. Reshaped: no
//! orchestration is settled, because a turn here is one `Chat` on the daemon's own thread, and a
//! lane is cancelled through its own token rather than torn down through a landing actor. The
//! handover has no counterpart there, because a restart drained its lanes.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use frank_config::text::CommonText;
use frank_session::session::{SessionEntry as TranscriptEntry, SessionManager};
use frank_types::{
    AssistantContent, CustomMessage, JsonObject, Message, StopReason, TextContent, ToolCall,
    ToolResultMessage, UserContent, UserMessageContent, now_ms,
};
use tokio_util::sync::CancellationToken;

use super::run::Input;
use super::{Registry, SessionEntry, Settled, stop_observe};

pub(super) async fn shutdown(
    registry: &Registry,
    cap: Duration,
    grace: Duration,
    abort_grace: Duration,
) -> Settled {
    registry.begin_stop();
    // A command row's running process group is killed here because the 1 s tick does not run once the exit starts.
    registry.lanes().schedules().kill_commands();
    // A stop waits on its running turns, so none stays parked by a reload's drain. Not in
    // `begin_stop`: a reload's own handover calls that, and its parked turns must stay parked.
    registry.release_request_holds();
    registry.lanes().stop_stale_batches_now();
    // No lane may be left SIGSTOPped: resume every throttled lane group before the exit.
    registry.lanes().release_all_throttles();
    // A lane is cancelled as the stop begins, not waited for: it can sit in a provider call
    // indefinitely; its row stays in `lanes.tsv` for a revive. Only running turns are owed.
    registry
        .lanes()
        .cancel_in_flight(crate::orch::CANCELLED_BY_DRAIN);
    // A turn parked on an approval card that no interactive client is attached to can never get its
    // verdict: cancel it now, so its ticket is released as cancelled, never approved, and the stop does not
    // sit out the drain budget on it. A card an attached client can still answer keeps the drain's wait.
    for entry in registry.entries() {
        let parked = entry
            .chat()
            .is_some_and(|chat| frank_extensions::hooks::approvals_waiting(&chat.approval_session()) > 0);
        if parked && entry.attached_interactive() == 0 && let Some(token) = entry.cancel_token() {
            token.cancel();
        }
    }
    let outcome = stop_observe::watch_turns(registry, cap).await;
    if outcome != Settled::Settled {
        for entry in registry.entries() {
            if let Some(token) = entry.cancel_token() {
                token.cancel();
            }
        }
        registry.join(grace, abort_grace).await;
    }
    // A restart that fell back to SIGTERM is this drain. It never cancelled a plain background
    // job, so the job is not owed to the drain. Mark it the way a handover does, and release the
    // group from the registry, before the process drops `Jobs` (that drop kills every group it
    // still holds). The caller then exits without running destructors when any job was released.
    // End session services first: that exit skips `Jobs::drop`, which is what kills them.
    for entry in registry.entries() {
        if let Some(chat) = entry.chat() {
            let _ = chat.jobs().end_session_services().await;
        }
    }
    let released = mark_unowed_jobs(registry);
    registry.set_drain_released_jobs(released);
    frank_tools::jobs::flush_journals();
    outcome
}

/// Record every loaded chat that still owes a wake, and take those jobs out of the registry so
/// `Jobs::drop` does not kill them. Returns whether any job was released. A session service is
/// not one of those jobs: the drain ends it before it returns.
pub(crate) fn mark_unowed_jobs(registry: &Registry) -> bool {
    let mut released = false;
    for entry in registry.entries() {
        let Some(chat) = entry.chat() else {
            continue;
        };
        if !chat.wake_owed() {
            continue;
        }
        released = true;
        entry.mark_children_owed(true);
        chat.jobs().release_unowed();
        registry.persist(&entry);
    }
    released
}

/// A settled drain that marked a wake must leave by `process::exit`, not by dropping the runtime.
/// Dropping runs `Jobs::drop` and each supervisor's `GroupGuard`, and both kill the group.
pub(crate) fn exit_without_dropping_jobs(children_owed: bool) -> bool {
    children_owed
}

/// The cut-turn mark after a resume attempt. A failed adopt leaves it set, so the next start
/// tries again. Clearing it first is what made a failed adopt lose the turn.
pub fn cut_mark_after_adopt(was_cut: bool, adopted: bool) -> bool {
    if adopted { false } else { was_cut }
}

/// The harness notice a resumed turn is asked with. A custom message, so the chat screen, the history
/// and the asks table never read it as something the user typed.
const RESUMED_NOTICE_TYPE: &str = "resumed";

/// Whether the transcript's last message is a reply that already answered: one that stopped, hit the
/// length limit or was refused, or one that asks for no tool. A reply that asks for tools, or a tool
/// result the model has not answered, is cut mid-turn, so the turn resumes.
fn turn_finished(history: &[Message]) -> bool {
    match history.last() {
        Some(Message::Assistant(reply)) => {
            // A paused reply has no tool call yet, but its automatic continuation is still owed.
            !matches!(reply.stop_reason, StopReason::Pause)
                && (matches!(reply.stop_reason, StopReason::Stop | StopReason::Length | StopReason::Refusal)
                    || !reply.content.iter().any(|block| matches!(block, AssistantContent::ToolCall(_))))
        }
        _ => false,
    }
}

/// Whether the transcript owes a reply: the newest message entry is the user's ask with a model
/// request recorded after it, a tool result the model has not answered, or an assistant reply still
/// pending or asking for tools. A reply that stopped, hit the length limit, was refused, errored or
/// was aborted ended its turn, so a cancel is never resumed. A user row with no request after it is a
/// branch fork nobody asked to run, not a turn.
fn turn_owed(path: &Path) -> bool {
    match tail_owed(path) {
        Some(owed) => owed,
        // The newest message lies further back than the window: read the session's branch whole, the
        // way the store reads it. Rare, and the only case that pays the full parse, and it decides
        // from the same entries so a fork stays a fork here too.
        None => match SessionManager::open_read_only(path) {
            Ok(manager) => match manager.entries_of_kinds(true, |_| true) {
                Ok(entries) => owes_reply(entries.iter().rev().map(|entry| &**entry)),
                Err(_) => false,
            },
            Err(_) => false,
        },
    }
}

/// Whether an entry stream, newest first, ends in a turn that owes a reply. Both readers feed this,
/// so the 16 KiB window and the whole-file fallback decide alike.
fn owes_reply<'a>(entries: impl Iterator<Item = &'a TranscriptEntry>) -> bool {
    let mut began = false;
    for entry in entries {
        match entry {
            TranscriptEntry::Message(message) => return continues_turn(&message.message, began),
            // Only a model request records that a turn began. A session load writes its model and
            // prompt after the leaf, so any entry would make a fork opened once look asked.
            TranscriptEntry::RequestEnvelope(_) | TranscriptEntry::Call(_) => began = true,
            _ => {}
        }
    }
    false
}

/// The answer `turn_owed` gets from the transcript's tail, or `None` when the window holds no message
/// entry of the active branch. A live agent dir holds thousands of transcripts and the start reads one of these for each,
/// so this seeks to the end rather than parsing a file whole.
fn tail_owed(path: &Path) -> Option<bool> {
    const TAIL_BYTES: u64 = 16 * 1024;
    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let from = len.saturating_sub(TAIL_BYTES);
    let mut reader = std::io::BufReader::new(file);
    reader.seek(SeekFrom::Start(from)).ok()?;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.lines().collect();
    // A window that starts mid-line holds a fragment, which is not an entry. A file shorter than
    // the window starts at its first line.
    if from > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    // The leaf is the last entry, so the branch is that entry and its parents. A rewind or a tree move
    // leaves newer messages of another branch in the window, and those owe nothing.
    let mut entries: Vec<TranscriptEntry> = Vec::new();
    for entry in lines.iter().rev().filter_map(|line| frank_session::session::store::parse_entry_line(line)) {
        if entries.last().is_none_or(|child| child.parent_id() == Some(entry.id())) {
            entries.push(entry);
        }
    }
    // A window of entries holding no message says nothing about the turn, so the caller reads the
    // file whole.
    if !entries
        .iter()
        .any(|entry| matches!(entry, TranscriptEntry::Message(_)))
    {
        return None;
    }
    Some(owes_reply(entries.iter()))
}

/// Whether a turn continues from `message`. `began` says a model request was recorded after it, so the
/// turn that reads it had begun: a user row with nothing after it is a branch fork.
/// A job-completion notice is a `custom` message and a wake turn's prompt, so it continues a turn the same way.
fn continues_turn(message: &Message, began: bool) -> bool {
    match message {
        Message::User(_) | Message::Custom(_) => began,
        Message::ToolResult(_) => true,
        Message::Assistant(reply) => {
            matches!(
                reply.stop_reason,
                StopReason::Pending | StopReason::Pause | StopReason::ToolUse
            )
        }
        _ => false,
    }
}

/// What a handover leaves for the daemon that starts next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handed {
    /// Turns still running or queued at the handover. The exit cuts them, each session's
    /// descriptor is marked, and the next daemon's `resume_cut_turns` continues them.
    pub turns: usize,
    /// Lanes still running, every one of them left `Running` in `lanes.tsv`.
    pub lanes: usize,
}

/// Refuse new turns and lanes, and leave the running lanes to the next daemon. Nothing is waited
/// for and nothing is cancelled. The next daemon resumes each lane the handover listed, in place
/// (`LaneRuntime::resume_or_settle_after_restart`).
pub(super) fn hand_over(registry: &Registry) -> Handed {
    registry.begin_stop();
    // A command row's running process group is killed here because the 1 s tick does not run once the exit starts.
    registry.lanes().schedules().kill_commands();
    registry.lanes().stop_stale_batches_now();
    // The list is on disk by now: every handover writes it before it gets here.
    registry.lanes().stamp_handover();
    // Handover leaves lanes running for the next daemon, which has no record of a stop, so any
    // stopped group must be resumed before this process exits.
    registry.lanes().release_all_throttles();
    let mut turns = 0;
    for entry in registry.entries() {
        let cut = entry.running() || entry.queued();
        let owing = entry.chat().is_some_and(|chat| chat.wake_owed());
        if !cut && !owing {
            continue;
        }
        turns += usize::from(cut);
        if cut {
            let ask = entry.is_ask_round();
            entry.mark_cut_turn(true);
            entry.mark_cut_ask(ask);
            entry.mark_cut_reply(ask.then(|| entry.round_reply()).flatten());
        }
        if owing {
            entry.mark_children_owed(true);
        }
        registry.persist(&entry);
    }
    frank_tools::jobs::flush_journals();
    Handed {
        turns,
        lanes: registry.lanes_in_flight(),
    }
}


impl Registry {
    /// Wait, for at most `cap`, for each running turn to finish or to park before its next model
    /// request. Lanes are not waited for: the handover that follows lists them, and the new image
    /// resumes each. Cancels nothing.
    pub(crate) async fn settle(&self, cap: Duration) -> Settled {
        stop_observe::watch_counted(self, cap, Registry::unparked_turns).await
    }

    /// Discard the job journal of every session this start does not resume: one whose turn was cut
    /// or that owes a wake (`childrenOwed`) keeps its journal. So does the journal of each session a
    /// kept journal names in a record, since that journal may hold a job the session's own file does
    /// not. A job a kept journal holds is not ended by the discard of another journal. A journal holding an ask answer keeps its answer lines, so the next load delivers it, and
    /// its running jobs are ended. Its jobs can no longer be re-adopted, and their groups must not
    /// outlive the restart as orphans the reaper skips — the same sweep `LaneRuntime::discard_unresumed_journals`
    /// runs for lanes. A session whose resume fails keeps its marks, so its journal is kept for a later
    /// start to resume.
    pub fn discard_unresumed_session_journals(&self) {
        let dir = self.lanes.session_jobs_dir();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        let mut kept: std::collections::HashSet<String> = self
            .entries()
            .into_iter()
            .filter(|entry| entry.descriptor().cut_turn || entry.descriptor().children_owed)
            .map(|entry| entry.id().to_owned())
            .collect();
        let mut named: Vec<String> = kept.iter().cloned().collect();
        while let Some(session) = named.pop() {
            for owner in
                frank_tools::jobs::journal_session_ids(&dir.join(format!("{session}.json")))
            {
                if kept.insert(owner.clone()) {
                    named.push(owner);
                }
            }
        }
        // A job a kept journal holds is that journal's: the discard of another journal leaves its group and capture.
        let spared: Vec<i32> = kept
            .iter()
            .flat_map(|session| frank_tools::jobs::job_pgids(&dir.join(format!("{session}.json"))))
            .collect();
        for path in entries.flatten().map(|entry| entry.path()) {
            let keep = path
                .file_stem()
                .and_then(|name| name.to_str())
                .is_some_and(|name| kept.contains(name));
            if path.extension().is_some_and(|ext| ext == "json") && !keep {
                if frank_tools::jobs::journal_holds_answers(&path) {
                    frank_tools::jobs::discard_jobs_keep_answers_sparing(
                        &path,
                        &spared,
                        self.lanes.agent_dir(),
                    );
                } else {
                    frank_tools::jobs::discard_journal_sparing(
                        &path,
                        &spared,
                        self.lanes.agent_dir(),
                    );
                }
            }
        }
    }

    /// Mark every session whose turn the previous daemon left unfinished. A SIGKILL runs no handover,
    /// so no `cutTurn` is recorded and the transcript is the only evidence the turn was in flight. The
    /// mark is the handover's own: the discard keeps the session's job journal, the resume answers its
    /// open tool calls the way a handover's resume does, and the log line counts it once. The mark is
    /// left set when a resume fails, so a later start retries it, and cleared by a resume that runs.
    pub fn mark_crashed_turns(&self) {
        for entry in self.entries() {
            let owed = {
                let descriptor = entry.descriptor();
                if descriptor.cut_turn || descriptor.children_owed {
                    continue;
                }
                descriptor
                    .session_file
                    .as_deref()
                    .is_some_and(turn_owed)
            };
            if !owed {
                continue;
            }
            entry.mark_cut_turn(true);
            self.persist(&entry);
        }
    }

    /// Continue every session whose turn the last daemon's handover cut, with no client attached:
    /// load its chat from the session file, answer each tool call left without a result with what
    /// its job reached, plus `[common] bashCut` when the restart ended a `pty: true` command, or,
    /// when no job is held, `[common] bashUnrecorded` for a bash call and
    /// `[common] aborted` for any other call, and run a turn that runs each cut
    /// wait call again, then adds `[common] resumed` as a harness notice.
    pub fn resume_cut_turns(self: &Rc<Self>, text: &CommonText) {
        for entry in self.entries() {
            if !entry.descriptor().cut_turn {
                continue;
            }
            // Claimed before the accept loop starts and before any task runs, so a client's watch
            // cannot start a wake turn that appends to the session before this turn's results.
            entry.begin_running();
            let slot = CutSlot {
                entry,
                handed_over: false,
            };
            let registry = Rc::clone(self);
            let text = text.clone();
            crate::slow_step::spawn_named("shutdown_resume_cut_turn", async move { registry.resume_cut_turn(slot, text).await });
        }
    }

    /// Re-follow the children of every session the last handover left owing results, and wake each
    /// one when they settle, with no client attached. A session whose turn was cut too is adopted by
    /// `resume_cut_turns`, and its adopt re-follows the children and starts the wake, so only its
    /// mark is cleared here.
    pub fn resume_owed_children(self: &Rc<Self>) {
        for entry in self.entries() {
            if !entry.descriptor().children_owed {
                continue;
            }
            if entry.descriptor().cut_turn {
                entry.mark_children_owed(false);
                self.persist(&entry);
                continue;
            }
            let registry = Rc::clone(self);
            crate::slow_step::spawn_named("shutdown_resume_owed_child", async move { registry.resume_owed_child(entry).await });
        }
    }

    async fn resume_owed_child(self: &Rc<Self>, entry: Rc<SessionEntry>) {
        let id = entry.id().to_owned();
        if let Err(error) = self.adopt(&entry, None, None, None, None, false, &[]).await {
            eprintln!("frank-daemon: session {id} children not resumed: {error:#}");
            return;
        }
        entry.mark_children_owed(false);
        self.persist(&entry);
        self.watch_wakes(&entry);
    }

    /// What each tool call a cut turn left open gets. A foreground bash call is answered with the
    /// text its job reached. A background bash call gets the started-in-background line at once, and its
    /// job stays unreported so its output arrives when it ends. A wait call gets no result with
    /// `rerun_waits`: it is returned in `CutAnswers::waits`, for the resumed turn to run again. Without it, as
    /// in a revive whose text must not sit behind a wait, the call ends at once with a line that says the
    /// restart ended it, plus its job's text. A `pty: true` call whose terminal closed with the previous
    /// daemon gets its output so far and `bash_cut`. A job whose call set `suppressOutput` answers with
    /// how it ended and the one-line fold, never its output. A bash call with no job held is `bash_unrecorded`,
    /// because its command may still be running; every other call is `aborted`. The settled jobs are not
    /// marked reported here: the caller marks them with `resumed_mark_reported` once the turn has started.
    /// Cancelling `hold` ends a job's wait with no text.
    ///
    /// A result with no job takes its duration from the transcript and the handover: from the
    /// reply's write to the end of `previous_ran`, the previous daemon's handover. A reply written
    /// outside `previous_ran` was left by an earlier daemon, so how long its call ran is not known.
    /// Only the reply's first call is known to have started, and with no handover the end is not
    /// known, so every other result has none.
    pub(crate) async fn cut_tool_results(
        chat: &frank_runtime::runtime::Chat,
        history: &[Message],
        common: &CommonText,
        previous_ran: Option<&std::ops::RangeInclusive<u64>>,
        hold: &CancellationToken,
        rerun_waits: bool,
    ) -> CutAnswers {
        let first = first_call(history);
        // A transcript that cannot be read costs the duration only.
        let ran_ms = match (previous_ran, chat.last_reply_written_ms()) {
            (Some(ran), Ok(Some(written))) => ran.contains(&written).then(|| ran.end() - written),
            (Some(_), Err(error)) => {
                eprintln!("frank-daemon: cut tool call duration not known: {error:#}");
                None
            }
            _ => None,
        };
        let wait = chat.jobs().config().wait_default_secs;
        let mut read = 0;
        let mut unread = 0;
        // Every job this pass read, so a later call takes the next job; only the settled ones are marked.
        let mut taken: Vec<String> = Vec::new();
        let mut settled_jobs: Vec<String> = Vec::new();
        let mut results: Vec<Message> = Vec::new();
        let mut waits: Vec<ToolCall> = Vec::new();
        for (call, cut) in cut_calls(history) {
            let (job, waited, background) = match &cut {
                Some(CutJob::Command { command, background }) => {
                    let max = if *background { 0.0 } else { wait };
                    let job = frank_tools::jobs::resumed_result(chat.jobs(), command, &taken, max, hold).await;
                    (job, false, background.then_some(command))
                }
                Some(CutJob::Wait(id)) if rerun_waits => {
                    // The job this wait reads answers no later bash call.
                    taken.extend(id.clone());
                    waits.push(call.clone());
                    continue;
                }
                Some(CutJob::Wait(Some(id))) => {
                    (frank_tools::jobs::resumed_job(chat.jobs(), id, 0.0, hold).await, true, None)
                }
                Some(CutJob::Wait(None)) => (None, true, None),
                None => (None, false, None),
            };
            let mut details = None;
            let (text, is_error, duration_ms) = match job {
                Some(mut job) => {
                    read += 1;
                    taken.push(job.job_id.clone());
                    if job.suppress {
                        job.replace_output();
                    }
                    let (text, is_error) = match background {
                        // A job that already ended answers with its output; a running one with the
                        // start line the call would have returned.
                        Some(command) if !job.settled => {
                            details = Some(serde_json::json!({ "jobId": job.job_id, "running": true }));
                            (format!("Started background job {}: {command}\n{RESTART_KEPT_JOB}", job.job_id), false)
                        }
                        _ if waited => (format!("{RESTART_ENDED_WAIT}\n{}", job.text), job.is_error),
                        _ if job.cut => (format!("{}\n\n{}", job.text, common.bash_cut), job.is_error),
                        _ => (job.text, job.is_error),
                    };
                    if job.settled {
                        settled_jobs.push(job.job_id);
                    }
                    (text, is_error, Some(job.wall_ms))
                }
                None => {
                    unread += 1;
                    let text = if waited {
                        RESTART_ENDED_WAIT
                    } else if call.name == frank_tools::bash::NAME.as_str() {
                        common.bash_unrecorded.as_str()
                    } else {
                        common.aborted.as_str()
                    };
                    let ran_ms = ran_ms.filter(|_| first == Some(&call.id));
                    (text.to_owned(), true, ran_ms)
                }
            };
            results.push(Message::ToolResult(ToolResultMessage {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                content: vec![UserContent::Text(TextContent { text })],
                details,
                is_error,
                timestamp: now_ms(),
                duration_ms,
            }));
        }
        CutAnswers { results, waits, settled_jobs, read, aborted: unread }
    }

    async fn resume_cut_turn(self: &Rc<Self>, mut slot: CutSlot, text: CommonText) {
        let entry = Rc::clone(&slot.entry);
        let id = entry.id().to_owned();
        let adopted = self.adopt(&entry, None, None, None, None, false, &[]).await;
        let cut_ask = entry.descriptor().cut_ask;
        let cut_reply = entry.descriptor().cut_reply.clone();
        let keep = cut_mark_after_adopt(entry.descriptor().cut_turn, adopted.is_ok());
        let chat = match adopted {
            Ok(chat) => chat,
            Err(error) => {
                if !keep {
                    entry.mark_cut_turn(false);
                }
                eprintln!("frank-daemon: session {id} not resumed: {error:#}");
                return;
            }
        };
        // A failed read keeps the mark, so the next start retries the cut turn.
        let history = match chat.history_once() {
            Ok(history) => history,
            Err(error) => {
                eprintln!("frank-daemon: session {id} not resumed: {error:#}");
                return;
            }
        };
        if !keep {
            entry.mark_cut_turn(false);
        }
        self.persist(&entry);
        if turn_finished(&history) {
            eprintln!(
                "frank-daemon: session {id} finished its turn before the restart; not resumed"
            );
            // resume_owed_children cleared this session's children_owed on the premise that the
            // cut-turn path starts its wake, so the wake starts here too.
            self.watch_wakes(&entry);
            return;
        }
        // The slot claimed in resume_cut_turns keeps a wake a reattached client's watch starts from
        // taking a job's completion as a notice before this turn reads it. This sets the token a stop
        // or a cancel fires: the hold ends at the job-wait default, or when it fires; a cancel ends the
        // resume with no turn, so the cut calls stay unanswered for the next open to drop.
        let hold = CancellationToken::new();
        entry.begin_queueing(hold.clone());
        let CutAnswers { results: mut messages, waits, settled_jobs, read, aborted } =
            Self::cut_tool_results(&chat, &history, &text, self.lanes().previous_ran.as_ref(), &hold, true).await;
        if hold.is_cancelled() {
            // The same record the admission cancel writes: without it the next start re-marks this
            // transcript and runs the turn the user cancelled.
            if let Err(error) = chat.append_cancelled() {
                eprintln!("frank-daemon: session {id} cancel not recorded: {error:#}");
            }
            eprintln!("frank-daemon: session {id} resume cancelled while its cut jobs were read");
            return;
        }
        eprintln!(
            "frank-daemon: session {id} resumed after the restart, {read} cut tool calls read from their jobs, {} waits run again, {aborted} aborted",
            waits.len()
        );
        // A turn cut while the model was answering already ends on the user's ask, and the
        // transcript is what the resumed turn is asked with: the note would ask it twice.
        // A restart cut during an earlier resume already left its notice as the last entry: no second one.
        let already_noticed = match history.last() {
            Some(Message::User(_)) => true,
            Some(Message::Custom(custom)) => custom.custom_type == RESUMED_NOTICE_TYPE,
            _ => false,
        };
        if !already_noticed {
            messages.push(Message::Custom(CustomMessage {
                custom_type: RESUMED_NOTICE_TYPE.to_owned(),
                content: UserMessageContent::Text(text.resumed),
                display: false,
                details: Some(serde_json::json!({"origin": "frank-harness", "customType": RESUMED_NOTICE_TYPE})),
                timestamp: now_ms(),
            }));
        }
        slot.handed_over = true;
        // Only an ask round's own turn resumes as that round: a typed continuation the handover
        // cut settles the round and its typed asks at its own end.
        if cut_ask {
            entry.mark_cut_reply(cut_reply);
        }
        let ask = if cut_ask { Self::open_plan_round_ask(&chat) } else { None };
        self.start(&entry, Input::Resume { messages, waits, ask });
        // Marked now, before the turn's first poll could let drain_completions deliver them again. A
        // restart before the turn saves the results finds them reported and answers a bash call with no
        // job held `bashUnrecorded`, and each other call `aborted`.
        for job_id in settled_jobs {
            frank_tools::jobs::resumed_mark_reported(chat.jobs(), &job_id);
        }
    }
}

/// The turn slot a cut session's resume claims when the daemon starts. Dropped without a hand-off to
/// `start`, it releases the slot, so a resume that returns early, is cancelled, panics or is dropped
/// never leaves its session claimed.
struct CutSlot {
    entry: Rc<SessionEntry>,
    handed_over: bool,
}

impl Drop for CutSlot {
    fn drop(&mut self) {
        if !self.handed_over {
            self.entry.end_turn();
        }
    }
}

/// What the open tool calls of a cut turn come to.
pub(crate) struct CutAnswers {
    /// The result of each call that is answered now.
    pub(crate) results: Vec<Message>,
    /// The wait calls the resumed turn runs again under their own ids.
    pub(crate) waits: Vec<ToolCall>,
    /// The ids of the settled jobs among those `results` were read from.
    pub(crate) settled_jobs: Vec<String>,
    /// How many of `results` were read from a job.
    pub(crate) read: usize,
    /// How many of `results` were not.
    pub(crate) aborted: usize,
}

/// The first line of the result of a cut wait call that is not run again.
const RESTART_ENDED_WAIT: &str = "The daemon restarted and ended this wait. Call it again if you still need to wait.";

/// The note under the start line of a cut background bash call whose job is still running.
const RESTART_KEPT_JOB: &str = "The daemon restarted; the job kept running and its result arrives as a message when it finishes.";

/// What a cut call is, when it has a job to answer it or is a wait.
enum CutJob {
    /// A bash call's command, matched to the job it started. `background` is its `async: true`.
    Command { command: String, background: bool },
    /// A blocking wait call, with the job id it names if it names one.
    Wait(Option<String>),
}

/// The jobs that answer the cut foreground bash calls of `history`: the only jobs a resumed lane
/// waits for before its first request.
pub(crate) fn cut_foreground_jobs(chat: &frank_runtime::runtime::Chat, history: &[Message]) -> Vec<String> {
    let mut taken: Vec<String> = Vec::new();
    let mut foreground = Vec::new();
    for (_, cut) in cut_calls(history) {
        let Some(CutJob::Command { command, background }) = cut else {
            continue;
        };
        let Some(id) = chat.jobs().unreported_by_command(&command, &taken) else {
            continue;
        };
        if !background {
            foreground.push(id.clone());
        }
        taken.push(id);
    }
    foreground
}

/// The id of the first tool call of the transcript's last assistant reply.
fn first_call(history: &[Message]) -> Option<&String> {
    let reply = history.iter().rev().find_map(|message| match message {
        Message::Assistant(reply) => Some(reply),
        _ => None,
    })?;
    reply.content.iter().find_map(|block| match block {
        AssistantContent::ToolCall(call) => Some(&call.id),
        _ => None,
    })
}

/// The tool calls of the transcript's last assistant reply that no result answers: the calls the
/// handover cut. A reply that errored or was aborted is dropped from the provider request, so its
/// calls need no result.
fn cut_calls(history: &[Message]) -> Vec<(&ToolCall, Option<CutJob>)> {
    let Some(last) = history
        .iter()
        .rposition(|message| matches!(message, Message::Assistant(_)))
    else {
        return Vec::new();
    };
    let Message::Assistant(reply) = &history[last] else {
        return Vec::new();
    };
    if matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted) {
        return Vec::new();
    }
    reply
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::ToolCall(call) => Some((&**call, cut_job(&call.name, &call.arguments))),
            _ => None,
        })
        .filter(|(call, _)| {
            !history[last..].iter().any(|message| {
                matches!(message, Message::ToolResult(result) if result.tool_call_id == call.id)
            })
        })
        .collect()
}

/// What a cut call of tool `name` is: a bash command, or a blocking wait (`wait`, `jobs` wait,
/// `hub` wait, or `task` with `wait`).
fn cut_job(name: &str, arguments: &JsonObject) -> Option<CutJob> {
    let text = |key: &str| {
        arguments
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    if name == frank_tools::bash::NAME.as_str() {
        let background = arguments.get("async").and_then(serde_json::Value::as_bool) == Some(true);
        text("command").map(|command| CutJob::Command { command, background })
    } else if name == frank_tools_lanes::tools::wait::NAME.as_str()
        || (name == frank_tools::jobs::NAME.as_str() && text("action").as_deref() == Some("wait"))
    {
        Some(CutJob::Wait(text("jobId")))
    } else if (name == frank_tools_lanes::tools::hub::NAME.as_str() && text("op").as_deref() == Some("wait"))
        || (name == frank_tools_lanes::tools::task::NAME.as_str()
            && arguments.get("wait").and_then(serde_json::Value::as_array).is_some_and(|ids| !ids.is_empty()))
    {
        Some(CutJob::Wait(None))
    } else {
        None
    }
}


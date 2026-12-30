use std::rc::Rc;
use std::sync::Arc;

use super::*;
use frank_memory::memory::{self, MemoryStore, store::Applied};
use frank_session::session::store::SessionManager;
use frank_settings::memory::MemorySettings;
use sha2::{Digest, Sha256};
use tokio::task::{JoinHandle, spawn_local};

/// File under the memory directory that holds the fingerprint of the transcript one session's
/// extraction already sent. A later pass with the same text does not call the model again.
const CONSUMED_SUFFIX: &str = "extracted.transcript";

/// The ordered writer memory writes run on, off the daemon's event loop.
static MEMORY_WRITER: std::sync::OnceLock<frank_fs::ordered_writer::OrderedWriter> =
    std::sync::OnceLock::new();

fn memory_writer() -> Option<frank_fs::ordered_writer::OrderedWriter> {
    if let Some(writer) = MEMORY_WRITER.get() {
        return Some(writer.clone());
    }
    let writer = frank_fs::ordered_writer::OrderedWriter::start("frank-memory-writer").ok()?;
    let _ = MEMORY_WRITER.set(writer.clone());
    MEMORY_WRITER.get().cloned()
}

/// Runs the merge check on the blocking pool: it is synchronous file IO and must not hold the
/// local set.
async fn consolidate_blocking(dir: PathBuf, after: usize, hours: u64) -> Result<usize> {
    tokio::task::spawn_blocking(move || {
        MemoryStore::new(&dir).consolidate_if_due(after, hours)
    })
    .await?
}

/// The route one memory extraction call runs on, cloned from the chat so no borrow of it is held
/// across the call's await.
struct MemoryRoute {
    row: ModelRow,
    account: Option<AccountRow>,
    /// The route the call draws from. A quota failure or a refused login advances it, so the call can retry on the account that answers.
    route: Rc<RefCell<frank_ai::accounts::Route>>,
}

impl MemoryRoute {
    /// Takes the step and account the route answers from now, after a quota failure or a refused
    /// login advanced it.
    fn failover(&mut self, error: &anyhow::Error) -> bool {
        if !super::summary::account_failover(&self.route, error) {
            return false;
        }
        let route = self.route.borrow();
        let (row, account) = route.current();
        self.row = row.clone();
        self.account = account.cloned();
        true
    }
}

/// One end-of-session memory pass as a value. It copies out of the chat everything it reads, so it
/// runs after the chat is gone (`MemoryPasses`) or in place (`close_memory`).
pub(super) struct MemoryPass {
    settings: MemorySettings,
    agent_dir: PathBuf,
    /// The lane the pass runs for, `None` outside a lane. Its extraction call names it.
    lane: Option<Arc<str>>,
    /// The lane's open-request meter, set only on the pass a compaction awaits. An end-of-session pass holds
    /// `None`: it can run beside a later turn, whose open request its end would close.
    inflight: Option<Arc<frank_types::inflight::InflightMeter>>,
    /// The prompt texts the extraction call sends, loaded once when the pass was built.
    texts: memory::MemoryTexts,
    project: Option<String>,
    stored_bytes: usize,
    extraction: Option<Extraction>,
    /// Session header id. The consumed stamp is keyed by it, so a switch that reopens the same
    /// session sees the transcript the last pass sent.
    session_id: String,
    /// The chat's route. A memory call charges it the way a turn charges a successful reply,
    /// including a chat that has no session file.
    usage_route: Rc<RefCell<frank_ai::accounts::Route>>,
    /// The day-wide spend cap the extraction request must fit under, copied from the chat so the
    /// pass can run after the chat is gone.
    gate: crate::runtime::spend::SpendGate,
}

/// What one extraction call needs from the chat: the bounded branch text, its route, the level from
/// `memory.extractThinking` and the stream settings of the chat's next turn.
struct Extraction {
    conversation: String,
    route: MemoryRoute,
    level: ThinkingLevel,
    options: StreamOptions,
    limits: CompactionLimits,
}

/// The record step of a pass: takes the calls the pass made, once.
type MemoryRecord = Box<dyn FnOnce(&[Call])>;

/// The memory passes a chat started in the background. Each pass is a local task. The chat keeps
/// its handles so its close waits for them, and the swap that replaces the chat hands them on.
#[derive(Default)]
pub(super) struct MemoryPasses {
    handles: RefCell<Vec<JoinHandle<()>>>,
}

/// Starts `pass` on the local set and returns its handle. `on_error` takes the pass's failure. The
/// caller decides where it goes; dropping the handle detaches the pass.
fn start_pass(
    pass: MemoryPass,
    record: MemoryRecord,
    on_error: impl FnOnce(anyhow::Error) + 'static,
) -> JoinHandle<()> {
    spawn_local(async move {
        let cancel = CancellationToken::new();
        if let Err(error) = pass.run(&cancel, record).await {
            on_error(error);
        }
    })
}

impl MemoryPasses {
    /// Starts `pass` on the local set and keeps its handle. `record` takes the calls the pass made,
    /// once. A failure goes to stderr, because the chat that would carry a warning may be gone.
    fn spawn(&self, pass: MemoryPass, record: MemoryRecord) {
        let mut handles = self.handles.borrow_mut();
        handles.retain(|handle| !handle.is_finished());
        handles.push(start_pass(pass, record, |error| {
            eprintln!("frank: warning: memory extraction failed: {error:#}");
        }));
    }

    /// Waits for every pass this chat holds. A pass that panicked has no result to wait for.
    pub(super) async fn finish(&self) {
        let handles = self.handles.take();
        for handle in handles {
            let _ = handle.await;
        }
    }
}

impl MemoryPass {
    /// Extraction when the pass has a model and text, then the merge check. `record` takes the calls
    /// the extraction made before its reply is applied, so a record that fails never costs the memory.
    pub(super) async fn run(
        mut self,
        cancel: &CancellationToken,
        record: impl FnOnce(&[Call]),
    ) -> Result<Option<Applied>> {
        let extraction = self
            .extraction
            .take()
            .filter(|extraction| !extraction.conversation.trim().is_empty());
        let Some(extraction) = extraction else {
            return self.consolidate().await.map(|_| None);
        };
        let dir = memory::dir(&self.agent_dir, &self.settings)?;
        if transcript_unchanged(&dir, &self.session_id, &extraction.conversation)? {
            return self.consolidate().await.map(|_| None);
        }
        let store = MemoryStore::new(&dir);
        let stamp_dir = dir.clone();
        let (query, project, bytes) = (
            extraction.conversation.clone(),
            self.project.clone(),
            self.stored_bytes,
        );
        let stored = tokio::task::spawn_blocking(move || {
            let store = MemoryStore::new(&dir);
            Ok::<_, anyhow::Error>(memory::relevant(
                &store.entries()?,
                &memory::Ranking {
                    query: &query,
                    project: project.as_deref(),
                    limit: usize::MAX,
                    bytes,
                },
            ))
        })
        .await??;
        let project = self.project.as_deref();
        let prompt =
            memory::extract::input(project, store.path(), &stored, &extraction.conversation, &self.texts);
        let mut route = extraction.route;
        let mut calls = Vec::new();
        // The answering account is the route's current one: a quota failure moves the route on, and the
        // retry runs there. Every attempt's calls are kept, since a failed attempt still spent its sends.
        let outcome = loop {
            let request = compaction::SummaryRequest {
                endpoint: Endpoint {
                    row: &route.row,
                    account: route.account.as_ref(),
                },
                level: extraction.level,
                system: memory::extract::system(&self.texts),
                json_object: true,
                idle: extraction.options.idle,
                stream_event_max_bytes: extraction.options.stream_event_max_bytes,
                thinking: extraction.options.thinking,
                limits: &extraction.limits,
                spend: &self.gate,
                lane: self.lane.clone(),
                inflight: self.inflight.clone(),
            };
            let outcome = compaction::complete(
                "Memory extraction",
                prompt.clone(),
                compaction::OutputCap {
                    tokens: self.settings.reply_tokens,
                    setting: "memory.replyTokens",
                },
                Purpose::Memory,
                &request,
                &mut calls,
                cancel,
            )
            .await;
            match outcome {
                Err(error) if route.failover(&error) => continue,
                outcome => break outcome,
            }
        };
        if let Ok((_, usage)) = &outcome {
            let aborted = calls
                .iter()
                .any(|call| call.stop_reason == Some(StopReason::Aborted));
            if !aborted {
                self.usage_route.borrow_mut().record_usage(
                    usage,
                    &route.row,
                    route.account.as_ref(),
                );
            }
        }
        let reply = outcome.map(|(text, _)| text);
        // A failed call still spent its sends, and each one is recorded.
        record(&calls);
        let ops = memory::extract::parse(&reply?)?;
        let write_dir = stamp_dir.clone();
        let session_id = self.session_id.clone();
        let conversation = extraction.conversation.clone();
        let project = self.project.clone();
        let dedupe_overlap = self.settings.dedupe_overlap;
        let writer = memory_writer().ok_or_else(|| anyhow::anyhow!("memory writer thread is gone"))?;
        let applied = tokio::task::spawn_blocking(move || {
            writer
                .submit_and_wait(move || -> anyhow::Result<Applied> {
                    let applied = store.apply(ops, project.as_deref(), dedupe_overlap)?;
                    remember_transcript(&write_dir, &session_id, &conversation)?;
                    Ok(applied)
                })
                .unwrap_or_else(|| Err(anyhow::anyhow!("memory writer thread is gone")))
        })
        .await??;
        consolidate_blocking(
            stamp_dir,
            self.settings.consolidate_after,
            self.settings.consolidate_hours,
        )
        .await?;
        Ok(Some(applied))
    }

    /// The count and schedule check on its own, for a pass that makes no extraction call.
    async fn consolidate(&self) -> Result<usize> {
        let dir = memory::dir(&self.agent_dir, &self.settings)?;
        consolidate_blocking(
            dir,
            self.settings.consolidate_after,
            self.settings.consolidate_hours,
        )
        .await
    }
}

impl Chat {
    /// Extracts durable memory from the messages a compaction just summarised, and writes the result to the
    /// store. The compaction waits on it, and the chat keeps the calls it made.
    pub(super) async fn extract_memory(
        &self,
        summarised: &[Message],
        cancel: &CancellationToken,
    ) -> Result<Option<Applied>> {
        let settings = self.memory_settings();
        if self.extraction_selector(&settings).is_none() {
            return Ok(None);
        }
        let conversation = compaction::serialize_conversation(summarised, &self.limits);
        if conversation.trim().is_empty() {
            return Ok(None);
        }
        let budget = self.extraction_budget(&settings);
        let mut pass =
            self.memory_pass(
                settings,
                |_| Ok(tail_chars(&conversation, budget).to_owned()),
            )?;
        pass.inflight = self.inflight.borrow().clone();
        pass.run(cancel, |calls: &[Call]| self.record_in_chat(calls))
            .await
    }

    /// The session's own end-of-life pass, awaited in place. An exit that ends the process right
    /// after it calls this, so the memory is written before the exit.
    pub async fn close_memory(&self) {
        if self.overrides.no_memory_pass {
            return;
        }
        let failure = match self.end_of_session_pass() {
            Ok(pass) => pass
                .run(&CancellationToken::new(), self.end_of_session_record())
                .await
                .err(),
            Err(error) => Some(error),
        };
        if let Some(error) = failure {
            self.warnings.borrow_mut().push(format!(
                "frank: warning: memory extraction failed: {error:#}"
            ));
        }
    }

    /// The end-of-life pass, started on the local set and not awaited. The pass input is read now,
    /// so the chat can be dropped right after; the model call runs after that. A lane settle uses
    /// it so the settled lane's chat is not held through the call. A failure goes to stderr, the
    /// daemon's log, because the chat that would carry the warning is gone.
    pub fn spawn_close_memory(&self) {
        if self.overrides.no_memory_pass {
            return;
        }
        let pass = match self.end_of_session_pass() {
            Ok(pass) => pass,
            Err(error) => {
                eprintln!("frank: warning: memory extraction failed: {error:#}");
                return;
            }
        };
        let record = self.end_of_session_record();
        drop(start_pass(pass, record, |error| {
            eprintln!("frank: warning: memory extraction failed: {error:#}");
        }));
    }

    /// Ends this chat as `next` takes its place. Its SessionEnd hooks run first, while its extensions
    /// are still up, as in `close`. A named service whose mode is `session` ends
    /// here, with the session that owns it; running background jobs and children are not
    /// cancelled - the registries carry into `next`, which owns them from here. Its memory pass
    /// starts in the background, so the swap does not wait on the model.
    pub(super) async fn retire_into(&mut self, next: &mut Chat) {
        self.session_end().await;
        if let Err(error) = self.jobs.end_session_services().await {
            next.warnings.borrow_mut().push(format!(
                "frank: warning: a session service outlived its swap: {error:#}"
            ));
        }
        self.release().await;
        next.memory_passes = std::mem::take(&mut self.memory_passes);
        next.ask_labels = std::mem::take(&mut self.ask_labels);
        next.rewords = std::mem::take(&mut self.rewords);
        match self.end_of_session_pass() {
            Ok(pass) => {
                let record = self.end_of_session_record();
                next.memory_passes.spawn(pass, record);
            }
            Err(error) => eprintln!("frank: warning: memory extraction failed: {error:#}"),
        }
    }

    fn memory_settings(&self) -> MemorySettings {
        self.shared
            .generation()
            .settings()
            .get::<MemorySettings>()
            .clone()
    }

    /// The pass over the branch that just ended. The branch is read only when a call will be made.
    fn end_of_session_pass(&self) -> Result<MemoryPass> {
        self.memory_pass(self.memory_settings(), |settings| {
            compaction::conversation_tail(
                self.session.borrow().branch_messages_newest_first(),
                self.extraction_budget(settings),
                &self.limits,
            )
        })
    }

    /// The pass over the conversation `conversation` returns. The route is resolved only when a call
    /// will be made, so a seat with no model touches no branch.
    fn memory_pass(
        &self,
        settings: MemorySettings,
        conversation: impl FnOnce(&MemorySettings) -> Result<String>,
    ) -> Result<MemoryPass> {
        let extraction = match self.extraction_selector(&settings) {
            Some(selector) => {
                let conversation = conversation(&settings)?;
                if conversation.trim().is_empty() {
                    None
                } else {
                    Some(Extraction {
                        conversation: tail_chars(&conversation, self.extraction_budget(&settings))
                            .to_owned(),
                        route: self.memory_route(&selector)?,
                        level: settings.extract_thinking,
                        options: self.next_turn.borrow().options,
                        limits: self.limits,
                    })
                }
            }
            None => None,
        };
        let stored_bytes = usize::try_from(
            settings
                .stored_tokens
                .saturating_mul(self.limits.chars_per_token),
        )
        .unwrap_or(usize::MAX);
        let prompt_texts = crate::prompt::PromptTexts::load(
            &self.agent_dir,
            self.shared.generation().setup.seed(),
        )?;
        let texts = memory::MemoryTexts {
            guidance: prompt_texts.get(crate::prompt::Text::MemoryGuidance).to_owned(),
            extract_system: prompt_texts.get(crate::prompt::Text::MemoryExtractSystem).to_owned(),
            extract_input: prompt_texts.get(crate::prompt::Text::MemoryExtractInput).to_owned(),
        };
        Ok(MemoryPass {
            project: memory::project_name(&self.cwd),
            agent_dir: self.agent_dir.clone(),
            lane: self.lane_id.borrow().clone(),
            inflight: None,
            texts,
            stored_bytes,
            extraction,
            settings,
            session_id: self.session.borrow().header().id.clone(),
            usage_route: Rc::clone(&self.route),
            gate: self.spend_gate()?,
        })
    }

    /// Records a pass's calls at the tip of the session file, through the sink the session's manager
    /// held. A failed record is reported and the pass goes on.
    fn end_of_session_record(&self) -> MemoryRecord {
        let path = self.session.borrow().path().map(Path::to_path_buf);
        if path.is_none() {
            let session = Rc::clone(&self.session);
            return Box::new(move |calls: &[Call]| {
                record_calls_on_session(&session, calls);
            });
        }
        let sink = self.session.borrow_mut().take_call_sink();
        Box::new(move |calls: &[Call]| {
            let Some(path) = path else {
                return;
            };
            if let Err(error) = SessionManager::append_calls_at_tip(&path, calls, sink) {
                eprintln!(
                    "frank: warning: could not record a memory call in {}: {error:#}",
                    path.display()
                );
            }
        })
    }

    /// Records a pass's calls in the chat's own session, for a pass the chat awaits in place. A failed
    /// record is a warning and the pass goes on.
    fn record_in_chat(&self, calls: &[Call]) {
        for call in calls {
            if let Err(error) = self.session.borrow_mut().append_call(call) {
                self.warnings.borrow_mut().push(format!(
                    "frank: warning: could not record a memory call: {error:#}"
                ));
            }
        }
    }

    /// The model the extraction call runs on, as `models::expand_alias` names it. `None` when the
    /// pass is off for this seat or has no model. Needs no conversation, so no branch is read for it.
    fn extraction_selector(&self, settings: &MemorySettings) -> Option<String> {
        let role = self
            .lane
            .as_ref()
            .and_then(|lane| lane.seat.as_deref())
            .unwrap_or(super::setup::ROOT_ROLE);
        if settings.extract_roles.get(role) == Some(&false) {
            return None;
        }
        if settings.extract_tokens == 0 || settings.reply_tokens == 0 {
            return None;
        }
        let model_role = self.shared.generation().settings().model_roles.clone();
        models::expand_alias(&settings.model, &model_role)
    }

    /// The most bytes of conversation one extraction call reads, from its newest turns.
    fn extraction_budget(&self, settings: &MemorySettings) -> usize {
        usize::try_from(
            settings
                .extract_tokens
                .saturating_mul(self.limits.chars_per_token),
        )
        .unwrap_or(usize::MAX)
    }

    /// The route `selector` names, built the way a `/model` switch builds one but without touching
    /// the session's own model.
    fn memory_route(&self, selector: &str) -> Result<MemoryRoute> {
        let row = self.row_for_route(self.shared.generation().catalog.find(selector)?);
        let route = accounts::route_for_row(
            &row,
            &self.accounts.borrow(),
            &self.agent_dir,
            None,
            self.cooldown,
            self.shared.generation().disabled_providers(),
        )?;
        let (row, account) = route.current();
        let (row, account) = (row.clone(), account.cloned());
        Ok(MemoryRoute {
            row,
            account,
            route: Rc::new(RefCell::new(route)),
        })
    }
}

/// The last `budget` bytes of `text`, cut on a character boundary. A session longer than the call's
/// budget is read from its newest turns.
fn tail_chars(text: &str, budget: usize) -> &str {
    if text.len() <= budget {
        return text;
    }
    let mut start = text.len() - budget;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn transcript_fingerprint(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn consumed_path(dir: &Path, session_id: &str) -> PathBuf {
    // A session id may contain `.` (`assert_valid_session_id`). Folding that to `_` would make
    // `a.b` and `a_b` share one stamp. Only path separators are rewritten.
    let safe: String = session_id
        .chars()
        .map(|ch| {
            if ch.is_ascii() && (ch as u8).is_ascii() && std::path::is_separator(ch) {
                '_'
            } else {
                ch
            }
        })
        .collect();
    dir.join(format!("{safe}.{CONSUMED_SUFFIX}"))
}

/// True when this session already sent `text` to extraction. A missing stamp is not a match.
fn transcript_unchanged(dir: &Path, session_id: &str, text: &str) -> Result<bool> {
    let path = consumed_path(dir, session_id);
    match std::fs::read_to_string(&path) {
        Ok(stored) => Ok(stored.trim() == transcript_fingerprint(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn remember_transcript(dir: &Path, session_id: &str, text: &str) -> Result<()> {
    let path = consumed_path(dir, session_id);
    frank_fs::durable_write::durable_write(&path, transcript_fingerprint(text).as_bytes())
}

/// Records a pass's calls on the live session. Used when the chat has no session file, so the
/// calls are not dropped before usage can see them.
fn record_calls_on_session(session: &Rc<RefCell<SessionManager>>, calls: &[Call]) {
    for call in calls {
        if let Err(error) = session.borrow_mut().append_call(call) {
            eprintln!("frank: warning: could not record a memory call: {error:#}");
        }
    }
}


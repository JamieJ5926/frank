use super::*;
use super::route::step_stamp;
use super::setup::emit_warning;
use super::spend::SpendGate;
use frank_ai::cache::CacheRetention;
use frank_ai::call::subscription_login;
use frank_ai::catalog::{CacheMarkers, supported_levels};
use frank_ai::credentials::has_own_key;
use frank_ai::retry::delay_before;
use frank_session::session::handoff_note;
use frank_session::session::{PrunedResult, ReducedReply, apply_tool_result_prunes};
use frank_session::session::compaction_notice::{compaction_notice, LOOKUP_TOOL};
use frank_settings::session::CompactionSettings;
use frank_fmt::text::fill;
use frank_fmt::tokens::count_tokens_exact;
use frank_types::hook::{SessionBeforeTreeInput, TreeAnswer, TreePreparation};

/// The tool results a prune of `before` changed, as `after` holds them.
fn changed_results(before: &[Message], after: &[Message]) -> Vec<PrunedResult> {
    before
        .iter()
        .zip(after)
        .filter(|(old, new)| old != new)
        .filter_map(|(_, new)| PrunedResult::of(new))
        .collect()
}

/// Whether the provider refused the call for quota or a rate limit, which an automatic compaction answers
/// with an extractive summary.
fn is_limit(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ProviderError>()
        .is_some_and(|failure| matches!(failure.code, FailureCode::Quota | FailureCode::RateLimited))
}

const HANDOFF_LIMIT_PROMPT: &str =
    include_str!("../../../../assets/prompts/compaction/handoff_limit.md");

/// The `customType` of the `custom` entry a `/tree` move writes under its target leaf, so a reopen
/// lands on the chosen leaf. Not `rewind`: turn-rewind counting and undo ignore it.
const TREE_MOVE: &str = "tree_move";

/// Why `compaction::prepare` found nothing to summarise on `branch`. When a forced cut would find
/// something, the kept tail is what held every message back.
fn refusal(branch: &[&SessionEntry], settings: &CompactionSettings, limits: &CompactionLimits, bash_run_cap: Option<usize>) -> CompactError {
    if matches!(branch.last(), Some(SessionEntry::Compaction(_))) {
        return CompactError::Already;
    }
    CompactError::Nothing(match compaction::prepare(branch, settings, limits, true, bash_run_cap) {
        Some(_) => NothingToCompact::KeptTail,
        None => NothingToCompact::TooFewMessages,
    })
}

/// The plan rows the last plan round showed, and what tells whether the model still holds them.
pub(super) struct PlanShown {
    rows: crate::plan::PlanRows,
    /// The round message's timestamp.
    sent_at: u64,
    /// The time of the newest summary when the round was sent.
    compacted_at: Option<u64>,
}

/// The route one summary call runs on, cloned from the chat so that no borrow of it is held across
/// the call's await: the current step's model and account, the hop, and the chain.
struct SummaryRoute {
    row: ModelRow,
    account: Option<AccountRow>,
    hop: u16,
    chain: Option<String>,
    /// The model the route was picked with (its first step), naming a chain-less route.
    picked: String,
    /// The route the call draws from. A quota failure or a refused login advances it, so the call can retry on the account that answers.
    route: Rc<RefCell<Route>>,
}

/// The one failover step a summary or memory call takes. On a quota failure, or a login that cannot
/// yield a credential (`CredentialRefused`), the route advances once, and the caller retries on the
/// account that now answers. False when the failure is neither, or the route has no account or step
/// left to move to.
pub(super) fn account_failover(route: &RefCell<Route>, error: &anyhow::Error) -> bool {
    let Some(failure) = error.downcast_ref::<ProviderError>() else {
        return false;
    };
    matches!(failure.code, FailureCode::Quota | FailureCode::CredentialRefused)
        && route.borrow_mut().advance(failure, false)
}

/// How long the prompt cache a turn on `row` and `account` wrote lives, in milliseconds, under the
/// `cacheRetention` setting `retention`: an hour for the one-hour marker, else five minutes. `None` when a
/// turn keeps no cache: retention is `none`, or an `anthropic-messages` row, whose cache is only what its
/// markers name, sends no marker. Where the key a turn was sent with is not known here (a relayed row, or a
/// provider with a key of its own beside the login), the login's one-hour default is not assumed.
fn cache_ttl_ms(row: &ModelRow, account: Option<&AccountRow>, retention: Option<CacheRetention>) -> Option<u64> {
    if row.model.api == "anthropic-messages" && row.effective_cache_markers() == CacheMarkers::Off {
        return None;
    }
    let login = row.relay.is_none()
        && !has_own_key(&row.model.provider)
        && subscription_login(row, account, "");
    let minutes = match row.cache_control(retention, login)?.ttl {
        Some(_) => 60,
        None => 5,
    };
    Some(minutes * 60 * 1000)
}

impl SummaryRoute {
    /// Whether both routes send to one model, on whatever account.
    fn same_model(&self, other: &Self) -> bool {
        let (mine, theirs) = (&self.row.model, &other.row.model);
        mine.provider == theirs.provider && mine.id == theirs.id && mine.api == theirs.api
    }

    /// Whether both routes send to one model on one account, so what one caches the other reads.
    fn shares_cache_with(&self, other: &Self) -> bool {
        self.same_model(other)
            && self.account.as_ref().map(|account| &account.label)
                == other.account.as_ref().map(|account| &account.label)
    }

    /// Takes the step and account the route answers from now, after `account_failover` advanced it.
    fn failover(&mut self, error: &anyhow::Error) -> bool {
        if !account_failover(&self.route, error) {
            return false;
        }
        self.take_current();
        true
    }

    /// The move a rate limit takes, as a turn's does: to another account or step at once, waited out
    /// under `retry.*` only when there is none. `last` says the retry policy has given up on the call.
    /// False when the route did not move.
    fn failover_rate_limited(&mut self, failure: &ProviderError, last: bool) -> bool {
        if !self.route.borrow_mut().advance(failure, last) {
            return false;
        }
        self.take_current();
        true
    }

    fn take_current(&mut self) {
        let route = self.route.borrow();
        let (row, account) = route.current();
        self.row = row.clone();
        self.account = account.cloned();
        self.hop = u16::try_from(route.hop()).unwrap_or(u16::MAX);
    }
}

/// The `compaction.summaryModel` selector an `llm` compaction summary runs on, or `None` when the
/// session's model writes it: the summary is not `llm`, or the row is empty.
fn summary_model_selector<'a>(summary: &str, summary_model: &'a str) -> Option<&'a str> {
    let selector = summary_model.trim();
    (summary == "llm" && !selector.is_empty()).then_some(selector)
}

/// A compaction that landed: what the transcript row and the `compaction` event report.
pub(super) struct Landed {
    summary: String,
    first_kept_entry_id: String,
    tokens_before: u64,
    tokens_after: u64,
    timestamp: String,
}

/// Whether the fixed context alone is past the threshold once a compaction has run: a compaction
/// cannot bring it under then, so automatic compaction stops and `fixed_context_note` tells the chat.
/// Before the first compaction the check runs as usual; `fixed` is measured directly (`Chat::measured_fixed`).
fn fixed_over_band(fixed: u64, window: u64, compacted_at: Option<u64>, settings: &CompactionSettings) -> bool {
    compacted_at.is_some() && compaction::should_compact(fixed, window, settings)
}

impl Chat {
    /// The fixed context (system prompt plus tool schemas) measured directly, in the same units as
    /// the message estimates: used both sides of `compact_again_allowed`, so they stay in one measure.
    fn measured_fixed(&self) -> u64 {
        compaction::measured_fixed_tokens(self.agent.fixed_units(), &self.limits)
    }
}

/// Whether a context of `messages` is past the threshold. The size check the run's start, its end
/// and the mid-run check all share.
fn compaction_due(
    messages: &[Message],
    window: u64,
    compacted_at: Option<u64>,
    tokens_after: Option<u64>,
    fixed: u64,
    limits: &CompactionLimits,
    settings: &CompactionSettings,
) -> bool {
    if fixed_over_band(fixed, window, compacted_at, settings) {
        return false;
    }
    let tokens = compaction::estimate_context_tokens(messages, limits, compacted_at);
    let past = compaction::should_compact(tokens, window, settings);
    super::compact_again_allowed(
        past,
        tokens,
        tokens_after,
        super::recompact_margin(settings, window, tokens_after),
    )
}

/// Marks a compaction's summary call as running until it drops, so a call dropped part way clears
/// the mark too.
struct Compacting<'a>(&'a RefCell<NextTurn>);

impl<'a> Compacting<'a> {
    fn start(turns: &'a RefCell<NextTurn>) -> Self {
        turns.borrow_mut().runtime.compacting = true;
        Self(turns)
    }
}

impl Drop for Compacting<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().runtime.compacting = false;
    }
}

impl Landed {
    pub(super) fn event(&self) -> AgentEvent {
        AgentEvent::Compaction {
            tokens_before: self.tokens_before,
            tokens_after: Some(self.tokens_after),
            timestamp: self.timestamp.clone(),
        }
    }
}

/// The side conversation `/issue` carries across side questions: (question, answer) pairs,
/// oldest first. The reference keeps the same shape as `BtwHistoryRecord.followUps`
/// (`packages/coding-agent/src/session/btw-turn.ts:37-40`, replayed at :76-107). It is never
/// written to the session or the main transcript.
#[derive(Debug, Default)]
pub struct BtwThread {
    turns: Vec<(String, String)>,
}

impl BtwThread {
    /// Records one answered exchange and drops the oldest past `keep`, so a follow-up sees at
    /// most `keep` earlier exchanges.
    fn record(&mut self, question: String, answer: String, keep: usize) {
        self.turns.push((question, answer));
        self.trim(keep);
    }

    /// Drops the oldest exchanges past `keep`, so a lowered `btw.historyTurns` takes effect on the
    /// next question rather than on the next answer.
    fn trim(&mut self, keep: usize) {
        let over = self.turns.len().saturating_sub(keep);
        self.turns.drain(..over);
    }

    /// Forgets every exchange, for a rewind of the conversation the side thread refers to.
    pub(crate) fn clear(&mut self) {
        self.turns.clear();
    }

    /// The exchanges as the messages a side question replays: a user message carrying the
    /// question, then an assistant message carrying the answer, oldest exchange first.
    fn messages(&self) -> Vec<Message> {
        let mut messages = Vec::with_capacity(self.turns.len() * 2);
        for (question, answer) in &self.turns {
            messages.push(user_text(question));
            messages.push(Message::Assistant(AssistantMessage {
                content: vec![AssistantContent::Text(TextContent {
                    text: answer.clone(),
                })],
                api: String::new(),
                provider: String::new(),
                model: String::new(),
                response_model: None,
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                error_message: None,
                timestamp: 0,
                duration_ms: None,
                thinking_level: None,
                web_sources: Vec::new(),
                paused_blocks: Vec::new(),
                replay_key: None,
            }));
        }
        messages
    }
}

/// A side question's request: the live context, the model route and the options, all owned, so the
/// question runs beside a running turn without borrowing the chat. `answer` writes nothing to the
/// session, which is what `/btw` promises.
pub struct BtwAsk {
    route: SummaryRoute,
    /// The lane the question is asked for, `None` outside a lane.
    lane: Option<std::sync::Arc<str>>,
    context: frank_types::Context,
    options: StreamOptions,
    level: ThinkingLevel,
    /// The day-wide spend cap, checked before the question is sent.
    spend: SpendGate,
    /// The question this request answers, recorded with the answer as the next exchange.
    question: String,
    /// The side conversation across side questions that the request replays and then records to.
    thread: Rc<RefCell<BtwThread>>,
    /// `btw.historyTurns`: the earlier exchanges kept for a follow-up, newest kept.
    history_turns: usize,
}

impl Chat {
    /// Answers a side question from a snapshot without changing the live conversation or session.
    pub async fn btw(&self, question: &str, cancel: &CancellationToken) -> Result<String> {
        Ok(self.btw_ask(question)?.answer(cancel, &mut |_| {}).await?.text)
    }

    /// Takes the snapshot one side question runs from: the live messages, the earlier side
    /// exchanges kept to `btw.historyTurns`, and the question after them, plus the system prompt
    /// and the route and options the chat is sending with. A follow-up thus sees the earlier
    /// exchanges. Nothing is appended, so the session file is untouched by the question and by
    /// its answer.
    pub fn btw_ask(&self, question: &str) -> Result<BtwAsk> {
        ensure!(!question.trim().is_empty(), "Usage: /btw <question>");
        let history_turns =
            usize::try_from(self.next_turn.borrow().btw.history_turns).unwrap_or(usize::MAX);
        // A run holds the history in its context, so `state()` has no messages while it streams;
        // the session already carries every message the run finished.
        let mut messages = if self.agent.is_streaming() {
            self.history_once()?
        } else {
            self.agent.state().messages
        };
        messages.extend({
            let mut thread = self.btw_thread.borrow_mut();
            thread.trim(history_turns);
            thread.messages()
        });
        messages.push(user_text(question));
        Ok(BtwAsk {
            route: self.summary_route(),
            lane: self.lane_id.borrow().clone(),
            context: frank_types::Context {
                system_prompt: self.agent.system_prompt(),
                messages,
                tools: None,
                ..Default::default()
            },
            options: self.next_turn.borrow().options,
            level: self.thinking.get(),
            spend: self.spend_gate()?,
            question: question.to_owned(),
            thread: Rc::clone(&self.btw_thread),
            history_turns,
        })
    }
}

/// A side question's answer: its whole text and the summed cost of its calls, `None` when no call
/// carried a cost.
pub struct SideAnswer {
    pub text: String,
    pub cost_nano: Option<i64>,
}

impl BtwAsk {
    /// Answers the question and returns its text. Each text piece goes to `on_delta` as it streams.
    /// The call is not recorded: no `call` entry, no usage and no message reaches the session, so a
    /// side question costs the transcript nothing.
    pub async fn answer(self, cancel: &CancellationToken, on_delta: &mut dyn FnMut(&str)) -> Result<SideAnswer> {
        if let Some(line) = self.spend.refusal().await {
            bail!("{line}");
        }
        let mut calls = Vec::new();
        let mut ledger = Ledger::new(0, Purpose::Turn, &mut calls);
        ledger.lane = self.lane.clone();
        let reply = frank_ai::stream::stream(
            Endpoint {
                row: &self.route.row,
                account: self.route.account.as_ref(),
            },
            StreamOptions {
                json_object: false,
                fast_mode: false,
                cache: CacheOptions {
                    retention: Some(frank_ai::cache::CacheRetention::None),
                    message_window: 0,
                },
                ..self.options
            },
            &self.context,
            self.level,
            cancel,
            &mut ledger,
            &mut |event| {
                if let frank_types::AssistantMessageEvent::TextDelta { delta, .. } = event {
                    on_delta(&delta);
                }
            },
        )
        .await?;
        if matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted) {
            bail!(
                "Side question failed: {}",
                reply.error_message.as_deref().unwrap_or("cancelled")
            );
        }
        let text = reply
            .content
            .iter()
            .filter_map(|block| match block {
                frank_types::AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.thread
            .borrow_mut()
            .record(self.question.clone(), text.clone(), self.history_turns);
        let cost_nano = calls
            .iter()
            .filter_map(|call| call.cost)
            .map(|cost| cost.0)
            .reduce(|sum, cost| sum + cost);
        Ok(SideAnswer { text, cost_nano })
    }
}

impl Chat {
    /// Whether a move to `id` leaves messages behind: the case `/tree` offers a branch summary for.
    pub fn leaves_messages(&self, id: &str) -> Result<bool> {
        let (target, _) = self.move_target(id)?;
        let session = self.session.borrow();
        let abandoned = branch_summary::abandoned(&session, session.leaf_id(), target.as_deref())?;
        Ok(branch_summary::has_messages(&abandoned, Some(self.bash_run_context_bytes())))
    }

    /// Fires `session_before_tree` for a move to `id`, which lands on `target`, on the root's
    /// session hooks in order. The last answer wins and the first cancel stops the rest. `None` when
    /// no hook answers, and without an event when there is no hook or `id` is the leaf and stays it.
    /// A cancel is an error, as is a turn or another move that started while the hooks ran.
    pub(super) async fn before_tree(
        &self,
        id: &str,
        target: Option<&str>,
        user_wants_summary: bool,
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Option<TreeAnswer>> {
        let hooks = self.registry.hooks(&self.root);
        if hooks.session.is_empty() {
            return Ok(None);
        }
        let old_leaf_id = self.leaf_id();
        if target == Some(id) && old_leaf_id.as_deref() == Some(id) {
            return Ok(None);
        }
        let input = {
            let session = self.session.borrow();
            let abandoned = branch_summary::abandoned(&session, old_leaf_id.as_deref(), target)?;
            SessionBeforeTreeInput {
                preparation: TreePreparation {
                    target_id: id.to_owned(),
                    old_leaf_id: old_leaf_id.clone(),
                    common_ancestor_id: match abandoned.first() {
                        Some(rootmost) => rootmost.parent_id().map(str::to_owned),
                        None => old_leaf_id.clone(),
                    },
                    entries_to_summarize: abandoned
                        .iter()
                        .map(serde_json::to_value)
                        .collect::<serde_json::Result<_>>()?,
                    user_wants_summary,
                    custom_instructions: instructions.map(str::to_owned),
                    replace_instructions: None,
                    label: None,
                },
            }
        };
        let answer = self
            .while_serving(async {
                let mut last = None;
                for hook in hooks.session.iter() {
                    if let Some(answer) = hook.before_tree(&input, cancel).await {
                        let stop = answer.cancel;
                        last = Some(answer);
                        if stop {
                            break;
                        }
                    }
                }
                last
            })
            .await;
        if answer.as_ref().is_some_and(|answer| answer.cancel) {
            bail!("an extension cancelled the move");
        }
        // The caller's hold on the chat does not cover what a hook asks the chat to do.
        if self.turn_running() || self.leaf_id() != old_leaf_id {
            bail!("the session changed while an extension handled the move, so nothing was moved");
        }
        Ok(answer)
    }

    /// `/tree` to `id` with a branch summary. The branch the move leaves is summarised first, and the
    /// summary is written as a `branch_summary` entry at the new leaf. A cancelled summary moves
    /// nothing. A `session_before_tree` answer may supply the summary, change the instructions or
    /// label the entry. pi `navigateTree` (agent-session.ts:4128-4181@746d995).
    pub async fn navigate_summarized(
        &self,
        id: &str,
        instructions: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Navigated, TreeError> {
        let (target, editor_text) = self.move_target(id)?;
        let answer = self.before_tree(id, target.as_deref(), true, instructions, cancel).await;
        if cancel.is_cancelled() {
            return Err(TreeError::Cancelled);
        }
        let (given, custom, replace, label) = match answer? {
            Some(answer) => (
                answer.summary,
                answer.custom_instructions,
                answer.replace_instructions == Some(true),
                answer.label,
            ),
            None => (None, None, false, None),
        };
        let (summary, details, usage) = match given {
            Some(given) => (given.summary, given.details, given.usage),
            None => {
                let instructions = custom.as_deref().or(instructions);
                self.summarise_abandoned(target.as_deref(), instructions, replace, cancel).await?
            }
        };
        // A summary whose run was cancelled is dropped, as pi throws before it appends.
        if cancel.is_cancelled() {
            return Err(TreeError::Cancelled);
        }
        self.move_leaf(target.as_deref(), Some(&summary), details, usage)?;
        if let Some(label) = label
            && let Some(entry) = self.leaf_id()
        {
            self.set_label(&entry, Some(&label))?;
        }
        Ok(Navigated { editor_text })
    }

    /// The summary, its details and its usage for the branch a move to `target` leaves, from the
    /// model. With `replace`, `instructions` stand in place of the summary prompt.
    async fn summarise_abandoned(
        &self,
        target: Option<&str>,
        instructions: Option<&str>,
        replace: bool,
        cancel: &CancellationToken,
    ) -> Result<(String, Option<serde_json::Value>, Option<Usage>), TreeError> {
        let turn = self.next_turn.borrow().clone();
        let from_id = self.session.borrow().leaf_id().map(str::to_owned);
        let budget =
            branch_summary::token_budget(self.context_window(), turn.branch_summary.reserve_tokens);
        let replacement = instructions.filter(|_| replace);
        let prepared = {
            let session = self.session.borrow();
            let abandoned = branch_summary::abandoned(&session, session.leaf_id(), target)?;
            branch_summary::prepare(
                &abandoned,
                budget,
                instructions.filter(|_| !replace),
                &self.limits,
                Some(self.bash_run_context_bytes()),
            )
        };
        Ok(match prepared {
            None => (branch_summary::NO_CONTENT.to_owned(), None, None),
            Some(branch_summary::Prepared { mut prompt, file_ops }) => {
                if let Some(replacement) = replacement {
                    prompt.truncate(prompt.len() - branch_summary::baked_prompt().len());
                    prompt.push_str(replacement);
                }
                let mut route = self.summary_route();
                let spend = self.spend_gate()?;
                let outcome = loop {
                    let mut calls = Vec::new();
                    let request = self.summary_request(&route, self.thinking.get(), turn.options, &spend);
                    let outcome = compaction::complete(
                        "Branch summarization",
                        prompt.clone(),
                        compaction::OutputCap {
                            tokens: turn.branch_summary.max_tokens,
                            setting: "branchSummary.maxTokens",
                        },
                        Purpose::Compaction,
                        &request,
                        &mut calls,
                        cancel,
                    )
                    .await;
                    self.record_summary_calls(&route, &mut calls)?;
                    match outcome {
                        Err(error) if route.failover(&error) => continue,
                        outcome => break outcome,
                    }
                };
                // The attempt's `call` entries took the leaf. Put it back so the summary's `fromId` is the
                // entry this branch leaves, and a cancelled or failed summary leaves the leaf where it was.
                {
                    let mut session = self.session.borrow_mut();
                    match from_id.as_deref() {
                        Some(id) => session.branch(id)?,
                        None => session.reset_leaf(),
                    }
                }
                match outcome {
                    Ok((text, usage)) => {
                        let (summary, details) = branch_summary::finish(&text, &file_ops);
                        let details = serde_json::to_value(details).map_err(anyhow::Error::from)?;
                        (summary, Some(details), Some(usage))
                    }
                    Err(_) if cancel.is_cancelled() => return Err(TreeError::Cancelled),
                    Err(error) => return Err(error.into()),
                }
            }
        })
    }

    /// The `[branchSummary]` settings, which `/tree` reads to decide whether to ask for a summary.
    pub fn branch_summary_settings(&self) -> BranchSummarySettings {
        self.next_turn.borrow().branch_summary.clone()
    }

    /// Where a move to `id` lands, and the text a user message brings back for the input box. A user
    /// message moves to its parent, or before the first entry. pi `navigateTree`
    /// (agent-session.ts:4117-4127@746d995).
    pub(super) fn move_target(&self, id: &str) -> Result<(Option<String>, Option<String>)> {
        let session = self.session.borrow();
        let Some(entry) = session.entry(id)? else {
            bail!("Entry {id} not found");
        };
        Ok(match &*entry {
            SessionEntry::Message(message) => match &message.message {
                Message::User(user) => (
                    message.parent_id.clone(),
                    Some(crate::own_text(&user_message_text(&user.content)).to_owned()),
                ),
                Message::Custom(custom) => (
                    message.parent_id.clone(),
                    Some(user_message_text(&custom.content)),
                ),
                _ => (Some(id.to_owned()), None),
            },
            _ => (Some(id.to_owned()), None),
        })
    }

    /// Moves the leaf to `target`, where `None` is before the first entry. With `summary`, the summary
    /// is written as a `branch_summary` entry at the new leaf. Without one, a `custom` entry of type
    /// `tree_move` is appended under the chosen leaf so the move survives a reopen. The agent then
    /// runs the branch that ends there, at the thinking level that branch recorded.
    pub(super) fn move_leaf(
        &self,
        target: Option<&str>,
        summary: Option<&str>,
        details: Option<serde_json::Value>,
        usage: Option<Usage>,
    ) -> Result<()> {
        let mut session = self.session.borrow_mut();
        match (target, summary) {
            (target, Some(summary)) => {
                session.branch_with_summary(target, summary, details, usage)?;
            }
            (Some(leaf), None) => session.move_and_mark(Some(leaf), TREE_MOVE, leaf)?,
            (None, None) => session.move_and_mark(None, TREE_MOVE, "root")?,
        }
        let context = session.build_session_context(Some(self.bash_run_context_bytes()))?;
        self.agent.replace_messages(context.messages)?;
        let level = context
            .thinking_level
            .as_deref()
            .and_then(ThinkingLevel::from_name);
        if let Some(level) = level {
            self.asked.set(level);
            self.apply_thinking_level(level);
        }
        Ok(())
    }

    /// Compacts the transcript when the last reply's context is past the window less the reserve.
    /// pi `_checkCompaction` case 3 (agent-session.ts:2972-3109). `skip_aborted` is pi's
    /// `skipAbortedCheck`: the check before a run counts an aborted reply, the check after a run
    /// does not. A failed compaction comes back as `Some`; it never fails the run. A compaction the
    /// user cancelled comes back as `None`, as pi's aborted `compaction_end` carries no error.
    /// This is the threshold check only. The overflow recovery in `send` forces its own compaction
    /// and does not come through here.
    pub(super) async fn compact_if_needed(
        &self,
        cancel: &CancellationToken,
        skip_aborted: bool,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Option<CompactionFailed> {
        // The transcript is lent for the synchronous checks only; no borrow is held across the await.
        let fixed = self.measured_fixed();
        let due = self.agent.with_messages(|messages| -> Result<bool, CompactionFailed> {
            let Some(last) = messages.iter().rev().find_map(|message| match message {
                Message::Assistant(reply) => Some(reply),
                _ => None,
            }) else {
                return Ok(false);
            };
            if skip_aborted && matches!(last.stop_reason, StopReason::Aborted) {
                return Ok(false);
            }
            let Some(window) = self.context_window() else {
                return Ok(false);
            };
            // A reply from before the latest compaction carries usage for the old, larger context.
            let compacted_at = self.latest_compaction_at().map_err(|error| CompactionFailed(format!("{error:#}")))?;
            if compacted_at.is_some_and(|at| last.timestamp <= at) {
                return Ok(false);
            }
            let tokens_after = self.latest_compaction_tokens_after().map_err(|error| CompactionFailed(format!("{error:#}")))?;
            Ok(compaction_due(
                messages,
                window,
                compacted_at,
                tokens_after,
                fixed,
                &self.limits,
                &self.threshold_settings(),
            ))
        });
        match due {
            Ok(true) => {}
            Ok(false) => return None,
            Err(failed) => return Some(failed),
        }
        match self.compact_automatic(cancel, on_event).await {
            Ok(_) => None,
            Err(CompactError::Failed(reason)) if !cancel.is_cancelled() => {
                Some(CompactionFailed(reason))
            }
            Err(_) => None,
        }
    }

    /// The check the loop asks before each request of a run: whether the run's context is past the
    /// threshold. It sets `due` on a yes, which is how the run's owner learns the run stopped for it.
    pub(super) fn mid_run_check(&self, due: &Rc<Cell<bool>>) -> Result<frank_agent::agent::ContextCheck> {
        let window = self.context_window();
        let compacted_at = self.latest_compaction_at()?;
        let tokens_after = self.latest_compaction_tokens_after()?;
        let settings = self.threshold_settings();
        let limits = self.limits;
        let fixed = self.measured_fixed();
        let due = Rc::clone(due);
        Ok(Rc::new(move |messages: &[Message]| {
            let hit = window.is_some_and(|window| {
                compaction_due(
                    messages,
                    window,
                    compacted_at,
                    tokens_after,
                    fixed,
                    &limits,
                    &settings,
                )
            });
            due.set(hit);
            hit
        }))
    }

    /// The token budget a tool result is checked against for a run: the context estimate when a tool
    /// batch starts, the model window and the estimate's units. `None` when the row declares no
    /// context window.
    pub(super) fn output_budget_check(&self) -> Result<frank_agent::agent::OutputBudgetCheck> {
        let window = self.context_window();
        let compacted_at = self.latest_compaction_at()?;
        let limits = self.limits;
        let chars_per_token = limits.chars_per_token;
        let image_chars = limits.image_chars;
        Ok(Rc::new(move |messages: &[Message]| {
            Some(frank_agent::large_output::OutputBudget {
                used_tokens: compaction::estimate_context_tokens(messages, &limits, compacted_at),
                window_tokens: window?,
                chars_per_token,
                image_chars,
            })
        }))
    }

    /// The chat's note when the fixed context alone is past the threshold after a compaction, which
    /// stops automatic compaction (`fixed_over_band`). `None` otherwise.
    pub(super) fn fixed_context_note(&self) -> Result<Option<String>> {
        let Some(window) = self.context_window() else {
            return Ok(None);
        };
        let compacted_at = self.latest_compaction_at()?;
        let settings = self.threshold_settings();
        let fixed = self.measured_fixed();
        Ok(self.agent.with_messages(|_messages| {
            if !fixed_over_band(fixed, window, compacted_at, &settings) {
                return None;
            }
            Some(format!(
                "frank: warning: the fixed context (the system prompt and tool schemas) is about {fixed} tokens, past the compaction threshold, so a compaction cannot bring the context under it. Automatic compaction stays off until it shrinks."
            ))
        }))
    }

    /// Says the fixed-context note once per chat: it is written to the session and sent to the chat as an
    /// event, unless the branch already holds one in force (`record_fixed_note`). The note is written
    /// before it is sent, so a failed write is an error and the chat shows nothing that is not in the file.
    pub(super) fn say_fixed_context(&self, on_event: &mut dyn FnMut(AgentEvent)) -> Result<()> {
        let Some(note) = self.fixed_context_note()? else {
            return Ok(());
        };
        if !self.session.borrow_mut().record_fixed_note(&note)? {
            return Ok(());
        }
        on_event(AgentEvent::FixedContextNote { note });
        Ok(())
    }

    /// The turn's compaction settings with the token lines that apply to this session: the catalog
    /// row's, and for a lane the lane line too. One place, so the automatic check and the manual
    /// `/compact` cut measure the same line.
    fn settings_with_lines(&self) -> CompactionSettings {
        let settings = self.next_turn.borrow().compaction.clone();
        let lane = self
            .lane_seat()
            .and_then(|_| compaction::lane_line(&settings, self.seat_threshold_tokens));
        compaction::with_threshold_tokens(&settings, self.row.borrow().compaction_threshold_tokens, lane)
    }

    /// The compaction settings the threshold checks read: the turn's, with the token lines and the
    /// automatic switch.
    fn threshold_settings(&self) -> CompactionSettings {
        let mut settings = self.settings_with_lines();
        settings.enabled = self.auto_compaction_enabled();
        settings
    }

    /// The settings a compaction cuts and summarises with: `settings_with_lines`, fitted under this window's trigger.
    fn cut_settings(&self) -> CompactionSettings {
        compaction::fit_to_window(&self.settings_with_lines(), self.context_window())
    }

    /// Prunes old tool results in the live transcript, and keeps the result only when that alone
    /// brings the context under the threshold and frees at least `compaction.pruneMinPercent` of
    /// it: a smaller prune writes the whole prompt to the cache again for little room. What a kept
    /// prune changed is written to the session, so a rebuild of the context changes the same; the
    /// full results stay in the file.
    fn prune_alone(&self) -> Result<bool, CompactError> {
        let settings = self.threshold_settings();
        if !settings.prune_tool_results {
            return Ok(false);
        }
        let Some(window) = self.context_window() else {
            return Ok(false);
        };
        let before = self.agent.with_messages(<[Message]>::to_vec);
        let mut after = before.clone();
        if frank_session::session::prune::prune_tool_results(&mut after, &settings) == 0 {
            return Ok(false);
        }
        let results = changed_results(&before, &after);
        // A reply's provider usage counts the results as they were, so take off what was freed
        // ahead of it. The threshold checks then see the smaller context before the next reply.
        let mut freed = 0u64;
        let mut replies = Vec::new();
        for (old, new) in before.iter().zip(&after) {
            if let Message::Assistant(reply) = new {
                let tokens = compaction::calculate_context_tokens(&reply.usage);
                if freed > 0 && tokens > 0 {
                    replies.push(ReducedReply {
                        message_timestamp: reply.timestamp,
                        total_tokens: tokens.saturating_sub(freed).max(1),
                    });
                }
            } else {
                freed += compaction::sum_estimates(std::slice::from_ref(old), &self.limits)
                    .saturating_sub(compaction::sum_estimates(std::slice::from_ref(new), &self.limits));
            }
        }
        apply_tool_result_prunes(&mut after, [], &replies);
        let compacted_at = self.latest_compaction_at()?;
        let tokens_before = compaction::estimate_context_tokens(&before, &self.limits, compacted_at);
        let tokens = compaction::estimate_context_tokens(&after, &self.limits, compacted_at);
        let freed_little = tokens_before.saturating_sub(tokens).saturating_mul(100)
            < tokens_before.saturating_mul(settings.prune_min_percent);
        if freed_little || compaction::past_threshold(tokens, window, &settings) {
            return Ok(false);
        }
        self.session.borrow_mut().append_tool_result_prune(results, replies)?;
        self.agent.replace_messages(after)?;
        Ok(true)
    }

    /// The automatic compaction, which emits the landed event. When pruning alone brings the context
    /// under the threshold, it makes no summary and emits nothing. `Ok(false)` when there was
    /// nothing to summarise.
    pub(super) async fn compact_automatic(
        &self,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<bool, CompactError> {
        if self.prune_alone()? {
            return Ok(true);
        }
        match self
            .run_compaction(None, cancel, true, None, true, on_event)
            .await?
        {
            Some(landed) => {
                on_event(landed.event());
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Compacts the session now, as pi's `/compact` does (agent-session.ts:2789), and returns the
    /// tokens the summary replaced. `instructions` is the focus the summary keeps, and blank counts
    /// as none. This deviates from pi: it does not abort a running reply first, because a chat runs
    /// commands only when idle. The error says why no summary was made: `Nothing` or `Already`, a
    /// `Cancelled`, or a `Failed` with the underlying error's text.
    pub async fn compact(&self, instructions: Option<&str>, cancel: &CancellationToken) -> Result<CompactOutcome, CompactError> {
        let instructions = instructions.filter(|text| !text.trim().is_empty());
        let must_cut = self.over_threshold()?;
        let Some(landed) = self
            .run_compaction(instructions, cancel, must_cut, None, false, &mut |_| {})
            .await?
        else {
            let session = self.session.borrow();
            let owned = session.compaction_branch()?;
            let branch: Vec<&SessionEntry> = owned.iter().map(AsRef::as_ref).collect();
            // Over the threshold a nothing-to-compact is a failure: the context must compact. Its text
            // is not the bare reason, so the daemon client reads it back as a failure, not a notice.
            return Err(match refusal(
                &branch,
                &self.cut_settings(),
                &self.limits,
                Some(self.bash_run_context_bytes()),
            ) {
                CompactError::Nothing(reason) if must_cut => CompactError::Failed(format!(
                    "{reason}; the context is over the compaction threshold, so it must compact"
                )),
                refused => refused,
            });
        };
        Ok(CompactOutcome {
            summary: landed.summary,
            first_kept_entry_id: landed.first_kept_entry_id,
            tokens_before: landed.tokens_before,
            tokens_after: landed.tokens_after,
        })
    }

    /// Generates a handoff document, writes it as a note file in `handoff.dir`, and commits it as an
    /// in-place handoff compaction entry. A note over `handoff.maxTokens` is refused before any write.
    pub async fn handoff(&self, instructions: Option<&str>, cancel: &CancellationToken) -> Result<HandoffOutcome, CompactError> {
        let turn = self.next_turn.borrow().clone();
        let max_tokens = turn.handoff.max_tokens;
        let limit = (max_tokens > 0)
            .then(|| HANDOFF_LIMIT_PROMPT.replace("{max_tokens}", &max_tokens.to_string()));
        let focus = match (instructions.filter(|text| !text.trim().is_empty()), limit) {
            (Some(text), Some(limit)) => Some(format!("{text}\n{limit}")),
            (Some(text), None) => Some(text.to_owned()),
            (None, limit) => limit,
        };
        let preparation = {
            let session = self.session.borrow();
            let owned = session.compaction_branch()?;
            let branch: Vec<&SessionEntry> = owned.iter().map(AsRef::as_ref).collect();
            let settings = self.cut_settings();
            let cap = Some(self.bash_run_context_bytes());
            match compaction::prepare(&branch, &settings, &self.limits, true, cap) {
                Some(preparation) => preparation,
                None => return Err(refusal(&branch, &settings, &self.limits, cap)),
            }
        };
        let mut route = self.summary_route();
        let spend = self.spend_gate()?;
        let outcome = loop {
            let mut calls = Vec::new();
            let request = self.summary_request(&route, self.thinking.get(), turn.options, &spend);
            let outcome = compaction::handoff(
                preparation.clone(),
                &request,
                &self.cut_settings(),
                &self.limits,
                focus.as_deref(),
                cancel,
                &mut calls,
            )
            .await;
            self.record_summary_calls(&route, &mut calls)?;
            match outcome {
                Err(error) if route.failover(&error) => continue,
                outcome => break outcome,
            }
        };
        let handoff = match outcome {
            Ok(handoff) => handoff,
            Err(_) if cancel.is_cancelled() => return Err(CompactError::Cancelled),
            Err(error) => return Err(error.into()),
        };
        if cancel.is_cancelled() {
            return Err(CompactError::Cancelled);
        }
        let note_tokens = count_tokens_exact(&handoff.summary) as u64;
        if max_tokens > 0 && note_tokens > max_tokens {
            return Err(CompactError::Failed(format!(
                "the note is {note_tokens} tokens, over handoff.maxTokens ({max_tokens}); nothing was written"
            )));
        }
        let details = serde_json::to_value(&handoff.details)
            .map_err(|error| CompactError::Failed(error.to_string()))?;
        self.session.borrow_mut().append_handoff(
            &handoff.summary,
            Some(&handoff.first_kept_entry_id),
            handoff.tokens_before,
            Some(details),
            Some(handoff.usage),
            self.carried_notes()?,
        )?;
        // The live transcript follows the session file before anything else can fail.
        let messages = self
            .session
            .borrow()
            .build_session_context(Some(self.bash_run_context_bytes()))?
            .messages;
        self.agent.replace_messages(messages)?;
        // The note is written once the handoff entry has landed, so a note on disk always belongs to a
        // session that handed off. Its directory is the one the next session loads from.
        let session_id = self.session.borrow().header().id.clone();
        let note_path = self
            .shared
            .generation()
            .setup
            .handoff_dir()
            .and_then(|dir| Ok(handoff_note::write(&dir, &session_id, &handoff.summary)?))
            .map_err(|error| {
                CompactError::Failed(format!(
                    "the handoff is saved in the session and this chat continues from it, but the note file could not be written: {error:#}"
                ))
            })?;
        Ok(HandoffOutcome {
            note_path,
            note_tokens,
            tokens_before: handoff.tokens_before,
        })
    }

    /// The words a compaction or a handoff carries after its summary: the open todo items, then the
    /// running work. The compaction notice and a handoff's entry both read this one join.
    fn carried_notes(&self) -> Result<Option<String>> {
        let todo = self.todo_note()?;
        let running = self.running_note()?;
        Ok([todo, running]
            .into_iter()
            .flatten()
            .reduce(|todo, running| format!("{todo}\n\n{running}")))
    }

    /// The harness's list of the agents and background commands still running, in the words the
    /// running-work note uses. `None` when nothing runs; it does not depend on `todo.reminders` or on
    /// the model being able to call `todo`.
    fn running_note(&self) -> Result<Option<String>> {
        let lines = self.running_note_lines();
        if lines.is_empty() {
            return Ok(None);
        }
        let texts = self.shared.generation().setup.prompt_texts()?;
        Ok(Some(fill(
            texts.get(crate::prompt::Text::RunningCompactionNote).trim_end(),
            &[("count", &lines.len().to_string()), ("list", &lines.join("\n"))],
        )))
    }

    /// The open todo items to restate after a compaction. `None` when none is open, the model
    /// cannot call `todo`, or `todo.reminders` is off (a print run counts as off).
    fn todo_note(&self) -> Result<Option<String>> {
        if !self.todo_reminders || !self.can_call(frank_tools::todo::NAME.as_str()) {
            return Ok(None);
        }
        let texts = self.shared.generation().setup.prompt_texts()?;
        Ok(crate::todo_reminder::compaction_note(
            &self.todo,
            texts.get(crate::prompt::Text::TodoCompactionNote),
        ))
    }

    /// Whether the live context is past the threshold, measured as the automatic check measures it.
    /// A manual `/compact` on a session under the threshold keeps the keep-budget cut.
    fn over_threshold(&self) -> Result<bool> {
        let Some(window) = self.context_window() else {
            return Ok(false);
        };
        let compacted_at = self.latest_compaction_at()?;
        let tokens = compaction::estimate_context_tokens(
            &self.agent.state().messages,
            &self.limits,
            compacted_at,
        );
        let settings = self.settings_with_lines();
        Ok(compaction::past_threshold(tokens, window, &settings))
    }

    /// The time of the newest compaction entry on the branch, in milliseconds.
    fn latest_compaction_at(&self) -> Result<Option<u64>> {
        self.session.borrow().latest_compaction_millis()
    }

    /// The plan rows the model still holds: those of the last plan round, while its message is in
    /// the live context and no summary has landed since. `None` after a load, a summary or a rewind.
    pub fn plan_shown(&self) -> Option<crate::plan::PlanRows> {
        let shown = self.plan_shown.borrow();
        let shown = shown.as_ref()?;
        let summary = match self.latest_compaction_at() {
            Ok(summary) => summary,
            Err(error) => {
                eprintln!("frank: plan rows not trusted, the last summary is not read: {error:#}");
                return None;
            }
        };
        let held = summary == shown.compacted_at
            && self.agent.state().messages.iter().any(|message| {
                matches!(message, Message::Custom(custom)
                    if custom.custom_type == frank_types::ASK_ROUND_TYPE && custom.timestamp == shown.sent_at)
            });
        held.then(|| shown.rows.clone())
    }

    /// Puts the whole list back into the round about to run when its changes-only block has lost
    /// the list it builds on, then records what the model is shown.
    pub(crate) fn note_plan_round(&self, messages: &mut [Message]) -> Result<()> {
        let Some(block) = self.plan_sending.borrow_mut().take() else {
            return Ok(());
        };
        let Some(round) = messages.iter_mut().find_map(|message| match message {
            Message::Custom(custom) if custom.custom_type == frank_types::ASK_ROUND_TYPE => Some(custom),
            _ => None,
        }) else {
            return Ok(());
        };
        if let Some(full) = &block.full
            && self.plan_shown().is_none()
            && let UserMessageContent::Text(text) = &mut round.content
        {
            *text = if text.contains(&block.text) {
                text.replacen(&block.text, full, 1)
            } else {
                format!("{text}\n\n{full}")
            };
        }
        *self.plan_shown.borrow_mut() = Some(PlanShown {
            rows: block.rows,
            sent_at: round.timestamp,
            compacted_at: self.latest_compaction_at()?,
        });
        Ok(())
    }

    /// The id of the branch's newest entry, the marker an idle compaction records for the state it
    /// ran on. Call records are skipped: a failed compaction writes one, and counting it would make the
    /// failed attempt look like a new state to retry. `None` when the newest entry is a compaction
    /// (nothing has come since it) or the chat is a lane's, which idle compaction never touches.
    pub fn idle_compaction_marker(&self) -> Result<Option<String>> {
        let session = self.session.borrow();
        if session.header().is_lane() {
            return Ok(None);
        }
        let branch = session.compaction_branch()?;
        Ok(match branch.iter().rev().map(|entry| &**entry).find(|entry| !matches!(entry, SessionEntry::Call(_))) {
            Some(SessionEntry::Compaction(_)) | None => None,
            Some(entry) => Some(entry.id().to_owned()),
        })
    }

    /// The context size an idle compaction checks against `compaction.idleThresholdTokens`, measured
    /// as the automatic check measures it.
    pub fn idle_context_tokens(&self) -> Result<u64> {
        let compacted_at = self.latest_compaction_at()?;
        Ok(self.agent.with_messages(|messages| {
            compaction::estimate_context_tokens(messages, &self.limits, compacted_at)
        }))
    }

    /// `tokens_after` of that entry, when the file recorded one.
    fn latest_compaction_tokens_after(&self) -> Result<Option<u64>> {
        self.session.borrow().latest_compaction_tokens_after()
    }

    /// Summarises the older turns into a compaction entry, then rebuilds the transcript from the
    /// session. Returns the tokens the summary replaced, or `None` when there is nothing to
    /// summarise. pi `compact` (agent-session.ts:2789) and `_runAutoCompaction`
    /// (agent-session.ts:3122-3268) share this path; the auto path passes no instructions. A cancel
    /// comes back as `Cancelled`, and any other failure as `Failed`. `must_cut` is set when the
    /// context is past the threshold, so the cut makes progress even when the keep budget cannot be
    /// filled (see `compaction::prepare`). `method` marks the summary as a handoff, which
    /// `new_context` asks for and nothing else writes. `automatic` is set when no one asked for this
    /// compaction: its rate-limited summary call moves to another account or step at once, and is
    /// waited out under `retry.*` only when there is none, and
    /// a summary the provider still refuses for quota or rate limit is written extractively, so the
    /// context does not grow past the window. The session borrow ends before the summary
    /// call awaits, because `send`'s event closure borrows the session too.
    pub(super) async fn run_compaction(
        &self,
        instructions: Option<&str>,
        cancel: &CancellationToken,
        must_cut: bool,
        method: Option<CompactionMethod>,
        automatic: bool,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<Landed>, CompactError> {
        let turn = self.next_turn.borrow().clone();
        let prepared = {
            let session = self.session.borrow();
            let owned = session.compaction_branch()?;
            let branch: Vec<&SessionEntry> = owned.iter().map(AsRef::as_ref).collect();
            compaction::prepare(
                &branch,
                &self.cut_settings(),
                &self.limits,
                must_cut,
                Some(self.bash_run_context_bytes()),
            )
        };
        let Some(preparation) = prepared else {
            return Ok(None);
        };
        // The summary call emits no events of its own, so the start says a compaction is running.
        // Extensions are told here and at the landing below, not by the callers: `on_event` reaches
        // only the client, and a manual compaction passes one that drops everything.
        self.registry.emit_event(&self.root, &AgentEvent::CompactionStart);
        on_event(AgentEvent::CompactionStart);
        let handoff = method.as_ref().is_some_and(CompactionMethod::is_handoff);
        // Where the chat's turns went, before a failed summary call moves the route they share.
        let turn_route = self.summary_route();
        let mut route = self.compaction_route(&turn.compaction, handoff)?;
        let spend = self.spend_gate()?;
        let mut retry = self.shared.generation().settings().get::<RetrySettings>().policy();
        if let Some(enabled) = turn.runtime.auto_retry {
            retry.enabled = enabled;
        }
        let level = if turn.compaction.summary == "extractive" || (handoff && self.lane_seat().is_some()) {
            self.thinking.get()
        } else {
            let asked = self.summary_thinking_level(&turn.compaction.summary_thinking);
            // A lane's summary follows `compaction.summaryThinking`, never more thinking than the
            // lane's own level. A root chat keeps the setting as it is.
            if self.lane_seat().is_some() {
                let own = self.thinking.get();
                if asked.rank() > own.rank() { own } else { asked }
            } else {
                asked
            }
        };
        // A route that has sent no turn yet, or the summary model's own, holds the default cap.
        route
            .route
            .borrow_mut()
            .limit_wait(std::time::Duration::from_millis(retry.max_delay_ms));
        // Rate-limit waits this summary has made, across its routes, as a turn's model call counts them.
        let mut parks = 0;
        // Whether the summary model left behind for the chat's own was refused for a limit.
        let mut limit_refused = false;
        let running = Compacting::start(&self.next_turn);
        let outcome = loop {
            let mut calls = Vec::new();
            // Asked again for each attempt: a wait may outlive the cache, and a failover leaves its account.
            let chat = if handoff {
                Err("a handoff note has no in-chat route")
            } else if turn.compaction.summary != "llm" {
                Err("compaction.summary is not llm")
            } else if !route.shares_cache_with(&turn_route) {
                Err("the summary route differs from the chat's route")
            } else {
                self.cached_chat_request(&preparation, &route, level, turn.options, cancel).await?
            };
            let request = self.summary_request(&route, level, turn.options, &spend);
            let outcome = compaction::compact(
                preparation.clone(),
                &request,
                &self.cut_settings(),
                &self.limits,
                instructions,
                chat,
                cancel,
                &mut calls,
            )
            .await;
            self.record_summary_calls(&route, &mut calls)?;
            let mut error = match outcome {
                Err(error) => error,
                outcome => break outcome,
            };
            // As a turn's call settles it, before anything reads the failure: a limit over the cap with
            // no account or step left to take it is final, for an asked compaction too.
            if let Some(failure) = error.downcast_mut::<ProviderError>() {
                route.route.borrow_mut().settle_limit(failure);
            }
            if route.failover(&error) {
                continue;
            }
            let limited = error
                .downcast_ref::<ProviderError>()
                .filter(|failure| automatic && failure.code == FailureCode::RateLimited);
            // A stated wait longer than one retry delay is not sat out: the chat's own model or the
            // extractive summary below takes over at once.
            let can_retry = limited.is_some_and(|failure| {
                failure.is_retryable()
                    && failure.retry_after.is_none_or(|wait| wait.as_millis() <= u128::from(retry.max_delay_ms))
                    && retry.allows(parks + 1)
                    && retry.allows_episode(parks)
            });
            if let Some(failure) = limited
                && route.failover_rate_limited(failure, !can_retry)
            {
                continue;
            }
            if !can_retry {
                // A configured summary model that has failed for good hands the summary to the chat's
                // own model, once. An unconfigured summary and a handoff run on the chat's live route.
                // A cancel and a spent day cap end it here; the cancel is read after the await.
                if !Rc::ptr_eq(&route.route, &self.route)
                    && !route.same_model(&turn_route)
                    && spend.refusal().await.is_none()
                    && !cancel.is_cancelled()
                {
                    let why = format!("{} failed: {error:#}", route.row.model.key());
                    if let Some(own) = self.own_model_route(&turn_route, &why) {
                        own.route
                            .borrow_mut()
                            .limit_wait(std::time::Duration::from_millis(retry.max_delay_ms));
                        limit_refused = is_limit(&error);
                        route = own;
                        parks = 0;
                        continue;
                    }
                }
                break Err(error);
            }
            parks += 1;
            let delay = delay_before(&retry, parks, limited.and_then(|failure| failure.retry_after));
            let cancelled = tokio::select! {
                () = tokio::time::sleep(delay) => false,
                () = cancel.cancelled() => true,
            };
            if cancelled {
                break Err(error);
            }
            // The account waited for may be another one of the step that is free again first.
            route.route.borrow_mut().repick();
            route.take_current();
        };
        // The notice an extractive summary written in place of a refused one is told with.
        let mut fallback_note = None;
        let outcome = match outcome {
            Err(error) if automatic && !cancel.is_cancelled() && (limit_refused || is_limit(&error)) => {
                fallback_note = Some(format!(
                    "frank: warning: provider {} refused the compaction summary call, so an extractive summary was written instead: {error:#}",
                    route.row.model.provider
                ));
                let mut settings = self.cut_settings();
                settings.summary = "extractive".to_owned();
                // The extractive summary makes no model call, so `calls` stays empty.
                let mut calls = Vec::new();
                let request = self.summary_request(&route, level, turn.options, &spend);
                compaction::compact(
                    preparation.clone(),
                    &request,
                    &settings,
                    &self.limits,
                    instructions,
                    Err("the extractive fallback makes no model call"),
                    cancel,
                    &mut calls,
                )
                .await
            }
            outcome => outcome,
        };
        drop(running);
        let compacted = match outcome {
            Ok(compacted) => compacted,
            Err(_) if cancel.is_cancelled() => return Err(CompactError::Cancelled),
            Err(error) => return Err(error.into()),
        };
        // A summary whose run was cancelled is dropped, as pi throws before it appends
        // (agent-session.ts:2868-2870).
        if cancel.is_cancelled() {
            return Err(CompactError::Cancelled);
        }
        let details = serde_json::to_value(&compacted.details)
            .map_err(|error| CompactError::Failed(error.to_string()))?;
        let cap = Some(self.bash_run_context_bytes());
        // The words that follow the summary: the warning on a written summary, then what carries over.
        let notice = [
            (!handoff).then(|| {
                // `all_roles` needs the session index; `sessionSearch` off leaves it out.
                let lookup =
                    self.can_call(LOOKUP_TOOL.as_str()) && self.session_search_scope().is_some();
                compaction_notice(lookup)
            }),
            self.carried_notes()?,
        ]
        .into_iter()
        .flatten()
        .reduce(|notice, todo| format!("{notice}\n\n{todo}"));
        // The residual keeps `tokens_after` on the provider-anchored scale; with no anchor
        // it is 0, the same char-based measure as `unanchored_tokens` on the due side.
        let fixed = compaction::fixed_context_tokens(&self.agent.state().messages, &self.limits, self.latest_compaction_at()?).unwrap_or(0);
        let tokens_after = fixed
            + compaction::sum_estimates(
                &self.session.borrow().context_after_compaction(
                    &compacted.summary,
                    Some(&compacted.first_kept_entry_id),
                    notice.as_deref(),
                    cap,
                )?,
                &self.limits,
            );
        let id = self.session.borrow_mut().append_compaction(
            &compacted.summary,
            Some(&compacted.first_kept_entry_id),
            compacted.tokens_before,
            Some(tokens_after),
            Some(details),
            Some(compacted.usage),
            method,
            notice,
        )?;
        let timestamp = self
            .session
            .borrow()
            .entry(&id)?
            .map(|entry| entry.timestamp().to_owned())
            .unwrap_or_default();
        let mut messages = self
            .session
            .borrow()
            .build_session_context(Some(self.bash_run_context_bytes()))?
            .messages;
        let full = turn.compaction.prune_tool_results.then(|| messages.clone());
        if frank_session::session::prune::prune_tool_results(&mut messages, &turn.compaction) > 0
            && let Some(full) = full
        {
            let results = changed_results(&full, &messages);
            self.session.borrow_mut().append_tool_result_prune(results, Vec::new())?;
        }
        self.agent.replace_messages(messages)?;
        // A memory pass that fails never fails the compaction: the summary has landed, and the
        // reason goes to the chat's warnings.
        // The turns this compaction folded into a summary are the ones the memory pass reads,
        // because the session no longer holds them.
        if let Err(error) = self.extract_memory(&preparation.to_summarize, cancel).await {
            self.warnings.borrow_mut().push(format!(
                "frank: warning: memory extraction failed: {error:#}"
            ));
        }
        // The summary has landed too, so a prompt that fails to refresh is a warning, not a failed
        // compaction. The cut may have dropped the instruction updates the model was told: they are sent again.
        self.reseed_delivered();
        if let Err(error) = self.refresh_prompt().await {
            self.warnings.borrow_mut().push(format!(
                "frank: warning: prompt refresh after compaction failed: {error:#}"
            ));
        }
        // Written after the prompt refresh, whose system prompt entry would reset it. A note entry
        // and its event reach print mode and every TUI, and stay through the redraw a compaction asks for.
        if let Some(note) = fallback_note {
            self.session.borrow_mut().append_fallback_note(&note)?;
            on_event(AgentEvent::FixedContextNote { note });
        }
        let landed = Landed {
            summary: compacted.summary,
            first_kept_entry_id: compacted.first_kept_entry_id,
            tokens_before: compacted.tokens_before,
            tokens_after,
            timestamp,
        };
        self.registry.emit_event(&self.root, &landed.event());
        Ok(Some(landed))
    }

    /// True when the agent holds the tool and the model is told of it, offered or mounted as a
    /// device. A resumed chat's stored list can name a tool this run does not hold, and a denied
    /// tool's stub is held but neither offered nor mounted.
    fn can_call(&self, name: &str) -> bool {
        self.agent.tool_names().iter().any(|held| held == name)
            && (self.agent.offered_list().iter().any(|tool| tool.name == name)
                || self.devices.borrow().get(name).is_some())
    }

    /// A compaction cuts the window the model reads. `Delivered::reseed` sets the baseline to the stored front plus
    /// the instruction updates the retained window still holds.
    fn reseed_delivered(&self) {
        if let Some(front) = self.session.borrow().frozen_prompt() {
            let messages = self.agent.state().messages;
            self.delivered.borrow_mut().reseed(&front, &messages);
        }
    }

    /// Rebuilds the prompt and the tool definitions the next request sends, from the instruction
    /// files, rules and memory as they read now, and stores the result when it changed. Only the
    /// prompt is refreshed: settings, MCP servers and extensions keep the state the chat holds. A
    /// summary changes none of them, and reloading them would re-read them at every compaction.
    pub(super) async fn refresh_prompt(&self) -> Result<()> {
        let generation = self.shared.generation();
        let mut warnings = Vec::new();
        let landed_base = self.lane_landed_base(&generation.setup, &mut warnings).await;
        let loaded_rules = super::setup_providers::read_rules(
            &generation,
            self.lane.as_ref().and_then(|lane| lane.seat.as_deref()),
        )
        .await?;
        let RunSurface { definitions, mut prompt, devices, browser, .. } = {
            let row = self.row.borrow();
            self.surface(&generation, &row, &mut warnings, None, landed_base, &loaded_rules)?
        };
        self.carry_devices(&devices, &definitions);
        // The build listed only the lazy tools in `definitions`. The extension and MCP devices the
        // agent keeps through `set_tools` get their lines back, in the order startup listed them.
        let kept: Vec<String> = self
            .agent
            .tool_names()
            .iter()
            .filter(|name| !definitions.iter().any(|built| built.tool.definition().name == **name))
            .filter_map(|name| devices.get(name))
            .map(|device| format!("- {} (device): {}", device.name(), device.summary()))
            .collect();
        let texts = crate::prompt::PromptTexts::load(&generation.setup.agent_dir, generation.setup.seed())?;
        crate::prompt::append_device_lines(&mut prompt, &kept, &texts);
        let (filter, _) = super::setup::tool_gate(&generation.setup, &self.overrides)?;
        let tools: Vec<Box<dyn AgentTool>> =
            definitions.into_iter().map(|definition| definition.tool).collect();
        let row = self.row.borrow().clone();
        let stored = self.session.borrow().frozen_prompt();
        let same_key = stored.is_some_and(|stored| stored.context_key == self.context_key(&generation, &row));
        if same_key && !self.tool_selection_moved(&tools, &filter) {
            // The key the front was built under still holds, and tool policy did not move: the front and its
            // tools stay as sent, and each change in the instructions reaches the model as an update.
            if !self.deliver_updates(&prompt)? {
                self.rebuild_pending.set(true);
            }
            self.warnings.borrow_mut().extend(warnings);
            return Ok(());
        }
        let delivered = super::chat::Delivered::of(&prompt);
        self.agent.set_tools(tools)?;
        self.browser_page.set(browser);
        *self.devices.borrow_mut() = devices;
        self.record_applied_flags();
        self.agent.set_system_prompt(prompt.render());
        *self.prompt.borrow_mut() = prompt;
        *self.delivered.borrow_mut() = delivered;
        self.warnings.borrow_mut().extend(warnings);
        self.freeze()
    }

    /// The route a summary call runs on: the current step, cloned so that no borrow of the route is
    /// held across the call's await.
    fn summary_route(&self) -> SummaryRoute {
        let route = self.route.borrow();
        let (row, account) = route.current();
        SummaryRoute {
            row: row.clone(),
            account: account.cloned(),
            // The summary runs on the route's current step, which a send stamps on its records.
            hop: u16::try_from(route.hop()).unwrap_or(u16::MAX),
            chain: self.chain.borrow().clone(),
            picked: route.steps[0].row.model.id.clone(),
            route: Rc::clone(&self.route),
        }
    }

    /// The route a compaction's `llm` summary runs on: `compaction.summaryModel` for a root chat,
    /// `compaction.laneSummaryModel` for a lane. Empty keeps it silent; a model that cannot route gives
    /// way to the chat's own, and one set beside a non-`llm` `compaction.summary` is refused. A lane's
    /// handoff keeps the session route, so `new_context` never switches model.
    fn compaction_route(&self, settings: &CompactionSettings, handoff: bool) -> Result<SummaryRoute, CompactError> {
        let session = self.summary_route();
        let (key, model) = match (self.lane_seat().is_some(), handoff) {
            (_, true) => ("", ""),
            (true, false) => ("compaction.laneSummaryModel", settings.lane_summary_model.as_str()),
            (false, false) => ("compaction.summaryModel", settings.summary_model.as_str()),
        };
        let Some(selector) = summary_model_selector(&settings.summary, model) else {
            if settings.summary != "llm" && !model.trim().is_empty() {
                return Err(CompactError::Failed(format!(
                    "{key} \"{}\" cannot take effect: compaction.summary is \"{}\", not \"llm\"; refusing another model.",
                    model.trim(), settings.summary
                )));
            }
            return Ok(session);
        };
        // A configured summary on the model the chat already runs on keeps that model and the chat's
        // current account on a summary-only route with no chain steps: it can be asked for in the chat's
        // own request and read its prompt cache, without following the chat's chain to another model or
        // moving the chat's route on failover.
        let generation = self.shared.generation();
        let configured = models::expand_alias(selector, &generation.settings().model_roles)
            .and_then(|model| generation.catalog.find(&model).ok())
            .map(|row| self.row_for_route(row));
        if configured.as_ref().is_some_and(|row| {
            row.model.provider == session.row.model.provider
                && row.model.id == session.row.model.id
                && row.model.api == session.row.model.api
        }) {
            let account = session.account.as_ref().map(|account| account.label.as_str());
            if let Ok(route) = self.summary_row_route(session.row.clone(), account) {
                return Ok(route);
            }
        }
        self.summary_model_route(selector).or_else(|error| {
            let why = format!("{key} \"{selector}\" unusable for the summary: {error:#}");
            self.own_model_route(&session, &why)
                .ok_or_else(|| CompactError::Failed(why))
        })
    }

    /// The chat's own model as a summary-only route, taken when the configured summary model failed
    /// for `why`: no chain steps, so the chat's route never moves. `None` when it cannot route either.
    fn own_model_route(&self, chat: &SummaryRoute, why: &str) -> Option<SummaryRoute> {
        let account = chat.account.as_ref().map(|account| account.label.as_str());
        let own = self.summary_row_route(chat.row.clone(), account).ok()?;
        emit_warning(&format!(
            "frank: compaction summary falls back to the chat's own model {}: {}",
            own.row.model.key(),
            why.replace(['\r', '\n'], " ")
        ));
        Some(own)
    }

    /// The route `selector` names, built the way `memory_route` builds one: the alias expands, the
    /// catalog finds the row, and the row routes through its accounts.
    fn summary_model_route(&self, selector: &str) -> Result<SummaryRoute> {
        let generation = self.shared.generation();
        let model = models::expand_alias(selector, &generation.settings().model_roles)
            .ok_or_else(|| anyhow!("the alias does not expand"))?;
        let row = self.row_for_route(generation.catalog.find(&model)?);
        self.summary_row_route(row, None)
    }

    /// A summary-only route on `row`, starting at `account` when given. It holds only this model's
    /// accounts, so a summary's failover never follows the chat's chain onto another model.
    fn summary_row_route(&self, row: ModelRow, account: Option<&str>) -> Result<SummaryRoute> {
        let generation = self.shared.generation();
        let route = accounts::route_for_row(
            &row,
            &self.accounts.borrow(),
            &self.agent_dir,
            account,
            self.cooldown,
            generation.disabled_providers(),
        )?;
        let (row, account) = route.current();
        let (row, account) = (row.clone(), account.cloned());
        Ok(SummaryRoute {
            picked: row.model.id.clone(),
            row,
            account,
            hop: 0,
            chain: None,
            route: Rc::new(RefCell::new(route)),
        })
    }

    /// The chat's own next request, for the summary of `preparation` on `route` at `level` to be asked for
    /// at its end, where the prompt cache of the chat's last turn holds all but the newest messages.
    /// `route` is where the chat's turns go. `None` when the summary would miss that cache: the newest reply is older than the
    /// cache lives, came from another model or ran at another thinking level, the row does not offer
    /// `level` as it is, fast mode is on, or `next_request_context` has no such request; each refusal is `Err`
    /// with its reason, which the summary's entry records. `Err` too when
    /// the request no longer holds all of the messages to summarise (`Preparation::held_by`), because the
    /// serialized prompt reads them whole from the session. Whether using it fits the window and costs less
    /// is `compaction::compact`'s to say.
    async fn cached_chat_request(
        &self,
        preparation: &compaction::Preparation,
        route: &SummaryRoute,
        level: ThinkingLevel,
        options: StreamOptions,
        cancel: &CancellationToken,
    ) -> Result<Result<compaction::ChatRequest, &'static str>, CompactError> {
        let Some(ttl_ms) = cache_ttl_ms(&route.row, route.account.as_ref(), options.cache.retention) else {
            return Ok(Err("the route keeps no prompt cache"));
        };
        if options.fast_mode {
            return Ok(Err("fast mode is on"));
        }
        if !supported_levels(&route.row).contains(&level) {
            return Ok(Err("the row does not offer the summary's thinking level"));
        }
        let compacted_at = self.latest_compaction_at()?;
        let counted = self.agent.with_messages(|messages| {
            let Some((reply, tokens, uncached)) = compaction::anchored_context(messages, &self.limits, compacted_at) else {
                return Err("no reply since the last compaction reports usage");
            };
            let model = &route.row.model;
            if now_ms().saturating_sub(reply.timestamp) >= ttl_ms {
                return Err("the newest reply is older than the cache");
            }
            if reply.thinking_level.as_deref() != Some(level.name()) {
                return Err("the newest reply ran at another thinking level");
            }
            if reply.provider != model.provider || reply.model != model.id || reply.api != model.api {
                return Err("the newest reply came from another model");
            }
            Ok((tokens, uncached))
        });
        let (tokens, uncached) = match counted {
            Ok(counts) => counts,
            Err(reason) => return Ok(Err(reason)),
        };
        // A request hook that shapes the context may ask the chat for something, as in a turn.
        let context = match self.while_serving(self.agent.next_request_context(cancel)).await {
            Ok(context) => context,
            Err(reason) => return Ok(Err(reason)),
        };
        if !preparation.held_by(&context.messages, &self.limits) {
            return Ok(Err("the request does not hold every message to summarise"));
        }
        Ok(Ok(compaction::ChatRequest {
            context,
            options,
            tokens,
            uncached,
        }))
    }

    /// The request a summary call sends on `route` at `level`, with the turn's options and the spend gate.
    fn summary_request<'a>(&'a self, route: &'a SummaryRoute, level: ThinkingLevel, options: StreamOptions, spend: &'a SpendGate) -> compaction::SummaryRequest<'a> {
        compaction::SummaryRequest {
            endpoint: Endpoint {
                row: &route.row,
                account: route.account.as_ref(),
            },
            level,
            system: compaction::SUMMARY_SYSTEM,
            json_object: false,
            idle: options.idle,
            stream_event_max_bytes: options.stream_event_max_bytes,
            thinking: options.thinking,
            limits: &self.limits,
            spend,
            lane: self.lane_id.borrow().clone(),
            inflight: self.inflight.borrow().clone(),
        }
    }

    /// Stamps a summary's calls with the route's chain and step, then records them. A failed summary
    /// still spent its sends, and each one is recorded.
    fn record_summary_calls(&self, route: &SummaryRoute, calls: &mut [Call]) -> anyhow::Result<()> {
        // A chain-less route is hop 0 of a one-element chain named by its picked model, as a send stamps it.
        let chain = route.chain.clone().unwrap_or_else(|| route.picked.clone());
        for call in calls.iter_mut() {
            let stepped = step_stamp(self.step_models.borrow().as_ref(), &call.provider, &call.model_requested);
            let (chain, hop) = stepped.unwrap_or_else(|| (chain.clone(), route.hop));
            call.chain = Some(chain);
            call.hop = Some(hop);
        }
        for call in calls.iter() {
            self.session.borrow_mut().append_call(call)?;
        }
        Ok(())
    }
}

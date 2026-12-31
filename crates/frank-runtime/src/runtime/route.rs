use super::setup::emit_warning;
use super::spend::SpendGate;
use super::*;
use frank_ai::accounts::{RouteEvent, SkippedAccount, is_kept_reply};
use frank_ai::catalog::supported_levels;

/// Writes what a route queued: the session rows of its moves, and one daemon log line per event.
pub(crate) struct RouteJournal {
    session: Rc<RefCell<SessionManager>>,
    /// The lane or chat the log lines name.
    owner: String,
}

/// Where a route stands: its current row, account, step and passed-over accounts.
struct Standing {
    provider: String,
    model_id: String,
    account: Option<String>,
    hop: usize,
    skipped: Vec<SkippedAccount>,
}

impl Standing {
    fn of(route: &RefCell<Route>) -> Standing {
        let route = route.borrow();
        let (row, account) = route.current();
        Standing {
            provider: row.model.provider.clone(),
            model_id: row.model.id.clone(),
            account: account.map(|account| account.label.clone()),
            hop: route.hop(),
            skipped: route.skips().to_vec(),
        }
    }
}

/// `provider/id`, plus `@account` when an account is drawn from.
fn selector(row: &ModelRow, account: Option<&str>) -> String {
    match account {
        Some(account) => format!("{}/{}@{account}", row.model.provider, row.model.id),
        None => format!("{}/{}", row.model.provider, row.model.id),
    }
}

/// The chain and hop of a call to `provider`'s `id` in a chat whose lane steps between `models`, the seat's own
/// model and the cheaper one: the own model's id, with hop 1 on the cheaper model and 0 on the own one. `None` on
/// any other model and in a chat that does not step.
pub(super) fn step_stamp(
    models: Option<&(String, String)>,
    provider: &str,
    id: &str,
) -> Option<(String, u16)> {
    let (own, cheaper) = models?;
    let own = own.split_once('/')?;
    if cheaper.split_once('/') == Some((provider, id)) {
        Some((own.1.to_owned(), 1))
    } else if own == (provider, id) {
        Some((own.1.to_owned(), 0))
    } else {
        None
    }
}

impl RouteJournal {
    /// The one builder of a route's daemon log line.
    fn log(&self, what: &str, cause: &str) {
        let cause = cause.replace(['\r', '\n'], " ");
        emit_warning(&format!("frank: {}: {what}: {cause}", self.owner));
    }

    /// Drains the route's queued events, oldest first. A move gets one session row and one log line, a
    /// refusal the line only.
    fn write(&self, route: &RefCell<Route>) -> Result<()> {
        let events = route.borrow_mut().take_events();
        if events.is_empty() {
            return Ok(());
        }
        let now = Standing::of(route);
        // Each hop row carries the account and skips `record_route`'s dedupe compares, so the row it writes matches.
        // Only the last hop row, when it lands on the current step, takes the live skips, which hold any
        // exhaustion recorded after its pick. Every earlier row keeps the skips it was logged with.
        let moves = events
            .iter()
            .filter(|event| matches!(event, RouteEvent::Moved { .. }))
            .count();
        let mut moved = 0;
        // A row that fails to save does not stop the later events from being written and logged.
        let mut written = Ok(());
        for event in events {
            match event {
                RouteEvent::Moved {
                    hop: logged,
                    from_account,
                } => {
                    moved += 1;
                    let from_model = logged.from.model.key().to_string();
                    let what = format!(
                        "model swap {} -> {}",
                        selector(&logged.from, from_account.as_deref()),
                        selector(&logged.to, logged.account.as_deref()),
                    );
                    let is_current = moved == moves
                        && logged.to.model.provider == now.provider
                        && logged.to.model.id == now.model_id
                        && logged.account == now.account
                        && logged.hop == now.hop;
                    let hop_skipped = if is_current {
                        now.skipped.clone()
                    } else {
                        logged.skipped
                    };
                    let appended = self.session.borrow_mut().append_route_hop(
                        &logged.to.model.provider,
                        &logged.to.model.id,
                        &from_model,
                        &logged.cause,
                        logged.hop,
                        logged.account.as_deref(),
                        hop_skipped,
                    );
                    self.log(&what, &logged.cause);
                    written = written.and(appended.map(drop));
                }
                RouteEvent::Stayed { on, cause } => self.log(&format!("model kept {on}"), &cause),
            }
        }
        written
    }

    /// `write`, with a row that fails to save pushed to `warnings`: a failed record write stops nothing.
    fn write_or_warn(&self, route: &RefCell<Route>, warnings: &RefCell<Vec<String>>) {
        if let Err(error) = self.write(route) {
            warnings.borrow_mut().push(format!(
                "frank: warning: could not record the route move: {error:#}"
            ));
        }
    }
}

/// Root chats probe their own relay. The agent loop bounds and cancels the wait.
struct RelayOutageWait {
    socket: PathBuf,
    every: std::time::Duration,
}

impl frank_agent::stream::OutageWait for RelayOutageWait {
    fn until_answered<'a>(&'a self, _model: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            while frank_ai::relay::probe(&self.socket).await.is_err() {
                tokio::time::sleep(self.every).await;
            }
        })
    }
}

impl Chat {
    /// Writes what the chat's route holds now.
    pub(super) fn write_route_events(&self) {
        self.route_journal().write_or_warn(&self.route, &self.warnings);
    }

    /// The journal of this chat's route events: its session, under the name its log lines carry.
    pub(super) fn route_journal(&self) -> RouteJournal {
        let owner = if self.lane.is_some() {
            format!("lane {}", self.board.lane)
        } else {
            format!("chat {}", self.session.borrow().header().id)
        };
        RouteJournal {
            session: self.session.clone(),
            owner,
        }
    }

    /// The `provider/id` the route sends the next request to, which during a run can differ from `model_id`.
    pub fn serving_model(&self) -> String {
        let route = self.route.borrow();
        selector(route.current().0, None)
    }

    /// Logs a model swap made by hand.
    pub fn log_manual_swap(&self, from: &str, to: &str) {
        self.route_journal()
            .log(&format!("model swap {from} -> {to}"), "manual swap");
    }

    /// Points the chat at the route's current row when a run moved it: the agent's model, the row
    /// the footer and the summaries read, and the thinking level clamped to that row.
    fn follow_route(&self) -> Result<()> {
        let row = {
            let route = self.route.borrow();
            let (row, _) = route.current();
            if row.model.provider == self.row.borrow().model.provider
                && row.model.id == self.row.borrow().model.id
            {
                return Ok(());
            }
            row.clone()
        };
        self.point_stream(&row)?;
        *self.row.borrow_mut() = row;
        self.set_thinking_level_for_row()?;
        Ok(())
    }

    /// The thinking level a compaction summary runs at. `compaction.summaryThinking` names it; an
    /// empty value keeps the session's level silently, and an unknown name keeps it with a warning.
    pub(super) fn summary_thinking_level(&self, summary_thinking: &str) -> ThinkingLevel {
        let name = summary_thinking.trim();
        if name.is_empty() {
            return self.thinking.get();
        }
        ThinkingLevel::from_name(name).unwrap_or_else(|| {
            self.warnings.borrow_mut().push(format!(
                "frank: warning: compaction.summaryThinking \"{name}\" is not a thinking level; using the session level."
            ));
            self.thinking.get()
        })
    }

    /// Points the agent's stream at `row`'s route, with the options the chat holds now. The stream
    /// copies its options when it is set, so a settings reload reaches the next call through here.
    pub(super) fn point_stream(&self, row: &ModelRow) -> Result<()> {
        let model = ModelRef {
            api: row.model.api.clone(),
            provider: row.model.provider.clone(),
            id: row.model.id.clone(),
        };
        let generation = self.shared.generation();
        let retry = generation.settings().get::<frank_settings::session::RetrySettings>();
        self.route.borrow_mut().keep_events();
        self.agent.set_model(
            Rc::new(RouteStream {
                route: self.route.clone(),
                options: self.next_turn.borrow().options,
                chain: self.chain.clone(),
                warnings: self.warnings.clone(),
                inflight: self.inflight.clone(),
                lane_id: self.lane_id.clone(),
                step_models: self.step_models.clone(),
                spend: Rc::new(self.spend_gate()?),
                journal: Some(self.route_journal()),
                off_refusal: self.off_refusal.clone(),
                max_wait: std::time::Duration::from_millis(retry.max_agent_delay_ms),
            }),
            model,
            loop_guard_for(&self.next_turn.borrow().loop_guard, row),
        )?;
        self.refresh_outage_wait(row);
        Ok(())
    }

    /// Lanes keep the daemon's shared outage waiter; a root chat's follows its current row.
    pub(super) fn refresh_outage_wait(&self, row: &ModelRow) {
        if self.lane.is_none() {
            if let Some(socket) = &row.relay {
                let generation = self.shared.generation();
                let retry = generation
                    .settings()
                    .get::<frank_settings::session::RetrySettings>();
                self.set_outage_wait(Some(Rc::new(RelayOutageWait {
                    socket: socket.clone(),
                    every: std::time::Duration::from_millis(retry.outage_probe_ms),
                })));
            } else {
                self.set_outage_wait(None);
            }
        }
    }

    /// Records the account and chain step the run ended on, unless it is on step 0 with no account
    /// and no chain. A repeat of the last recorded change, with the same skipped accounts, is not written again,
    /// unless the run moved and a later failed reply, which names the run's first model, would decide a resume.
    /// Events the route still holds are written first.
    pub(super) fn record_route(&self) -> Result<()> {
        self.follow_route()?;
        // Written before any early return, so hops taken on a run that ends back on step 0 are kept.
        self.write_route_events();
        let moved = self.route.borrow_mut().take_moved();
        let Standing {
            provider,
            model_id,
            account,
            hop,
            skipped,
        } = Standing::of(&self.route);
        let mut session = self.session.borrow_mut();
        if hop == 0 && account.is_none() && self.chain.borrow().is_none() {
            return Ok(());
        }
        let recorded = session.last_model_change().is_some_and(|change| {
            change.provider == provider
                && change.model_id == model_id
                && change.account == account
                && change.hop == Some(hop)
                && change.skipped == skipped
        });
        if recorded {
            let resumes_here = !moved
                || session.context_head()?.model.is_some_and(|model| {
                    model.provider == provider && model.model_id == model_id
                });
            if resumes_here {
                return Ok(());
            }
        }
        session.append_model_change(
            &provider,
            &model_id,
            ModelSource::Restored,
            account.as_deref(),
            Some(hop),
            skipped,
        )?;
        Ok(())
    }
}

/// The stream the agent calls: the route's current row and account.
pub(crate) struct RouteStream {
    pub(crate) route: Rc<RefCell<Route>>,
    pub(crate) options: StreamOptions,
    /// The chain name the chat holds. A send stamps it, with the step, on the calls it appends.
    pub(crate) chain: Rc<RefCell<Option<String>>>,
    /// The chat's warnings. A call on a row that does not offer the turn's level queues its clamp notice here.
    pub(crate) warnings: Rc<RefCell<Vec<String>>>,
    /// The lane's open-request meter. A call stamps it on the ledger and ends it when the call returns.
    pub(crate) inflight: Rc<RefCell<Option<Arc<frank_types::inflight::InflightMeter>>>>,
    /// The lane's id. A call stamps it on the ledger, where the relay provider reads it for the request.
    pub(crate) lane_id: Rc<RefCell<Option<Arc<str>>>>,
    /// The two models the lane steps between. A send on either stamps the step on the calls it appends.
    pub(crate) step_models: Rc<RefCell<Option<(String, String)>>>,
    /// The day-wide spend cap, checked before the request leaves.
    pub(crate) spend: Rc<SpendGate>,
    /// Where route events are written. `None` on an agent built before its chat has a session.
    pub(crate) journal: Option<RouteJournal>,
    /// `retry.maxAgentDelayMs`. Set on the route at each request, so a route a reload or a model switch
    /// installs waits as long as the launch route did.
    pub(crate) max_wait: std::time::Duration,
    /// Set while the run's serving provider is switched off and no usable model is left: the send is refused with it.
    pub(crate) off_refusal: Rc<RefCell<Option<String>>>,
}

impl StreamFn for RouteStream {
    fn stream<'a>(
        &'a self,
        context: &'a frank_types::Context,
        level: ThinkingLevel,
        cancel: &'a CancellationToken,
        ledger: &'a mut Ledger<'_>,
        on_event: &'a mut dyn FnMut(AssistantMessageEvent),
    ) -> BoxFuture<'a, Result<AssistantMessage>> {
        // A daemon lane's turn holds its lane id; a chat's holds none, so a chat keeps every fallback.
        let lane = self.lane_id.borrow().is_some();
        let (row, account, hop, first) = {
            let mut route = self.route.borrow_mut();
            route.limit_wait(self.max_wait);
            // Read from the history itself, so a route rebuilt by a reload or a resume is bound too.
            let kept = context.messages.iter().rev().find_map(|message| match message {
                frank_types::Message::Assistant(reply) if is_kept_reply(reply) => {
                    Some(reply.provider.as_str())
                }
                _ => None,
            });
            if lane && let Some(provider) = kept {
                route.keep(provider);
            }
            route.repick();
            let hop = route.hop();
            let first = route.steps[0].row.model.id.clone();
            let (row, account) = route.current();
            (row.clone(), account.cloned(), hop, first)
        };
        // A move the pick made is recorded before its request leaves.
        if let Some(journal) = &self.journal {
            journal.write_or_warn(&self.route, &self.warnings);
        }
        let (level, notice) = clamp_with_notice(level, &supported_levels(&row));
        if let Some(notice) = notice {
            let mut warnings = self.warnings.borrow_mut();
            if !warnings.contains(&notice) {
                warnings.push(notice);
            }
        }
        let chain = self.chain.borrow().clone();
        // Read with the row, so a pick that ends stepping during the send leaves this call its step.
        let stepped = step_stamp(
            self.step_models.borrow().as_ref(),
            &row.model.provider,
            &row.model.id,
        );
        let inflight = self.inflight.borrow().clone();
        let lane_id = self.lane_id.borrow().clone();
        Box::pin(async move {
            let off = self.off_refusal.borrow().clone();
            if let Some(line) = off {
                return Err(anyhow::Error::new(frank_ai::retry::ProviderError {
                    code: frank_types::FailureCode::Rejected,
                    message: line,
                    retry_after: None,
                    no_retry: true,
                }));
            }
            if let Some(line) = self.spend.refusal().await {
                return Err(anyhow::Error::new(frank_ai::retry::ProviderError {
                    code: frank_types::FailureCode::Rejected,
                    message: line,
                    retry_after: None,
                    no_retry: true,
                }));
            }
            ledger.inflight = inflight.clone();
            ledger.lane = lane_id;
            let _end = inflight.map(frank_types::inflight::InflightGuard);
            let sent_from = ledger.calls.len();
            let reply = frank_ai::stream::stream(
                frank_ai::provider::Endpoint {
                    row: &row,
                    account: account.as_ref(),
                },
                self.options,
                context,
                level,
                cancel,
                ledger,
                on_event,
            )
            .await;
            // A seat with no fallback chain is hop 0 of a one-element chain named by its picked model.
            let (chain, step) = stepped.unwrap_or_else(|| {
                (chain.unwrap_or(first), u16::try_from(hop).unwrap_or(u16::MAX))
            });
            for call in &mut ledger.calls[sent_from..] {
                call.chain = Some(chain.clone());
                call.hop = Some(step);
            }
            // A call billed as a subscription login (NotMetered on an account row) queues its row's warning once per route.
            if ledger.calls[sent_from..]
                .iter()
                .any(|call| matches!(call.billed, Some(frank_types::BillingBasis::NotMetered)))
                && let Some(warning) = row.warning.as_deref()
                && self.route.borrow_mut().claim_login_warning()
            {
                self.warnings.borrow_mut().push(format!("frank: warning: {warning}"));
            }
            let reply = match reply {
                Ok(reply) => reply,
                Err(mut error) => {
                    if let Some(failure) = error.downcast_mut::<ProviderError>() {
                        self.route.borrow_mut().settle_limit(failure);
                    }
                    let away = self.route.borrow().relay_away().map(str::to_owned);
                    let error = match away {
                        Some(away) => error.context(format!("{away}; the fallback failed too")),
                        None => error,
                    };
                    // On a relaying route, a row of this machine's own that cannot be set up (no
                    // working login) is refused, so the route moves on: a later step may serve.
                    let refused = !cancel.is_cancelled()
                        && row.relay.is_none()
                        && error.downcast_ref::<ProviderError>().is_none()
                        && self
                            .route
                            .borrow()
                            .steps
                            .iter()
                            .any(|step| step.row.relay.is_some());
                    return Err(if refused {
                        anyhow::Error::new(ProviderError {
                            code: FailureCode::Refused,
                            message: format!("{error:#}"),
                            retry_after: None,
                            no_retry: false,
                        })
                    } else {
                        error
                    });
                }
            };
            if !matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted) {
                let mut route = self.route.borrow_mut();
                route.record_usage(&reply.usage, &row, account.as_ref());
                // Before the next call's `begin_call` can restore the primary step.
                if lane && is_kept_reply(&reply) {
                    route.keep(&row.model.provider);
                }
            }
            Ok(reply)
        })
    }

    /// The rest of the account's Retry-After hold before the next request may be sent: the agent
    /// loop waits it out and announces it as a retry.
    fn send_hold(&self) -> Option<std::time::Duration> {
        let mut route = self.route.borrow_mut();
        route.limit_wait(self.max_wait);
        route.repick();
        route.send_wait(frank_types::now_ms())
    }

    fn advance(&self, failure: &ProviderError, retries_spent: bool) -> bool {
        let retried = self.route.borrow_mut().advance(failure, retries_spent);
        // A refused move sends no further request, so it is written here.
        if !retried && let Some(journal) = &self.journal {
            journal.write_or_warn(&self.route, &self.warnings);
        }
        retried
    }

    fn begin_call(&self) {
        let mut route = self.route.borrow_mut();
        route.keep_events();
        route.begin_call();
    }
}

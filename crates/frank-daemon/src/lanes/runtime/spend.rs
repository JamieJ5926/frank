use super::*;

/// The name a lane's warning and its spent message give the price cap.
pub(super) const COST_AXIS: &str = "cost";

impl LaneRuntime {
    /// Put the tokens and the price the lane has spent since its last event on its row, so the panel
    /// and `frank lane list` read a running lane's spend as it grows instead of only once it settles.
    pub(super) fn report_spend(&self, lane: &str, accum: &mut Accum) {
        let spent = accum.unreported();
        if !spent.is_empty() {
            self.orch.borrow_mut().spend_live(lane, spent);
        }
    }

    /// The cap of the lane's own budget that its spend has reached, if any, for the axes no counter
    /// of the chat's `Budget` holds: prompt tokens, reply tokens and price. The row carries the caps
    /// the spawn asked for and the counters the spend went to, so both are read from it.
    pub(super) fn capped_spend(&self, lane: &str) -> Option<&'static str> {
        let orch = self.orch.borrow();
        let row = orch.lane(lane)?;
        let caps = row.budget;
        let reached =
            |cap: Option<u64>, spent: Option<u64>| cap.is_some_and(|cap| spent.unwrap_or(0) >= cap);
        if reached(caps.max_input_tokens, row.input_tokens) {
            return Some("input tokens");
        }
        if reached(caps.max_output_tokens, row.output_tokens) {
            return Some("output tokens");
        }
        if reached(caps.max_usd_micros, row.cost_micros) {
            return Some(COST_AXIS);
        }
        if let Some(cap) = caps.max_account_usage {
            let current = self.window_percents();
            let mut bases = self.usage_base.borrow_mut();
            let base = bases.entry(lane.to_owned()).or_default();
            let rise = window_rise(base, &current);
            pin_resets(base, &current);
            if rise >= f64::from(cap) {
                return Some("account usage");
            }
        }
        None
    }

    /// The price cap, when the lane's spend has reached its warning share: the chat's `Budget` does not
    /// count it. Read beside `capped_spend` from the same row.
    pub(super) fn nearly_capped_spend(&self, lane: &str) -> Option<u64> {
        let orch = self.orch.borrow();
        let row = orch.lane(lane)?;
        let cap = row.budget.max_usd_micros?;
        budget::nearly_spent(row.cost_micros.unwrap_or(0), cap).then_some(cap)
    }

    /// Snapshot each window for `lane` once a poll has been read.
    pub(super) fn pin_usage_base(&self, lane: &str) {
        let current = self.window_percents();
        if current.is_empty() {
            return;
        }
        self.usage_base
            .borrow_mut()
            .entry(lane.to_owned())
            .or_insert(current);
    }

    /// Lanes admitted before any poll have no baseline. The first reading is their start, not spend.
    fn pin_open_usage_bases(&self) {
        let current = self.window_percents();
        if current.is_empty() {
            return;
        }
        let capped: Vec<String> = self
            .orch
            .borrow()
            .roster()
            .into_iter()
            .filter(|lane| lane.budget.max_account_usage.is_some())
            .map(|lane| lane.id.clone())
            .collect();
        let mut base = self.usage_base.borrow_mut();
        for lane in capped {
            base.entry(lane).or_insert_with(|| current.clone());
        }
    }

    /// Keep the cached day spend fresh on a timer, every half of `lanes.dailySpendRefreshSecs`. A
    /// refusal starts a refresh too, but a refused retry arriving after the window would be refused
    /// again, so a stale reading must never be the only thing that refreshes it.
    pub fn spawn_daily_spend_refresh(self: &Rc<Self>) {
        // No daily ceiling is set, so nothing reads the cached spend and the timer would only wake the daemon.
        if !super::refill::ceiling_set(self.settings().get::<LanesSettings>()) {
            return;
        }
        let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("spend_daily_refresh", async move {
            loop {
                let half = runtime
                    .settings()
                    .get::<LanesSettings>()
                    .daily_spend_refresh_secs
                    / 2;
                tokio::time::sleep(Duration::from_secs(half.max(1))).await;
                if let Err(error) = super::refill::refresh_daily_spend(&runtime) {
                    eprintln!("frank-daemon: daily spend refresh: {error:#}");
                }
            }
        });
    }

    /// Poll the subscription usage endpoint now, then every `accounts.usagePollSecs` for the life of
    /// the daemon, keeping each account's highest window in the usage view.
    pub fn spawn_usage_poll(self: &Rc<Self>, setup: &Setup) {
        let settings = setup.global_only.settings.get::<AccountsSettings>();
        let base_url = settings.usage_base_url.clone();
        let chatgpt_url = settings.chatgpt_usage_url.clone();
        let opencode_url = settings.opencode_usage_url.clone();
        let beta = settings.usage_beta.clone();
        let credits = settings.xai_usage_credits_url.clone();
        let monthly = settings.xai_usage_monthly_url.clone();
        let token_auth = settings.xai_usage_token_auth.clone();
        let every = Duration::from_secs(settings.usage_poll_secs.get());
        let index = setup.index_location();
        let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("spend_usage_poll", async move {
            let mut warned = BTreeSet::<String>::new();
            loop {
                let xai = frank_archive::accounts::usage::XaiEndpoints {
                    credits_url: &credits,
                    monthly_url: &monthly,
                    token_auth: &token_auth,
                };
                runtime
                    .poll_usage(
                        &index,
                        &base_url,
                        &chatgpt_url,
                        &beta,
                        &xai,
                        &opencode_url,
                        &mut warned,
                    )
                    .await;
                tokio::time::sleep(every).await;
            }
        });
    }

    /// Poll the account balances now, then every `accounts.balanceRefreshSecs` for the life of the
    /// daemon. Only accounts with `balance = true` are polled; their readings land in the metrics index.
    pub fn spawn_balance_poll(self: &Rc<Self>, setup: &Setup) {
        let settings = setup.global_only.settings.get::<AccountsSettings>();
        let every = Duration::from_secs(settings.balance_refresh_secs.get());
        let timeout_secs = settings.balance_timeout_secs.get();
        let index = setup.index_location();
        let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("spend_balance_poll", async move {
            loop {
                runtime.poll_balance(&index, timeout_secs).await;
                tokio::time::sleep(every).await;
            }
        });
    }

    /// One balance poll. A failure is logged and the stored readings stay as they were.
    async fn poll_balance(&self, index: &frank_archive::index::Location, timeout_secs: u64) {
        let owned = index.clone();
        let store = match tokio::task::spawn_blocking(move || owned.open()).await {
            Ok(Ok(store)) => store,
            Ok(Err(error)) => {
                eprintln!("frank-daemon: balance poll: open the index: {error:#}");
                return;
            }
            Err(error) => {
                eprintln!("frank-daemon: balance poll: open the index: {error:#}");
                return;
            }
        };
        let switches = match self.global_settings() {
            Ok(switches) => switches,
            Err(error) => {
                eprintln!("frank-daemon: balance poll: read the settings: {error:#}");
                return;
            }
        };
        let read = accounts::balance::poll_once(
            &store.conn,
            &self.agent_dir,
            &switches,
            now_ms() as i64,
            timeout_secs,
        );
        match read.await {
            Ok(warnings) => {
                for warning in &warnings {
                    eprintln!("frank-daemon: {warning}");
                }
            }
            Err(error) => eprintln!("frank-daemon: balance poll failed: {error:#}"),
        }
    }

    /// One poll. A failure is logged and leaves the view as the last poll left it.
    /// A warning is logged when it first appears and again when it stops being reported; `warned` holds
    /// the last successful poll's warnings.
    #[allow(clippy::too_many_arguments)]
    async fn poll_usage(
        &self,
        index: &frank_archive::index::Location,
        base_url: &str,
        chatgpt_url: &str,
        beta: &str,
        xai: &frank_archive::accounts::usage::XaiEndpoints<'_>,
        opencode_url: &str,
        warned: &mut BTreeSet<String>,
    ) {
        // The open runs on the blocking pool: it catches up the metrics index, which is file work.
        let owned = index.clone();
        let store = match tokio::task::spawn_blocking(move || owned.open()).await {
            Ok(Ok(store)) => store,
            Ok(Err(error)) => {
                eprintln!("frank-daemon: usage poll: open the index: {error:#}");
                return;
            }
            Err(error) => {
                eprintln!("frank-daemon: usage poll: open the index: {error:#}");
                return;
            }
        };
        let switches = match self.global_settings() {
            Ok(switches) => switches,
            Err(error) => {
                eprintln!("frank-daemon: usage poll: read the settings: {error:#}");
                return;
            }
        };
        // Refresh the generation first, so the synchronous spawn check reads the labels of the same
        // accounts.toml this poll is about to read usage from.
        if let Err(error) = self.live_generation().await {
            eprintln!("frank-daemon: usage poll: reload the generation: {error}");
            return;
        }
        let read = accounts::usage::poll_once(
            &store.conn,
            &self.agent_dir,
            &switches,
            base_url,
            chatgpt_url,
            beta,
            xai,
            opencode_url,
        );
        let polled = match read.await {
            Ok(polled) => polled,
            Err(error) => {
                eprintln!("frank-daemon: usage poll failed: {error:#}");
                return;
            }
        };
        let warnings: BTreeSet<String> = polled.warnings.into_iter().collect();
        for warning in warnings.difference(warned) {
            eprintln!("frank-daemon: {warning}");
        }
        for warning in warned.difference(&warnings) {
            eprintln!("frank-daemon: usage poll no longer reports: {warning}");
        }
        *warned = warnings;
        let mut usage = BTreeMap::new();
        let mut windows = BTreeMap::new();
        for (label, read) in polled.readings {
            let mut highest = 0.0_f64;
            for window in read {
                highest = highest.max(window.used_percent);
                windows.insert(window_key(&label, &window.id), window.clone());
            }
            usage.insert(label, highest);
        }
        *self.usage.borrow_mut() = usage;
        *self.windows.borrow_mut() = windows;
        self.pin_open_usage_bases();
    }

    /// Each polled account's highest window percent, one row per label the last poll read, for `Op::Status`.
    pub fn account_usage(&self) -> Vec<frank_rpc::protocol::AccountUsage> {
        self.usage
            .borrow()
            .iter()
            .map(|(account, window_percent)| frank_rpc::protocol::AccountUsage {
                account: account.clone(),
                window_percent: *window_percent,
            })
            .collect()
    }

    /// Each polled window's percent, keyed as `usage_base` keys it.
    fn window_percents(&self) -> BTreeMap<String, f64> {
        self.windows
            .borrow()
            .iter()
            .map(|(key, window)| (key.clone(), window.used_percent))
            .collect()
    }

    /// None when at least one listed account still has allowance (or no window data).
    /// Some(until_ms) when every listed account has at least one window at 100% or more ahead of
    /// its reset; rest while until_ms > now, the first reset at which an account is free again.
    /// An account is held while any one of its windows is full, even when another is not.
    /// i64::MAX means rest until the polled windows change.
    pub fn allowance_rest_until_ms(&self, accounts: &[String], now_ms: i64) -> Option<i64> {
        if accounts.is_empty() {
            return None;
        }
        let windows = self.windows.borrow();
        let mut earliest: Option<i64> = None;
        for account in accounts {
            let prefix = format!("{account}\u{1}");
            // The latest reset among this account's full windows: it has allowance again once all of them reset.
            let mut account_until: Option<i64> = None;
            for (_, window) in windows.iter().filter(|(key, _)| key.starts_with(&prefix)) {
                // A window past its reset counts as 0 used; one under 100% holds nothing.
                if window.used_percent < 100.0
                    || window.resets_at_ms.is_some_and(|reset| reset <= now_ms)
                {
                    continue;
                }
                let until = window.resets_at_ms.unwrap_or(i64::MAX);
                account_until = Some(account_until.map_or(until, |latest| latest.max(until)));
            }
            // An account with no full window (or no window data) has allowance.
            let Some(until) = account_until else {
                return None;
            };
            // The first account to reset gives the chat its allowance back.
            earliest = Some(earliest.map_or(until, |first| first.min(until)));
        }
        earliest
    }

    /// The live generation admission reads its account labels from, so an edit counts without a restart.
    pub(super) async fn admission_generation(&self) -> Result<Arc<Generation>, String> {
        self.live_generation().await
    }

    /// The live generation the cache holds, for a synchronous spawn that cannot await a reload.
    pub(super) fn cached_held_generation(&self) -> Arc<Generation> {
        let cache = self
            .generation_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.0.clone()
    }

    /// The refusal for a lane capped at `cap`: its window is the highest among the accounts its
    /// models can use, so an exhausted account the lane never reaches does not refuse it.
    pub(super) fn capped_window_refusal(
        &self,
        request: &LaneSpawn,
        cap: Option<u32>,
        generation: &Generation,
    ) -> Option<String> {
        let labels = cap
            .is_some()
            .then(|| lane_accounts(request, generation))
            .unwrap_or_default();
        account_window_refusal(cap, highest_window(&self.usage.borrow(), &labels))
    }
}

/// The highest window `used_percent` among `labels`, or `None` when none of them has been read.
pub(super) fn highest_window(usage: &BTreeMap<String, f64>, labels: &[String]) -> Option<f64> {
    labels
        .iter()
        .filter_map(|label| usage.get(label))
        .copied()
        .reduce(f64::max)
}

/// The account labels the lane spawned by `request` can use under `generation`: the models the
/// place loop would walk (the carried chain when it is non-empty, else the spawn's named model or
/// the seat's route), resolved to their catalog rows and looked up in `generation`'s accounts.
pub(super) fn lane_accounts(request: &LaneSpawn, generation: &Generation) -> Vec<String> {
    let models = if !request.chain.is_empty() {
        request.chain.clone()
    } else {
        match &request.model {
            Some(model) => vec![model.clone()],
            None => request
                .role
                .as_deref()
                .and_then(|seat| generation.seats.seats.iter().find(|row| row.name == seat))
                .map(|row| frank_runtime::runtime::launch_models(row, None, generation).models)
                .unwrap_or_default(),
        }
    };
    usable_for_models(&models, generation.settings().default_provider.as_deref(), generation)
}

/// Catalog account labels usable for `model` (with optional provider), the same set `lane_accounts` resolves for a lane.
/// With no `provider`, the generation's default provider qualifies the id, as a lane's does.
pub fn model_accounts(model: &str, provider: Option<&str>, generation: &Generation) -> Vec<String> {
    let provider = provider.or(generation.settings().default_provider.as_deref());
    usable_for_models(&[model.to_owned()], provider, generation)
}

/// The account labels usable by the catalog rows `models` resolve to under `provider`, in first-seen order.
fn usable_for_models(
    models: &[String],
    provider: Option<&str>,
    generation: &Generation,
) -> Vec<String> {
    let rows: Vec<_> = models
        .iter()
        .filter_map(|id| {
            let found = match provider {
                Some(provider) if !id.contains('/') => {
                    generation.catalog.find(&format!("{provider}/{id}"))
                }
                _ => generation.catalog.find(id),
            };
            found.ok()
        })
        .collect();
    accounts::usable_accounts(
        &rows,
        &generation.accounts,
        generation.disabled_providers(),
        now_ms(),
    )
}

/// Why a lane's account-usage cap refuses a spawn. The window already at or over the cap means
/// the lane cannot spend that percent of it. An unread window does not refuse.
pub(super) fn account_window_refusal(cap: Option<u32>, window: Option<f64>) -> Option<String> {
    let cap = cap?;
    let used = window?;
    if used >= f64::from(cap) {
        Some(format!(
            "account usage window is at {used}% which is already at or over the lane cap of {cap}%; no new lane is admitted"
        ))
    } else {
        None
    }
}

pub(super) fn window_key(account: &str, window: &str) -> String {
    format!("{account}\u{1}{window}")
}

/// The largest climb of one window since its baseline. A window absent from the baseline, or one
/// that dropped (a reset), is not spend: the drop is re-pinned by [`pin_resets`].
pub(super) fn window_rise(
    baseline: &BTreeMap<String, f64>,
    current: &BTreeMap<String, f64>,
) -> f64 {
    current
        .iter()
        .filter_map(|(key, now)| {
            let base = baseline.get(key)?;
            (*now >= *base).then_some(now - base)
        })
        .fold(0.0, f64::max)
}

/// Record a window's first reading, and re-pin a window that dropped, so the next climb counts.
pub(super) fn pin_resets(baseline: &mut BTreeMap<String, f64>, current: &BTreeMap<String, f64>) {
    for (key, now) in current {
        match baseline.get(key) {
            None => {
                baseline.insert(key.clone(), *now);
            }
            Some(base) if *now < *base => {
                baseline.insert(key.clone(), *now);
            }
            Some(_) => {}
        }
    }
}


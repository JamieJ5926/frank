use super::*;

/// One session's usage summed from its call rows. A count is `Some` once a row reports it, so a
/// column no row reports stays unknown and never prints as a false zero.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageTotals {
    pub requests: u64,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    /// Nano-USD, as `frank_types::Cost` records it.
    pub cost_nano: Option<i64>,
    /// Replies the provider may have billed that have no price, which `cost_nano` leaves out.
    pub unpriced: u64,
}

/// The session's usage: the totals over every call row, and the same per model when rows name
/// more than one model, in the order each model first appears.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionUsage {
    pub totals: UsageTotals,
    pub models: Vec<(String, UsageTotals)>,
}

/// Sums every call row of the session, whatever its purpose, outcome or lane. A session with no
/// call row is a known zero, so its totals read `Some(0)` rather than unknown.
pub fn session_usage(entries: &[SessionEntry]) -> SessionUsage {
    let mut usage = SessionUsage::default();
    for entry in entries {
        let SessionEntry::Call(entry) = entry else {
            continue;
        };
        let call = &entry.call;
        add_call(&mut usage.totals, call);
        let model = call
            .model_served
            .as_deref()
            .unwrap_or(&call.model_requested);
        match usage.models.iter().position(|(name, _)| name == model) {
            Some(index) => add_call(&mut usage.models[index].1, call),
            None => {
                let mut totals = UsageTotals::default();
                add_call(&mut totals, call);
                usage.models.push((model.to_owned(), totals));
            }
        }
    }
    if usage.totals.requests == 0 {
        usage.totals = UsageTotals {
            input: Some(0),
            output: Some(0),
            cache_read: Some(0),
            cache_write: Some(0),
            cost_nano: Some(0),
            ..UsageTotals::default()
        };
    }
    usage
}

pub(super) fn add_call(total: &mut UsageTotals, call: &Call) {
    total.requests = total.requests.saturating_add(1);
    total.input = sum(total.input, call.usage.input);
    total.output = sum(total.output, call.usage.output);
    total.cache_read = sum(total.cache_read, call.usage.cache_read);
    total.cache_write = sum(total.cache_write, call.usage.cache_write);
    total.cost_nano = sum_signed(total.cost_nano, call.cost.map(|cost| cost.0));
    total.unpriced = total
        .unpriced
        .saturating_add(u64::from(call.cost.is_none() && may_have_billed(call)));
}

/// Whether the provider gave a reply it may have billed: the attempt succeeded, began to answer, or
/// reported a count. A refused or timed-out attempt with none of these cost nothing to count.
fn may_have_billed(call: &Call) -> bool {
    let usage = &call.usage;
    call.outcome == frank_types::Outcome::Ok
        || call.timing.first_output_ms.or(call.timing.first_token_ms).is_some()
        || [usage.input, usage.output, usage.cache_read, usage.cache_write]
            .iter()
            .any(Option::is_some)
}

pub(super) fn sum(total: Option<u64>, count: Option<u64>) -> Option<u64> {
    count
        .map(|count| total.unwrap_or(0).saturating_add(count))
        .or(total)
}

pub(super) fn sum_signed(total: Option<i64>, amount: Option<i64>) -> Option<i64> {
    amount
        .map(|amount| total.unwrap_or(0).saturating_add(amount))
        .or(total)
}

/// The tokens a usage total counts: input plus output plus cache read and write. `reasoning` is a
/// subset of `output`, so it is never added here. `None` while any count is unknown.
pub(super) fn total_tokens(total: &UsageTotals) -> Option<u64> {
    total
        .input?
        .checked_add(total.output?)?
        .checked_add(total.cache_read?)?
        .checked_add(total.cache_write?)
}

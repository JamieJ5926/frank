//! Token usage, USD cost and per-model prices. Unknown is `None`; a known zero is `Some(0)`.

use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Nano-USD: 1 USD = 1_000_000_000. Negative is a credit. Unknown is `Option<Cost>::None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cost(pub i64);

/// Nano-USD per million tokens. An absent price is `Option<Price>::None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Price(pub i64);

const NANO_PER_USD: i64 = 1_000_000_000;

/// The smallest USD magnitude that does not fit in an `i64` of nano-USD.
pub const MAX_USD: f64 = 9_223_372_036.854_776;

impl Price {
    /// `tokens * price / 1_000_000`, rounded half away from zero, clamped to `i64`.
    pub fn cost_of(self, tokens: u64) -> Cost {
        let product = i128::from(tokens) * i128::from(self.0);
        let rounded = if product >= 0 {
            (product + 500_000) / 1_000_000
        } else {
            (product - 500_000) / 1_000_000
        };
        Cost(rounded.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64)
    }
}

impl std::iter::Sum for Cost {
    fn sum<I: Iterator<Item = Cost>>(iter: I) -> Cost {
        Cost(iter.fold(0, |acc, cost| acc.saturating_add(cost.0)))
    }
}

impl std::fmt::Display for Cost {
    /// Exact USD with trailing zeros trimmed: `$0`, `$1.2345`, `-$0.05`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sign = if self.0 < 0 { "-" } else { "" };
        let magnitude = self.0.unsigned_abs();
        let whole = magnitude / NANO_PER_USD.unsigned_abs();
        let fraction = magnitude % NANO_PER_USD.unsigned_abs();
        if fraction == 0 {
            write!(f, "{sign}${whole}")
        } else {
            let digits = format!("{fraction:09}");
            write!(f, "{sign}${whole}.{}", digits.trim_end_matches('0'))
        }
    }
}

/// Writes nano-USD as a USD number: an integer when whole, else the shortest `f64`.
fn serialize_usd<S: Serializer>(nano: i64, serializer: S) -> Result<S::Ok, S::Error> {
    if nano % NANO_PER_USD == 0 {
        serializer.serialize_i64(nano / NANO_PER_USD)
    } else {
        serializer.serialize_f64(nano as f64 / 1e9)
    }
}

/// Reads a USD number, rounding to the nearest nano-USD, half away from zero.
fn deserialize_usd<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    let usd = f64::deserialize(deserializer)?;
    if !usd.is_finite() || usd.abs() >= MAX_USD {
        return Err(serde::de::Error::custom(format!(
            "{usd} is not a USD amount that fits in nano-USD"
        )));
    }
    Ok((usd * 1e9).round() as i64)
}

impl Serialize for Cost {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_usd(self.0, serializer)
    }
}

impl<'de> Deserialize<'de> for Cost {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Cost, D::Error> {
        deserialize_usd(deserializer).map(Cost)
    }
}

impl Serialize for Price {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_usd(self.0, serializer)
    }
}

impl<'de> Deserialize<'de> for Price {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Price, D::Error> {
        deserialize_usd(deserializer).map(Price)
    }
}

/// Cost of one part: a known zero is `Some(0)` whatever the price, else `price.cost_of(n)`.
/// Unknown tokens or a missing price give `None`.
fn part(tokens: Option<u64>, price: Option<Price>) -> Option<Cost> {
    match (tokens?, price) {
        (0, _) => Some(Cost(0)),
        (n, Some(price)) => Some(price.cost_of(n)),
        (_, None) => None,
    }
}

/// Cost of the cache-write part, including the one-hour split (see `ModelCost::cost_of`).
fn cache_write_part(usage: &Usage, rates: &Rates) -> Option<Cost> {
    let n = match usage.cache_write {
        Some(0) => return Some(Cost(0)),
        Some(n) => n,
        None => return None,
    };
    let one_hour = usage.cache_write_1h?;
    let five_minute = n.checked_sub(one_hour)?;
    let one_hour_price = rates.input.map(|price| Price(price.0.saturating_mul(2)));
    let five_minute_cost = part(Some(five_minute), rates.cache_write)?;
    let one_hour_cost = part(Some(one_hour), one_hour_price)?;
    Some(Cost(five_minute_cost.0.saturating_add(one_hour_cost.0)))
}

/// The cost of one usage record. Each part is `None` when unknown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsageCost {
    pub input: Option<Cost>,
    pub output: Option<Cost>,
    pub cache_read: Option<Cost>,
    pub cache_write: Option<Cost>,
}

impl UsageCost {
    /// Sum of the four parts. Any unknown part makes the total unknown.
    pub fn total(&self) -> Option<Cost> {
        [self.input, self.output, self.cache_read, self.cache_write]
            .iter()
            .copied()
            .sum()
    }
}

/// Keys `input`, `output`, `cacheRead`, `cacheWrite`, then `total` from `total()`.
/// Each key is left out when its value is `None`.
impl Serialize for UsageCost {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        if let Some(cost) = self.input {
            map.serialize_entry("input", &cost)?;
        }
        if let Some(cost) = self.output {
            map.serialize_entry("output", &cost)?;
        }
        if let Some(cost) = self.cache_read {
            map.serialize_entry("cacheRead", &cost)?;
        }
        if let Some(cost) = self.cache_write {
            map.serialize_entry("cacheWrite", &cost)?;
        }
        if let Some(total) = self.total() {
            map.serialize_entry("total", &total)?;
        }
        map.end()
    }
}

/// Token counts for one reply. `None` is a count the provider did not send.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Usage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    /// Subset of `cache_write` billed at the one-hour rate. Serde key `cacheWrite1h` (upstream `types.ts:452`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_1h: Option<u64>,
    /// Reasoning or thinking tokens, a subset of `output` so they are never added to `total_tokens`. A provider that sends no breakdown leaves it unset (upstream `packages/ai/src/types.ts@746d995:453-458`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    pub cost: UsageCost,
}

/// Per-million prices for the four token kinds. `None` is an unknown price.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Rates {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Price>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Price>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<Price>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<Price>,
}

/// Rates that apply once the input-side count strictly exceeds `input_tokens_above`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostTier {
    pub input_tokens_above: u64,
    #[serde(flatten)]
    pub rates: Rates,
}

/// A model's prices: base rates plus optional tiers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCost {
    #[serde(flatten)]
    pub rates: Rates,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<CostTier>,
}

impl ModelCost {
    /// The rates that apply to `usage`. `None` when tiers exist and the input-side count is
    /// unknown, because no tier can be chosen.
    pub fn rates_for(&self, usage: &Usage) -> Option<Rates> {
        if self.tiers.is_empty() {
            return Some(self.rates);
        }
        let count = usage
            .input?
            .saturating_add(usage.cache_read?)
            .saturating_add(usage.cache_write?);
        let tier = self
            .tiers
            .iter()
            .filter(|tier| count > tier.input_tokens_above)
            .max_by_key(|tier| tier.input_tokens_above);
        Some(tier.map_or(self.rates, |tier| tier.rates))
    }

    /// Cost of `usage` at this model's prices. The count is `input + cache_read + cache_write`
    /// when choosing a tier. With unknown rates every part is `None` except a known zero.
    pub fn cost_of(&self, usage: &Usage) -> UsageCost {
        let rates = self.rates_for(usage).unwrap_or_default();
        UsageCost {
            input: part(usage.input, rates.input),
            output: part(usage.output, rates.output),
            cache_read: part(usage.cache_read, rates.cache_read),
            cache_write: cache_write_part(usage, &rates),
        }
    }

    /// Cost of `usage` for a request that may or may not have asked for a one-hour cache write.
    /// `asked_1h` is true when the request asked for one. Without that ask a missing one-hour split
    /// prices as five-minute; with it the cost stays unknown. `usage` itself is not changed.
    pub fn cost_of_request(&self, usage: &Usage, asked_1h: bool) -> UsageCost {
        if asked_1h || usage.cache_write_1h.is_some() {
            return self.cost_of(usage);
        }
        self.cost_of(&Usage {
            cache_write_1h: Some(0),
            ..usage.clone()
        })
    }
}

/// One subscription usage window as a provider's usage endpoint reports it. `used_percent` runs 0 to 100, and is 0 once `resets_at_ms` has passed.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaWindow {
    /// The provider's window id, for example `five_hour` or `seven_day`.
    pub id: String,
    pub used_percent: f64,
    /// Unix milliseconds when the window resets, when the endpoint names it.
    pub resets_at_ms: Option<i64>,
}


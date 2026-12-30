//! Model rates, read from disk with the compiled copy as a fallback.
//!
//! Reads `rates.json` through `panel_assets::asset_path`, so an edit under
//! `~/.frank` takes effect without a rebuild. The compiled copy is used only
//! when no file resolves. A file that exists but does not parse is an error.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

const BUNDLED_RATES: &str = include_str!("rates.json");

/// Per-1M-token USD prices for one model.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelRate {
    pub input_per_1m_usd: f64,
    pub output_per_1m_usd: f64,
}

/// Per-model rates keyed by model alias. Unknown models stay unknown.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RateTable {
    pub rates: HashMap<String, ModelRate>,
}

impl RateTable {
    /// Parse the `rates.json` shape: `{"rates": {model: {per-1M prices}}}`.
    fn load_json(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|e| e.to_string())
    }

    /// Per-1k-token (input, output) USD prices, or `None` for unknown models.
    pub fn price_per_1k(&self, model: &str) -> Option<(f64, f64)> {
        self.rates.get(model).map(|r| (r.input_per_1m_usd / 1000.0, r.output_per_1m_usd / 1000.0))
    }
}

/// The on-disk `rates.json` when one resolves, else the compiled copy.
pub fn load_rates() -> Result<RateTable, String> {
    match crate::panel_assets::asset_path("rates.json") {
        Ok(path) => {
            let text = std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
            RateTable::load_json(&text)
        }
        Err(_) => RateTable::load_json(BUNDLED_RATES),
    }
}

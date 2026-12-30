//! One run record per invocation: phase spans, metered usage, folded child yields, a claim verdict and a prompt receipt hash, written as one JSON file.
//!
//! Source: old Frank `earlier Frank release/crates/frank_run_record/src/lib.rs` (phase machine, meter fold, atomic write) and `src/claim_check.rs` (claim verdicts), and `frank_mcp/src/yield_fold.rs` (yield folding). Reshaped to one invocation per file; the donor's git and directory probing is not carried.

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use frank_types::Usage;
use frank_types::now_iso8601;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Start,
    Prepare,
    Model,
    Tools,
    Yield,
    Done,
    Failed,
}

impl Phase {
    /// The phases this one may move to. `Done` and `Failed` are terminal.
    fn successors(self) -> &'static [Phase] {
        use Phase::*;
        match self {
            Start => &[Prepare, Failed],
            Prepare => &[Model, Failed],
            Model => &[Tools, Yield, Done, Failed],
            Tools => &[Model, Yield, Done, Failed],
            Yield => &[Done, Failed],
            Done | Failed => &[],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IllegalPhase {
    pub from: Phase,
    pub to: Phase,
}

impl fmt::Display for IllegalPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "illegal phase transition: {:?} -> {:?}",
            self.from, self.to
        )
    }
}

impl std::error::Error for IllegalPhase {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseSpan {
    pub phase: Phase,
    pub at: String,
}

/// Token and cost totals over a run. `None` is an unknown total; any unknown call makes its total unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meters {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub cost_nano: Option<i64>,
}

impl Default for Meters {
    /// A run with no calls yet: every total is a known zero.
    fn default() -> Self {
        Self {
            input: Some(0),
            output: Some(0),
            cache_read: Some(0),
            cache_write: Some(0),
            cost_nano: Some(0),
        }
    }
}

fn add_known<T: std::ops::Add<Output = T>>(total: Option<T>, part: Option<T>) -> Option<T> {
    match (total, part) {
        (Some(total), Some(part)) => Some(total + part),
        _ => None,
    }
}

impl Meters {
    /// Folds one call's usage and its cost in nano-USD (`None` when the price is unknown).
    pub fn add_call(&mut self, usage: &Usage, cost_nano: Option<i64>) {
        self.input = add_known(self.input, usage.input);
        self.output = add_known(self.output, usage.output);
        self.cache_read = add_known(self.cache_read, usage.cache_read);
        self.cache_write = add_known(self.cache_write, usage.cache_write);
        self.cost_nano = add_known(self.cost_nano, cost_nano);
    }
}

/// One child lane's structured yield, reduced to its summary text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct YieldFold {
    pub child_id: String,
    pub summary: String,
    pub at: String,
}

/// Claim verdict over one claim string and the receipts offered for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClaimVerdict {
    /// The claim has at least one receipt that names proof.
    Backed { claim: String },
    /// The claim has no receipt that names proof.
    Unbacked { claim: String },
    /// No claim was made.
    NoClaim,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub schema: u32,
    pub run_id: String,
    pub session_id: Option<String>,
    pub lane: Option<String>,
    pub started: String,
    pub phases: Vec<PhaseSpan>,
    pub meters: Meters,
    pub yields: Vec<YieldFold>,
    pub claim: Option<ClaimVerdict>,
    pub receipt_sha256: Option<String>,
}

impl RunRecord {
    /// A new record in `Start`, with the start span recorded.
    pub fn new(run_id: String, session_id: Option<String>, lane: Option<String>) -> Self {
        let started = now_iso8601();
        Self {
            schema: SCHEMA_VERSION,
            run_id,
            session_id,
            lane,
            phases: vec![PhaseSpan {
                phase: Phase::Start,
                at: started.clone(),
            }],
            started,
            meters: Meters::default(),
            yields: Vec::new(),
            claim: None,
            receipt_sha256: None,
        }
    }

    /// The last accepted phase. A record with no spans reads as `Start`.
    pub fn phase(&self) -> Phase {
        self.phases.last().map_or(Phase::Start, |span| span.phase)
    }

    /// Records `next` as the new phase when the transition is legal; otherwise leaves the record unchanged.
    pub fn advance(&mut self, next: Phase) -> Result<(), IllegalPhase> {
        let from = self.phase();
        if !from.successors().contains(&next) {
            return Err(IllegalPhase { from, to: next });
        }
        self.phases.push(PhaseSpan {
            phase: next,
            at: now_iso8601(),
        });
        Ok(())
    }

    /// Moves to `Done` or `Failed`; any other outcome is refused.
    pub fn finish(&mut self, outcome: Phase) -> Result<(), IllegalPhase> {
        if !matches!(outcome, Phase::Done | Phase::Failed) {
            return Err(IllegalPhase {
                from: self.phase(),
                to: outcome,
            });
        }
        self.advance(outcome)
    }

    /// Appends a yield from `child_id`, reduced to its `result.text`, else its `result.data`, else the raw body.
    pub fn fold_yield(&mut self, child_id: &str, body: &str) {
        self.yields.push(YieldFold {
            child_id: child_id.to_owned(),
            summary: yield_summary(body),
            at: now_iso8601(),
        });
    }

    /// Pure claim check over the claim text and the receipts offered for it.
    pub fn claim_check(&self, claim: &str, receipts: &[String]) -> ClaimVerdict {
        if claim.trim().is_empty() {
            ClaimVerdict::NoClaim
        } else if receipts.iter().any(|receipt| !receipt.trim().is_empty()) {
            ClaimVerdict::Backed {
                claim: claim.to_owned(),
            }
        } else {
            ClaimVerdict::Unbacked {
                claim: claim.to_owned(),
            }
        }
    }

    /// Writes `<dir>/<run_id>.json` through the one durable write, creating `dir` if needed. The
    /// record sits in the sessions tree, so a new file is owner-only.
    pub fn write(&self, dir: &Path) -> Result<PathBuf> {
        let path = dir.join(format!("{}.json", self.run_id));
        let json = serde_json::to_vec_pretty(self).context("serialize RunRecord")?;
        frank_fs::durable_write::durable_write_private(&path, &json)
            .with_context(|| format!("write {}", path.display()))?;
        Ok(path)
    }

    pub fn read(path: &Path) -> Result<RunRecord> {
        let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        serde_json::from_slice(&bytes).with_context(|| format!("deserialize {}", path.display()))
    }
}

fn yield_summary(body: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return body.to_owned();
    };
    let Some(result) = value.get("result") else {
        return body.to_owned();
    };
    if let Some(text) = result.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    match result.get("data") {
        Some(data) => data.to_string(),
        None => body.to_owned(),
    }
}

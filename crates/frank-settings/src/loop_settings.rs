//! The `[loop]` table: the agent-loop limits and the stream loop guard a row runs with.

use serde::Deserialize;

use frank_ai::loop_guard::{LoopGuardConfig, LoopGuardLevel};

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoopSettings {
    pub max_parallel_tool_calls: usize,
    pub tool_timeout_secs: f64,
    pub tool_stop_grace_secs: f64,
    pub repeat_tool_call_thresholds: Vec<usize>,
    pub repeat_call_preview_chars: usize,
    pub steer_poll_ms: u64,
    pub guard_tail_window: usize,
    pub guard_max_unit: usize,
    pub guard_check_stride: usize,
    pub guard_short_max_unit: usize,
    pub guard_short_min_repeated_chars: usize,
    pub guard_long_min_repeated_chars: usize,
    pub guard_segment_char_cap: usize,
    pub guard_segment_min_norm_chars: usize,
    pub guard_segment_window: usize,
    pub guard_segment_similarity: f64,
    pub guard_segment_min_count: usize,
    pub guard_segment_min_cluster: usize,
    pub guard_lex_novelty_window: usize,
    pub guard_lex_stall_novelty_floor: f64,
    pub guard_lex_stall_min_run: usize,
    pub guard_max_attempts: u32,
}

impl LoopSettings {
    /// The stream loop guard one reply runs with: the `loop.guard*` thresholds, and the level the
    /// model asks for, which is `off` on a Claude row and `exact` on every other row unless the
    /// row's own `loopGuard` says otherwise.
    pub fn guard(
        &self,
        level: Option<LoopGuardLevel>,
        api: &str,
        provider: &str,
    ) -> LoopGuardConfig {
        let mut config = LoopGuardConfig::for_model(api, provider, level);
        config.tail_window = self.guard_tail_window;
        config.max_unit = self.guard_max_unit;
        config.check_stride = self.guard_check_stride;
        config.short_max_unit = self.guard_short_max_unit;
        config.short_min_repeated_chars = self.guard_short_min_repeated_chars;
        config.long_min_repeated_chars = self.guard_long_min_repeated_chars;
        config.segment_char_cap = self.guard_segment_char_cap;
        config.segment_min_norm_chars = self.guard_segment_min_norm_chars;
        config.segment_window = self.guard_segment_window;
        config.segment_similarity = self.guard_segment_similarity;
        config.segment_min_count = self.guard_segment_min_count;
        config.segment_min_cluster = self.guard_segment_min_cluster;
        config.lex_novelty_window = self.guard_lex_novelty_window;
        config.lex_stall_novelty_floor = self.guard_lex_stall_novelty_floor;
        config.lex_stall_min_run = self.guard_lex_stall_min_run;
        config.max_attempts = self.guard_max_attempts;
        config
    }
}

//! The `lanes.*` values `frank config show` reads, split from lanes.rs to keep that file within its size ratchet. It also carries the `lanes.reclaimGraceMinutes` and derived-path branches moved from lanes.rs.

use super::*;
use crate::lanes::{LanesSettings, RefillSource};

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    if id == "lanes.reclaimGraceMinutes" {
        return Some(
            settings
                .get::<LanesSettings>()
                .reclaim_grace_minutes
                .to_string(),
        );
    }
    if matches!(
        id,
        "lanes.targetDir" | "lanes.warmTargetDir" | "lanes.retroLedger"
    ) {
        return Some(crate::gate::derived_value(settings, id));
    }
    let lanes = settings.get::<LanesSettings>();
    Some(match id {
        "lanes.maxDepth" => lanes.max_depth.to_string(),
        "lanes.reviewRequiredPasses" => lanes.review_required_passes.to_string(),
        "lanes.maxTotal" => lanes.max_total.to_string(),
        "lanes.rootReserve" => lanes.root_reserve.to_string(),
        "lanes.checkoutWorkers" => lanes.checkout_workers.to_string(),
        "lanes.cpuBudgetPercent" => lanes.cpu_budget_percent.to_string(),
        "lanes.cpuSampleSecs" => lanes.cpu_sample_secs.to_string(),
        "lanes.laneCpuCapPercent" => lanes.lane_cpu_cap_percent.to_string(),
        "lanes.keepSettled" => lanes.keep_settled.to_string(),
        "lanes.keepResultDays" => lanes.keep_result_days.to_string(),
        "lanes.worktreeKeepHours" => lanes.worktree_keep_hours.to_string(),
        "lanes.casualtyKeepSecs" => lanes.casualty_keep_secs.to_string(),
        "lanes.compactAboveBytes" => lanes.compact_above_bytes.to_string(),
        "lanes.followPollMs" => lanes.follow_poll_ms.to_string(),
        "lanes.childReapPollMs" => lanes.child_reap_poll_ms.to_string(),
        "lanes.childResultWaitSecs" => lanes.child_result_wait_secs.to_string(),
        "lanes.yieldJobWaitSecs" => lanes.yield_job_wait_secs.to_string(),
        "lanes.yieldNudgeRearms" => lanes.yield_nudge_rearms.to_string(),
        "lanes.budgetGraceSecs" => lanes.budget_grace_secs.to_string(),
        "lanes.yieldNudges" => lanes.yield_nudges.to_string(),
        "lanes.callTimeoutSecs" => lanes.call_timeout_secs.to_string(),
        "lanes.landTimeoutSecs" => lanes.land_timeout_secs.to_string(),
        "lanes.stallSecs" => lanes.stall_secs.to_string(),
        "lanes.liveBytes" => lanes.live_bytes.to_string(),
        "lanes.bigRequestBytes" => lanes.big_request_bytes.to_string(),
        "lanes.requestProgress" => lanes.request_progress.to_string(),
        "lanes.noticeCommandChars" => lanes.notice_command_chars.to_string(),
        "lanes.reviewFindingsBytes" => lanes.review_findings_bytes.to_string(),
        "lanes.maxToolTrees" => lanes.max_tool_trees.to_string(),
        "lanes.toolNice" => lanes.tool_nice.to_string(),
        "lanes.workspaceDir" => lanes.workspace_dir.clone(),
        "lanes.targetDir" => lanes.target_dir.clone(),
        "lanes.warmTargetDir" => lanes.warm_target_dir.clone(),
        "lanes.scratchSweep" => lanes.scratch_sweep.clone(),
        "lanes.laneTargetMaxGb" => lanes.lane_target_max_gb.to_string(),
        "lanes.landStateMaxGb" => lanes.land_state_max_gb.to_string(),
        "lanes.scratchCloneRoots" => lanes.scratch_clone_roots.join(", "),
        "lanes.keepLaneIds" => lanes.keep_lane_ids.join(", "),
        "lanes.settleExclude" => lanes.settle_exclude.join(", "),
        "lanes.commitTrailer" => lanes.commit_trailer.clone(),
        "lanes.reviewBase" => lanes.review_base.clone(),
        "lanes.reviewPaths" => lanes.review_paths.join(", "),
        "lanes.reviewSeat" => lanes.review_seat.clone(),
        "lanes.verifierSeat" => lanes.verifier_seat.clone(),
        "lanes.autoRevive" => lanes.auto_revive.to_string(),
        "lanes.retroAuto" => lanes.retro_auto.to_string(),
        "lanes.retroLedger" => lanes.retro_ledger.clone(),
        "lanes.retroScript" => lanes.retro_script.clone(),
        "lanes.compileCommands" => lanes.compile_commands.join(", "),
        "lanes.workerProcess" => lanes.worker_process.to_string(),
        "lanes.refill" => lanes.refill.to_string(),
        "lanes.pushOnSettle" => lanes.push_on_settle.to_string(),
        "lanes.poolLand" => lanes.pool_land.to_string(),
        "lanes.refillLoadFactor" => lanes.refill_load_factor.to_string(),
        "lanes.refillMaxWaiting" => lanes.refill_max_waiting.to_string(),
        "lanes.refillTarget" => lanes.refill_target.to_string(),
        "lanes.runningTarget" => lanes.running_target.to_string(),
        "lanes.refillSeat" => lanes.refill_seat.clone(),
        "lanes.readOnlySeats" => lanes.read_only_seats.join(","),
        "lanes.scratchWriteSeats" => lanes.scratch_write_seats.join(","),
        "lanes.loopbackListenSeats" => lanes.loopback_listen_seats.join(","),
        "lanes.refillWidth" => lanes.refill_width.clone(),
        "lanes.refillPriority" => lanes.refill_priority.clone(),
        "lanes.refillRetryMs" => lanes.refill_retry_ms.to_string(),
        "lanes.reviveRetryMs" => lanes.revive_retry_ms.to_string(),
        "lanes.providerHoldSecs" => lanes.provider_hold_secs.to_string(),
        "lanes.refillTickSecs" => lanes.refill_tick_secs.to_string(),
        "lanes.refillRetryCap" => lanes.refill_retry_cap.to_string(),
        "lanes.refillFeedSecs" => lanes.refill_feed_secs.to_string(),
        "lanes.refillFeedCommand" => lanes.refill_feed_command.clone(),
        "lanes.refillSource" => RefillSource::join(&lanes.refill_source, ", "),
        "lanes.refillFeedTimeoutSecs" => lanes.refill_feed_timeout_secs.to_string(),
        "lanes.refillMaxUsd" => lanes.refill_max_usd.to_string(),
        "lanes.refillMaxUsagePercent" => lanes.refill_max_usage_percent.to_string(),
        "lanes.refillMaxTokens" => lanes.refill_max_tokens.to_string(),
        "lanes.dailyMaxUsd" => lanes.daily_max_usd.to_string(),
        "lanes.dailyMaxTokens" => lanes.daily_max_tokens.to_string(),
        "lanes.dailyWarnPercent" => lanes.daily_warn_percent.to_string(),
        "lanes.dailySpendRefreshSecs" => lanes.daily_spend_refresh_secs.to_string(),
        "lanes.defaultBudget" => lanes.default_budget.to_string(),
        "lanes.refillDenyModels" => lanes.refill_deny_models.join(", "),
        _ => return None,
    })
}

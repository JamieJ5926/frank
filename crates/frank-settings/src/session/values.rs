use super::*;

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "compaction.enabled" => settings.get::<CompactionSettings>().enabled.to_string(),
        "compaction.reserveTokens" => settings
            .get::<CompactionSettings>()
            .reserve_tokens
            .to_string(),
        "compaction.summaryTokens" => settings
            .get::<CompactionSettings>()
            .summary_tokens
            .to_string(),
        "compaction.thresholdPercent" => settings
            .get::<CompactionSettings>()
            .threshold_percent
            .to_string(),
        "compaction.lengthStopPercent" => settings
            .get::<CompactionSettings>()
            .length_stop_percent
            .to_string(),
        "compaction.thresholdTokens" => settings
            .get::<CompactionSettings>()
            .threshold_tokens
            .to_string(),
        "compaction.laneThresholdTokens" => settings
            .get::<CompactionSettings>()
            .lane_threshold_tokens
            .to_string(),
        "compaction.keepRecentTokens" => settings
            .get::<CompactionSettings>()
            .keep_recent_tokens
            .to_string(),
        "branchSummary.skipPrompt" => settings
            .get::<BranchSummarySettings>()
            .skip_prompt
            .to_string(),
        "branchSummary.reserveTokens" => settings
            .get::<BranchSummarySettings>()
            .reserve_tokens
            .to_string(),
        "branchSummary.maxTokens" => settings
            .get::<BranchSummarySettings>()
            .max_tokens
            .to_string(),
        "retry.enabled" => settings.get::<RetrySettings>().enabled.to_string(),
        "retry.maxRetries" => settings.get::<RetrySettings>().max_retries.to_string(),
        "retry.maxEpisodeRetries" => settings
            .get::<RetrySettings>()
            .max_episode_retries
            .to_string(),
        "retry.baseDelayMs" => settings.get::<RetrySettings>().base_delay_ms.to_string(),
        "retry.maxAgentDelayMs" => settings
            .get::<RetrySettings>()
            .max_agent_delay_ms
            .to_string(),
        "retry.jitterPercent" => settings.get::<RetrySettings>().jitter_percent.to_string(),
        "retry.outageWaitSecs" => settings.get::<RetrySettings>().outage_wait_secs.to_string(),
        "retry.outageProbeMs" => settings.get::<RetrySettings>().outage_probe_ms.to_string(),
        "compaction.summary" => settings.get::<CompactionSettings>().summary.clone(),
        "compaction.summaryModel" => settings.get::<CompactionSettings>().summary_model.clone(),
        "compaction.laneSummaryModel" => settings.get::<CompactionSettings>().lane_summary_model.clone(),
        "compaction.summaryThinking" => settings.get::<CompactionSettings>().summary_thinking.clone(),
        "compaction.userExcerptChars" => settings
            .get::<CompactionSettings>()
            .user_excerpt_chars
            .to_string(),
        "compaction.assistantExcerptChars" => settings
            .get::<CompactionSettings>()
            .assistant_excerpt_chars
            .to_string(),
        "compaction.toolArgsExcerptChars" => settings
            .get::<CompactionSettings>()
            .tool_args_excerpt_chars
            .to_string(),
        "compaction.resultExcerptChars" => settings
            .get::<CompactionSettings>()
            .result_excerpt_chars
            .to_string(),
        "compaction.counterReserveChars" => settings
            .get::<CompactionSettings>()
            .counter_reserve_chars
            .to_string(),
        "compaction.pruneToolResults" => settings
            .get::<CompactionSettings>()
            .prune_tool_results
            .to_string(),
        "compaction.pruneKeepChars" => settings
            .get::<CompactionSettings>()
            .prune_keep_chars
            .to_string(),
        "compaction.pruneBeforeTurns" => settings
            .get::<CompactionSettings>()
            .prune_before_turns
            .to_string(),
        "compaction.pruneMinPercent" => settings
            .get::<CompactionSettings>()
            .prune_min_percent
            .to_string(),
        "compaction.idleSecs" => settings.get::<CompactionSettings>().idle_secs.to_string(),
        "compaction.idleThresholdTokens" => settings
            .get::<CompactionSettings>()
            .idle_threshold_tokens
            .to_string(),
        "session.titleMaxChars" => settings
            .get::<SessionSettings>()
            .title_max_chars
            .to_string(),
        "session.recordRequestContext" => settings
            .get::<SessionSettings>()
            .record_request_context
            .to_string(),
        "session.maxConsecutiveBadReplies" => settings
            .get::<SessionSettings>()
            .max_consecutive_bad_replies
            .to_string(),
        "session.badReplyNudge" => settings
            .get::<SessionSettings>()
            .bad_reply_nudge
            .to_string(),
        "session.maxPauseContinuations" => settings
            .get::<SessionSettings>()
            .max_pause_continuations
            .to_string(),
        "session.parseMinBytes" => settings
            .get::<SessionSettings>()
            .parse_min_bytes
            .to_string(),
        "session.parseMaxWorkers" => settings
            .get::<SessionSettings>()
            .parse_max_workers
            .to_string(),
        "session.claimLeaseWaitSecs" => settings
            .get::<SessionSettings>()
            .claim_lease_wait_secs
            .to_string(),
        "history.maxResults" => settings.get::<HistorySettings>().max_results.to_string(),
        _ => return None,
    })
}

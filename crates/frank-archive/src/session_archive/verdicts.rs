use super::*;

/// How long after its run ended a lane's new PASS still triggers the land queue. An older one is
/// left to `ready_rescue.py`'s timer, so a first backfill does not replay history.
const TRIGGER_WINDOW_MS: i64 = 60 * 60 * 1000;

/// The full head sha a verifier's report names on its claim or PASS line, or `None`. Only a
/// 40-hex token counts: a report naming an abbreviated sha or no sha leaves the verdict row's sha
/// empty.
fn report_head_sha(report: &str) -> Option<String> {
    let full = |sha: String| {
        let sha = sha
            .trim_matches(|c: char| !c.is_ascii_hexdigit())
            .to_ascii_lowercase();
        (sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(sha)
    };
    for line in report.lines() {
        if let Some((word, Some(token))) = crate::claim_check::parse_ready_line(line.trim_start()) {
            if word.eq_ignore_ascii_case("claim") || word.eq_ignore_ascii_case("pass") {
                if let Some(sha) = full(token) {
                    return Some(sha);
                }
            }
        }
    }
    let first = report.trim_start().lines().next().unwrap_or("");
    crate::claim_check::landing_sha(first)
        .and_then(full)
        .or_else(|| reported_head(report).and_then(full))
        .or_else(|| head_sha_of(report).ok().flatten().and_then(full))
}

/// The stamp of a lane's verdict inputs: its resolved transcript's path, size and mtime in nanoseconds,
/// its label, its lane_runs `ready_sha` and `updated_at_ms`, and the build identity whose verdict rule
/// computes the word, so a new build recomputes every lane once. `None` when the transcript cannot be
/// stat'ed, which keeps the lane from being skipped.
fn verdict_stamp(
    resolved: &Path,
    label: Option<&str>,
    ready_sha: Option<&str>,
    updated_at_ms: i64,
) -> Option<String> {
    let meta = std::fs::metadata(resolved).ok()?;
    let mtime_ns = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    let build = frank_types::build_id();
    Some(
        serde_json::json!([
            build.version,
            build.sha,
            resolved.display().to_string(),
            meta.len(),
            mtime_ns.to_string(),
            label,
            ready_sha,
            updated_at_ms
        ])
        .to_string(),
    )
}

/// When the transcript entry that holds a lane's verdict was written: its newest reply that calls `yield`, else
/// its newest reply with text. `None` when there is no such reply or its timestamp is not RFC 3339.
fn verdict_time_ms(path: &Path) -> Option<i64> {
    let session = SessionManager::open_read_only(path).ok()?;
    let entries = session.entries().ok()?;
    let newest = |holds: fn(&AssistantContent) -> bool| {
        entries.iter().rev().find(|entry| {
            matches!(&***entry, SessionEntry::Message(message)
                if matches!(&message.message, Message::Assistant(reply) if reply.content.iter().any(holds)))
        })
    };
    let entry = newest(|block| matches!(block, AssistantContent::ToolCall(call) if call.name == "yield"))
        .or_else(|| newest(|block| matches!(block, AssistantContent::Text(_))))?;
    super::lane_run::parsed_ms(entry.timestamp())
}

/// Writes the `verdict` row of every settled lane of `verifier_seat`: one row per lane, `unit` and `lane`
/// the lane id, `verifier` its label, and `ts` the time of the transcript entry that holds the verdict
/// (`verdict_time_ms`), else the lane's `updated_at_ms`. A re-ingest
/// of the same verdict keeps the existing row and its timestamp, and duplicate rows left by an older
/// append writer are dropped, so the table holds one row per real verdict. The word is
/// `verifier_verdict_word` of the lane's transcript (its report's VERDICT line, else its yield's
/// `status`, a FAIL or BLOCKED word winning). The sha is the lane's `ready_sha`, else the 40-hex
/// head its own report names (`report_head_sha`), else empty: it never comes from the lane's brief, which
/// can name a commit the verifier did not judge. A lane with no word keeps a row with an empty reason, so a lane that settled
/// without a word still counts. When an affirmative FAIL replaces a stored PASS, the superseded PASS is
/// copied to `verifier_verdict_history` at its original timestamp in the same transaction. After the
/// commit, each new PASS (or PASS that just got its sha) of a lane that ended within `TRIGGER_WINDOW_MS`
/// is handed to `queue_ready_head`.
/// Reviewer lanes are not written here: their verdict is
/// `review_runs.verdict_line`, and the program import never touches a lane row. `only_lane` `None` is
/// the whole pass; `Some(lane)` is one settled lane written at daemon settle, which leaves the other
/// lanes' rows and the global orphan deletes alone. Returns the number of lanes recomputed this pass.
pub fn backfill_lane_verdicts(
    conn: &Connection,
    verifier_seat: &str,
    data_dir: Option<&Path>,
    only_lane: Option<&str>,
) -> anyhow::Result<usize> {
    // `updated_at_ms` is the ingest clock, so a lane's age is its run's end.
    let pending = conn
        .prepare(
            "SELECT lane, transcript, label, ready_sha, updated_at_ms, \
             COALESCE(started_ms, 0) + COALESCE(wall_ms, 0) FROM lane_runs l \
             WHERE l.seat = ?1 AND COALESCE(l.state, '') <> 'running' \
             AND (?2 IS NULL OR l.lane = ?2)",
        )?
        .query_map(params![verifier_seat, only_lane], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut verdicts = Vec::new();
    let mut stale_pass: Vec<String> = Vec::new();
    let mut never_checkpointed: HashSet<String> = HashSet::new();
    // Each recomputed lane's stamp, or `None` for a lane whose transcript is torn or unreadable: that
    // lane's stamp is cleared, so it is recomputed on every pass until its transcript reads clean.
    let mut checkpoints: Vec<(String, Option<String>)> = Vec::new();
    let recent_since = chrono::Utc::now().timestamp_millis() - TRIGGER_WINDOW_MS;
    let mut recent: HashSet<String> = HashSet::new();
    for (lane, transcript, label, ready_sha, updated_at_ms, ended_ms) in pending {
        if ended_ms >= recent_since {
            recent.insert(lane.clone());
        }
        // A lane whose stamp still matches and that keeps its verdict row is skipped: no read, no write.
        let path = Path::new(&transcript);
        let resolved =
            frank_session::session::store_caps::resolve_transcript(path).unwrap_or_else(|| path.to_path_buf());
        // A transcript moved to a far copy (`refuse_moved` names it) has no local file to read: the lane
        // keeps its stored row and checkpoint, so its PASS is not invalidated.
        if frank_session::session::transcript_offload::refuse_moved(&resolved).is_err() {
            continue;
        }
        let stamp = verdict_stamp(&resolved, label.as_deref(), ready_sha.as_deref(), updated_at_ms);
        if let Some(stamp) = &stamp {
            let stored: Option<String> = conn
                .query_row(
                    "SELECT stamp FROM verdict_checkpoint WHERE lane = ?1",
                    params![lane],
                    |row| row.get(0),
                )
                .optional()?;
            let has_row: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM verdict WHERE lane = ?1)",
                params![lane],
                |row| row.get(0),
            )?;
            if stored.as_deref() == Some(stamp.as_str()) && has_row {
                continue;
            }
            if stored.is_none() {
                never_checkpointed.insert(lane.clone());
            }
        }
        // Resolve the recorded filename first (`lane_runs` still names the plain `.jsonl` after the sweep
        // compresses it): a lane whose only remaining evidence is the `.zst` sibling still replays.
        // A transcript that cannot be read at all (a moved one was skipped above), or holds a torn record,
        // keeps its stored row verbatim (sha, verifier, pass and ts stand) -- except a stored PASS, which the torn replay cannot stand
        // behind: its surviving report can read PASS while its blocking status is gone, so it is
        // invalidated to NULL pass with an empty reason below. A stored FAIL or NULL row stands verbatim.
        // A readable transcript with no verdict keeps its empty-reason row.
        let bytes = frank_session::session::store_caps::read_transcript(&resolved).ok();
        let intact = bytes.as_deref().is_some_and(|bytes| {
            !frank_session::session::lane_report::has_torn_record(&String::from_utf8_lossy(bytes))
        });
        if !intact {
            checkpoints.push((lane.clone(), None));
            // A lane may hold several verdict rows (PK permits; queued append writer), so ORDER BY ts DESC,
            // rowid DESC picks the current stored word: re-ingest replaces, latest ts is current (metrics
            // precedent), rowid breaks same-ms ties to last inserted. Without it the pick is arbitrary,
            // flipping PASS-invalidation (above) vs preserve-verbatim by insert order.
            let stored_pass: Option<Option<i64>> = conn
                .query_row(
                    "SELECT pass FROM verdict WHERE lane = ?1 ORDER BY ts DESC, rowid DESC LIMIT 1",
                    params![lane],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?;
            if stored_pass == Some(Some(1)) {
                stale_pass.push(lane.clone());
                verdicts.push((lane, label, ready_sha, updated_at_ms, None, String::new()));
            }
            continue;
        }
        checkpoints.push((lane.clone(), stamp));
        let word = frank_session::session::lane_report::verifier_verdict_word(&resolved);
        let word = word.unwrap_or_default();
        let pass = match word.as_str() {
            "PASS" => Some(1),
            "FAIL" => Some(0),
            _ => None,
        };
        let ready_sha = ready_sha.filter(|sha| !sha.is_empty()).or_else(|| {
            frank_session::session::lane_report::report_of(&resolved)
                .as_deref()
                .and_then(report_head_sha)
        });
        let ts_ms = verdict_time_ms(&resolved).unwrap_or(updated_at_ms);
        verdicts.push((lane, label, ready_sha, ts_ms, pass, word));
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // Whole pass only: removes the orphan lane rows (a `session:` fallback that later got its lane record,
    // or a lane the archive no longer holds) and the rows of lanes of other seats, reviewer lanes included.
    if only_lane.is_none() {
        tx.execute(
            "DELETE FROM verdict WHERE lane IS NOT NULL AND lane NOT IN \
             (SELECT lane FROM lane_runs WHERE seat = ?1)",
            params![verifier_seat],
        )?;
        tx.execute(
            "DELETE FROM verdict_checkpoint WHERE lane NOT IN (SELECT lane FROM lane_runs WHERE seat = ?1)",
            params![verifier_seat],
        )?;
    }
    // A torn replay invalidates the lane's stored PASS by lane, not by its primary key: archive_lanes
    // rewrites lane_runs.updated_at_ms, so the stored PASS row's ts no longer matches the lane's row
    // key and would survive beside the replacement row.
    for lane in &stale_pass {
        tx.execute("DELETE FROM verdict WHERE lane = ?1 AND pass = 1", params![lane])?;
    }
    // The (lane, sha) of each PASS this pass recorded for a recent lane.
    let mut passed: Vec<(&str, &str)> = Vec::new();
    for (lane, label, ready_sha, ts_ms, pass, word) in &verdicts {
        let trigger = ready_sha
            .as_deref()
            .filter(|sha| !sha.is_empty() && *pass == Some(1) && recent.contains(lane));
        // The lane's verdict is one row per (lane, verifier, pass, reason): keep the first matching
        // row and its timestamp, so a re-ingest neither appends a row nor moves ts, and drop any
        // duplicate rows an older append writer left behind. Read oldest first so the first row's ts
        // stands; a changed verdict replaces the lane's row at this pass's timestamp.
        let stored: Vec<(i64, String, Option<i64>, String, Option<String>)> = {
            let mut statement = tx.prepare(
                "SELECT rowid, sha, pass, reason, verifier FROM verdict WHERE lane = ?1 \
                 ORDER BY ts, rowid",
            )?;
            let rows = statement.query_map(params![lane], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        // Replay never replaces a recorded FAIL with anything but an affirmative FAIL: a report-format
        // mismatch (an emphasis spelling the older reader missed), a partial transcript, or a replay with
        // no verdict must not let the stored blocking verdict disappear. A lane with no stored
        // FAIL row is still rewritten by any replay.
        let stored_fail = stored.iter().any(|(_, _, stored_pass, _, _)| *stored_pass == Some(0));
        if stored_fail && *pass != Some(0) {
            continue;
        }
        let kept = stored
            .iter()
            .find(|(_, _, stored_pass, stored_reason, stored_verifier)| {
                *stored_pass == *pass && stored_reason.as_str() == word.as_str() && stored_verifier == label
            });
        if let Some((kept_rowid, kept_sha, _, _, _)) = kept {
            for (rowid, _, _, _, _) in &stored {
                if rowid != kept_rowid {
                    tx.execute("DELETE FROM verdict WHERE rowid = ?1", params![rowid])?;
                }
            }
            let sha = ready_sha.as_deref().unwrap_or("");
            if kept_sha.as_str() != sha {
                tx.execute("UPDATE verdict SET sha = ?1 WHERE rowid = ?2", params![sha, kept_rowid])?;
                passed.extend(trigger.map(|sha| (lane.as_str(), sha)));
            } else if never_checkpointed.contains(lane.as_str()) {
                // A settle-time row has no checkpoint yet: this first pass that sees it triggers the
                // PASS queue too, in case the settle trigger ran before the writer was eligible.
                passed.extend(trigger.map(|sha| (lane.as_str(), sha)));
            }
            continue;
        }
        // An affirmative FAIL replaces a stored PASS: keep the superseded authoritative PASS in
        // its own history table at its original timestamp before the current row is replaced.
        // `!stored_fail` keeps this to a genuine PASS -> FAIL transition, not a rewrite of an
        // existing FAIL; a replay with no stored PASS inserts nothing.
        if *pass == Some(0) && !stored_fail {
            tx.execute(
                "INSERT OR IGNORE INTO verifier_verdict_history \
                 (unit, sha, ts, pass, reason, verifier, lane) \
                 SELECT unit, sha, ts, pass, reason, verifier, lane FROM verdict \
                 WHERE lane = ?1 AND pass = 1 ORDER BY ts, rowid LIMIT 1",
                params![lane],
            )?;
        }
        tx.execute("DELETE FROM verdict WHERE lane = ?1", params![lane])?;
        tx.execute(
            "INSERT INTO verdict (unit, sha, ts, pass, reason, verifier, lane) \
             VALUES (?1, COALESCE(?2, ''), \
             strftime('%Y-%m-%dT%H:%M:%fZ', ?3 / 1000.0, 'unixepoch'), ?4, ?5, ?6, ?1)",
            params![lane, ready_sha, ts_ms, pass, word, label],
        )?;
        passed.extend(trigger.map(|sha| (lane.as_str(), sha)));
    }
    for (lane, stamp) in &checkpoints {
        match stamp {
            Some(stamp) => tx.execute(
                "INSERT OR REPLACE INTO verdict_checkpoint (lane, stamp) VALUES (?1, ?2)",
                params![lane, stamp],
            )?,
            None => tx.execute("DELETE FROM verdict_checkpoint WHERE lane = ?1", params![lane])?,
        };
    }
    tx.commit()?;
    // The archive records no directory, so the daemon's roster names it. The pass's inputs carry no
    // settings, so this is the default `daemon.dir` beside `data_dir`.
    if let Some(agent_dir) = data_dir.and_then(Path::parent) {
        let daemon_dir = agent_dir.join("daemon");
        for (lane, sha) in passed {
            if let Some(project) = lanes_tsv::lane_project(&daemon_dir, lane) {
                super::queue_ready_head(agent_dir, &project, sha);
            }
        }
    }
    Ok(verdicts.len())
}

/// Rebuilds one lane's `lane_runs.report` from its final transcript: it clears the stored report, then refills
/// it through `backfill_lane_reports` for this lane alone, granting a write when the lane's record holds one.
fn rebuild_lane_report(
    conn: &Connection,
    lane: &str,
    record: Option<&LaneRecord>,
    report_page_bytes: usize,
) -> anyhow::Result<()> {
    conn.execute("UPDATE lane_runs SET report = NULL WHERE lane = ?1", params![lane])?;
    let mut write_granted = HashSet::new();
    if record.is_some_and(|record| record.write) {
        write_granted.insert(lane.to_owned());
    }
    super::review::backfill_lane_reports(conn, report_page_bytes, &write_granted, Some(lane))?;
    Ok(())
}

/// Writes a settled verifier lane's `verdict` row and `lane_runs.report` at daemon settle through
/// the same backfills the archive pass runs: it synthesizes the lane's `lane_runs` row from its
/// transcript when no pass has archived it yet (the parse `synthesize_lane_run` gives a reviewer),
/// fills its report and runs `backfill_lane_verdicts` for this lane alone, then returns the head a
/// PASS triggers the land queue for. `None` when the transcript cannot be read or the row is not a
/// verifier lane.
pub fn ingest_verdict_lane(
    conn: &Connection,
    lane: &str,
    transcript: &Path,
    record: Option<&LaneRecord>,
    verifier_seat: &str,
    playbook_of: fn(&str) -> Option<String>,
    report_page_bytes: usize,
) -> anyhow::Result<Option<String>> {
    let resolved = resolve_transcript(transcript).unwrap_or_else(|| transcript.to_path_buf());
    if read_transcript(&resolved).is_err() {
        return Ok(None);
    }
    // A row reserved before its transcript existed (a `task` child waiting for placement) is a
    // transcript-less stub with a seat already set: it needs the same synthesis as a missing row.
    let stored: Option<(Option<String>, String)> = conn
        .query_row(
            "SELECT seat, transcript FROM lane_runs WHERE lane = ?1",
            params![lane],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let needs_synth = match &stored {
        None => true,
        Some((seat, stored_transcript)) => {
            seat.is_none()
                || stored_transcript.is_empty()
                || resolve_transcript(Path::new(stored_transcript)).as_deref() != Some(resolved.as_path())
        }
    };
    if needs_synth
        && let Some(run) = super::review::synthesize_lane_run(&resolved, lane, record, verifier_seat, playbook_of)
        && run.seat.as_deref() == Some(verifier_seat)
    {
        let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        super::lane_run::upsert_lane(&tx, &run, now_ms)?;
        tx.commit()?;
    }
    let seated: Option<String> = conn
        .query_row("SELECT seat FROM lane_runs WHERE lane = ?1", params![lane], |row| row.get(0))
        .optional()?
        .flatten();
    if seated.as_deref() != Some(verifier_seat) {
        return Ok(None);
    }
    if let Some(record) = record {
        super::review::store_run_windows(conn, std::slice::from_ref(record))?;
    }
    // Rebuild the report from the final transcript (a revive can append a new result to the same file).
    rebuild_lane_report(conn, lane, record, report_page_bytes)?;
    backfill_lane_verdicts(conn, verifier_seat, None, Some(lane))?;
    // Leave the checkpoint to the next archive pass, so that pass still triggers the PASS queue if
    // the settle trigger ran before the lane that reported the head was eligible.
    conn.execute("DELETE FROM verdict_checkpoint WHERE lane = ?1", params![lane])?;
    super::verdict_pass_head(conn, lane)
}

/// Writes the `lane_runs.report` of one settled lane from its final transcript, for any seat but
/// the verifier (`ingest_verdict_lane` does it for the verifier with its verdict write). The daemon
/// calls it at settle so a finished lane's report is readable at once instead of after the next
/// archive pass. A transcript that cannot be read leaves the row as it is; a later pass's
/// `backfill_lane_reports` picks it up.
pub fn ingest_lane_report(
    conn: &Connection,
    lane: &str,
    transcript: &Path,
    record: Option<&LaneRecord>,
    report_page_bytes: usize,
) -> anyhow::Result<()> {
    let resolved = resolve_transcript(transcript).unwrap_or_else(|| transcript.to_path_buf());
    if read_transcript(&resolved).is_err() {
        return Ok(());
    }
    // A queued lane that a pass archived before its session existed holds a stub row with an empty
    // transcript (`mark_lane_settled` keeps the stored path on conflict), so the row takes the path
    // the daemon settled from; `backfill_lane_reports` reads the stored path, not the given one.
    conn.execute(
        "UPDATE lane_runs SET transcript = ?2 WHERE lane = ?1 AND COALESCE(transcript, '') = ''",
        params![lane, transcript.to_string_lossy()],
    )?;
    rebuild_lane_report(conn, lane, record, report_page_bytes)
}

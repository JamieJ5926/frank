-- One row per finished job. The columns below say what became of a landed builder job's work, computed by
-- tools/lane-success.py --fill-results from Git and the archive (no model call). The job's own labels are the
-- columns job_labels.rs lists and writes; the archive adds them when it opens the store. A row with an empty
-- landed_sha has labels only: the job did not land, or the fill has not reached it yet.
-- follow_up_7d: held | repaired | taken_back | too_early | not_known
-- result_class: confirmed_gain | unconfirmed | no_gain | regression_or_breakage ('' when not a speed job or not read)
-- result_confirmed_by: verifier | second_run | nobody | '' (not read)
-- result_source: report | '' (not read)
CREATE TABLE IF NOT EXISTS lane_results (
  lane TEXT PRIMARY KEY,
  landed_sha TEXT NOT NULL DEFAULT '',
  first_main_ms INTEGER,
  follow_up_7d TEXT NOT NULL DEFAULT '',
  follow_up_commit TEXT NOT NULL DEFAULT '',
  follow_up_ms INTEGER,
  follow_up_evidence TEXT NOT NULL DEFAULT '',
  checked_ms INTEGER,
  result_class TEXT NOT NULL DEFAULT '',
  result_metric TEXT NOT NULL DEFAULT '',
  result_unit TEXT NOT NULL DEFAULT '',
  result_before REAL,
  result_after REAL,
  result_confirmed_by TEXT NOT NULL DEFAULT '',
  result_source TEXT NOT NULL DEFAULT '',
  changed_added INTEGER,
  changed_removed INTEGER,
  changed_files INTEGER
);

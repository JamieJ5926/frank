# Weekly model outcomes from recorded work

`python3 tools/model-weekly.py --days 7` prints two Markdown tables: settled
lanes grouped by `(seat, model)`, then bug-fix and feature units grouped by the
[models that worked on them](#units-by-model-mix). `--days N` selects the last N
days; `--since YYYY-MM-DD` selects a local-calendar start instead.
`--reference MODEL` changes the model used for the equal-lander summary (default
`claude-sonnet-5-6`). `--count` prints only the settled-lane count for a numeric
use-signal check. The script makes no model API calls and spawns no lanes.

## Weekly schedule

The tracked `model-weekly` schedule runs
`python3 tools/model-weekly.py --days 7` directly every 604800 seconds (one
week), with `HOME` and `FRANK_CODING_AGENT_DIR` set to the operator's paths in
the command. Successful runs need no agent. The schedule is checked in for
setup or sync; this change does not register it live. See the
runbook for the exact command and where to
find its output.

## Definitions

These describe the first table.

- **Settled lanes** are `lane_runs` rows started in the window whose state is
  `completed`, `failed`, `blocked`, `cancelled`, or `budget`.
- For writer seats, **landed/completed share** is the percentage of settled
  writer lanes whose selected head (`landed_sha`, then `claimed_head`,
  `ready_sha`, then `head`) is an ancestor of `origin/main`. For other seats,
  it is the completed share of settled lanes. The numerator and denominator
  are printed beside the percentage. Known fault: this share, and the
  equal-lander line built on it, counts too many writer lanes as landed. A lane
  that recorded no commit of its own falls back to `head`, which can be the
  commit it started from and so already on `origin/main`.
- **First-review FAIL share** uses the earliest `review_runs` row for the
  writer's unit, ordered by `started_ms` and then `id`, with `FAIL` or `FINDINGS`
  counted as failure and `PASS` as pass. A unit's later writer attempts share
  that first review and are not counted again. Rows without a recognized verdict
  are excluded from both numerator and denominator. Judge and read-only lanes
  do not contribute to this writer metric.
- **Cost USD** sums `metrics.sqlite.call.cost_nano` for `copied = 0` calls,
  matched by each lane's `session_id`, plus all in-window descendant lanes.
  If a lane has no matched call rows, its recorded `lane_runs.cost_nano` is
  used once as a fallback. Each table row reports its own lane tree; nested
  rows can therefore overlap, and the summary sums those row-level attributed
  costs. These are
  recorded/catalog costs, not a new bill or a model API measurement.
- **Top recorded failure cause** is the most frequent non-empty
  `lane_runs.failure_cause` in that model/seat group.

The line below the first table compares writer lanes by model, requiring at
least five settled writer lanes. It names the lowest attributed cost per settled writer lane among
models whose origin/main landing rate is at least the reference model's rate;
otherwise it prints `INSUFFICIENT SAMPLE`. A model none of whose catalog providers
is switched on (`frank provider off` sets `disabledProviders`, which the script
reads) is not picked, and its row in the first table reads `<model> (off)`.
An archive stub (`lane:<lane>` session, no model) whose transcript is also
the transcript of a real run with a model is the same run, so it is not counted:
the run is one settled lane, once. The real run may have started before the window,
and a `.zst` spelling of the transcript matches its plain spelling. An archive stub
with no real run on its transcript stays listed as `(none: archive stub; no real run
on record)`. `(none: no model on record)` is any other lane with no model. Neither is
picked. The cheapest-pick line names the settled writer lane count beside the model,
e.g. `tencent/hy4.1-flash (9 settled writer lanes)`; that count and its cost use only
writer lanes (`is_code`), the same filter as the pick.
The comparison is descriptive, not causal: seats, task mix, helper models, and
recording gaps differ.

## Units by model mix

The second table counts bug-fix and feature units only. A unit is a unit name
(its label when it has none). Each writer lane of that name in the window is one
attempt at the unit, whether it has settled or is still running, so a unit retried
after a failed attempt counts once, with all its attempts. A running attempt adds
its models and cost to the unit at once; it counts as landed only once its commit
is recorded and an ancestor of `origin/main`.
A child of any writer other than a lead is a helper, not an attempt, even when
its label repeats a unit's name.

The first attempt from a `bug-fixer` or `feature-builder` seat makes the unit a
bug fix or a feature. Units without such an attempt, and lanes with neither name
nor label, are left out.

Each row is one combination of:

- **kind**: `bug-fix` or `feature`.
- **owner models**: `lane_runs.model` of every attempt.
- **implementer models**: the models of the attempts' direct child lanes with
  seat `implementer`, or `none` without such a child.
- **reviewer models**: `review_runs.model` for reviews that name the unit as
  `parent_unit` or whose lane is an attempt's child, or `none` without a review.
- **thinking**: the levels recorded in `lane_runs.thinking` for the attempts
  (`owner`) and for the implementers.
- **reviewer thinking**: the levels recorded in `review_runs.thinking` for the
  same reviews, or `none` when there is no review or no recorded level.

Thinking levels are shown as recorded, never inferred. Several values in one cell
are sorted and separated by commas. A lane with no recorded value shows
`not recorded`.

The measures are:

- **Units started**: every unit in the group, including failed, cancelled and
  still running ones.
- **Units landed**: units where any attempt recorded a commit (`landed_sha`,
  `claimed_head` or `ready_sha`) that is an ancestor of `origin/main`. Unlike the
  first table, it does not fall back to `head`.
- **First-review failures**: units whose first review failed, out of the units
  whose first review has a recognized verdict. The first review is the earliest
  one across all attempts, by the first table's order. A unit with no settled
  attempt is not in this figure.
- **Median minutes, start to landing**: the median time from the first attempt's
  `started_ms` to the unit's earliest `landed_at_ms`, over the units with a
  recorded landing time, so it includes failed attempts, the gaps between
  attempts and the wait to land. Fewer units have that time than count as landed.
  `updated_at_ms` is not used, because it is the time the archive last wrote the
  row, not the time the lane finished.
- **Cost USD per landed unit**: the recorded cost of every started unit in the
  group, each summed over all its attempts and their descendants, divided by the
  units landed. It is `n/a` when none landed.

A row with fewer than five started units prints `too few to judge` in place of
its cost and percentages, and keeps its counts and median. The table names no
winner.

## Data sources

The live databases are opened with SQLite `mode=ro`; neither database is copied
or modified. If the agent directory has an empty `data/metrics.sqlite`, the
script uses the existing agent-level `metrics.sqlite` containing `call` rows.

## Selected baseline: 7-day snapshot

Local time: 2026-12-29 15:39:59 NZDT. Command:
`python3 tools/model-weekly.py --days 7` (exit 0). Selected `bug-fixer` rows:

| Model | Settled lanes | Landed | First-review FAIL | Attributed USD | Top recorded failure |
| --- | ---: | ---: | ---: | ---: | --- |
| claude-sonnet-5-6 | 1411 | 79.6% (1123/1410) | 11.2% (47/419) | 5139.2955 | machinery (61) |
| claude-opus-5-6 | 69 | 97.1% (67/69) | 10.9% (6/55) | 635.4787 | none recorded |
| deepseek-v4.1-flash | 115 | 79.1% (91/115) | 30.5% (18/59) | 282.1756 | machinery (12) |
| deepseek/deepseek-v4.1-flash | 67 | 79.1% (53/67) | 21.9% (7/32) | 58.2581 | stopped (18) |
| deepseek/deepseek-v4.1-flash-1214 | 161 | 73.3% (118/161) | 41.4% (46/111) | 324.7982 | machinery (79) |

The line below the first table is for **all writer seats**, not just `bug-fixer`:

> Cheapest equal-lander: nemochonk — 55.6% landed, $0.0148 per settled writer lane; reference claude-sonnet-5-6 38.7%.

This snapshot is descriptive, not causal: seats, task mix, helper models, and
recording gaps differ.

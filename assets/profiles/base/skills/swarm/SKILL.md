---
name: swarm
description: "Fan out N parallel workers, drain them, and return one report. Use for /skill:swarm, 'swarm this', or parallel coverage, races, gauntlets, and exploration."
---

# Swarm

## Start

Open a todolist with one entry per phase before launching anything.

1. Frame
2. Fan out
3. Aggregate
4. Report

## Phase A: Frame

1. State the done predicate and the artifact or report the swarm must return.
2. Choose the shape. Partition into slices, race N workers on identical briefs, or mix both. For a race or mixed shape, declare `first pass`, `rank all`, or `best-of` before spawning.
4. Pick the worker seat by what the worker does. A worker that reads, searches, maps code or runs read-only command lookups is `agent: "explorer"`. A worker that runs read-only timing commands or writes its own research file is `agent: "researcher"` (a `researcher` builds nothing, so build checks stay with the parent or the writing Frank unit). Only a worker that edits files gets a seat with `edit` or `write`, such as `implementer`. A seat with `edit` or `write`, the default `task` seat included, gets its own git worktree and its own cargo target clone. A read-only seat runs in the checkout with neither, so a reading swarm never uses a writing seat. The seat's role sets the model. Root chat may set `effort` or `model` per worker for the job; a lane caller (inside a Frank unit, lead or any `task` child) must omit `model`, `effort`, `preset`, `profile` and `reviewers` on `task` items because Frank refuses them from lanes. If a `task` call to `researcher`, `implementer` or `planner` is refused as switched off, use `explorer` for read-only workers and do the edits yourself, or switch the seat on first with `frank role on <name>`.
5. Give each worker its own writable output when it writes. When workers verify or measure commits, each brief names the exact SHAs. A measurement brief also names the method (sample count, what one sample is, order). The worker records both in its result.

## Phase B: Fan out

Spawn all N workers in one `task` call, each item with the step 4 seat in `agent`. Root spawns explorers itself; a `researcher` fanning out inside its own assigned brief also spawns its helpers itself in one flat batch: `researcher` helpers whose text starts `One side of a wide search`, and `explorer` workers only for a slice that reads local files. An `explorer` has no `task` tool, so the swarm stays one level deep, and read-only workers get no worktree. A `researcher` caller spawns `researcher` helpers only as its wide search sets them: a helper starts nobody, so swarms never nest, and the caller synthesises the replies itself (no synthesizer child). A `researcher` with no `task` tool (depth 2 by default) covers the sides itself, one after another; only one that has `task` sends helpers. When slices need a planning lead, the lead is `agent: "planner"`, which can spawn explorers and cannot edit. Lane callers omit `model` and `effort` on every item; never name unrelayed model ids on `reviewers:` or `panel for` lines in briefs passed down from a lane.

### Research breadth from a researcher

When a `researcher` brief spans three or more independent sources, repositories or queries inside its one assigned question (or explicitly asks for a swarm or wide breadth), the `researcher` runs this flat fan-out itself with `agent: "researcher"` helpers, each text starting `One side of a wide search` (3-6 slices normally, up to 8 for an explicit wide ask; more than four slices use `dispatch: stream` with `concurrency: 4`; disjoint sub-slices inside its own scope; respect the brief's `Sources:` line and any effective `Research: off`). Caller-level fan-out across sub-questions still belongs to the Frank unit, track lead or root. `explorer` lacks `web_search` and `webfetch`, so the `researcher` runs those calls itself in parallel batches. A narrow 1-2 lookup brief does not swarm. Give each worker its own entropy seed (see `Research entropy seeds` below).

Every brief stands alone. Include the goal, scope, exact slice or race arm, how to verify, and what to report. Reports use `PASS`, `ISSUES`, or `BLOCKED` with evidence. A worker that can prove a defect reports `ISSUES` and lists every issue it can prove, not only the first.

If a worker drops out, proceed with N-1 and note it.

### Research entropy seeds

For research or exploratory swarms (any slice hunting external facts, papers, benchmarks, forums or techniques), workers given the same open question converge on the same top search hits. Break that before spawning:

1. Give each worker an `Entropy seed:` line naming ONE source pool and ONE sub-angle, mechanism or failure mode to test. Never give two research workers the same seed, and have each report before it reads the others' summaries. Pools: independent search indexes, blogrolls and link graphs, archives and library scans, forums, or sites in the topic's own language. Choose by topic fit; never force an irrelevant pool.
2. Rare-source floor: each research worker cites at least two sources that are neither a top general search result nor an official docs homepage (a specific paper or PDF, an older forum thread, a personal blog, an archived page). Each finding gives its exact URL, a short verbatim quote and a date.
3. Two workers citing the same URL, or quoting each other's summary, count as one source.
4. Before a contested claim is labelled proven or recommended, include one dissenting check (a failed replication, a benchmark criticism, a negative report), or record `no dissenting evidence found`.

Spawn these workers as the wide search above does: one `task` call with `agent: "researcher"` (`explorer` for a slice that reads only local files), or `dispatch: stream` with `concurrency: 4` above four.

## Phase C: Aggregate

Read the terminal results. Drop a result that does not record the SHAs and method its brief names, and respawn that worker once. After a second miss, record a gap. A gap does not count as a pass. For coverage, every required slice needs a result. For a race, apply the selection rule declared up front. Use first pass, rank all, or best-of. Do not paste raw worker dumps.

## Phase D: Report

Return one consolidated in-chat report with the table, issue one-liners, gaps or dropouts, and the race rule when used.

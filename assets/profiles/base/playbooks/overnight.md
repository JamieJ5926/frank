### Overnight work

`origin/<trunk>` is this repo's trunk; find it with `git symbolic-ref refs/remotes/origin/HEAD` (or the `update.branch`/`land.targetRef` setting): `origin/main` on a main-trunk repo, `origin/master` on a master-trunk repo.

Use when the user says "overnight work" (or "run overnight", "work the queue while I'm away"). That phrase is the user's word for the root to keep work running all night. The root refills the work itself: each time a unit settles, it launches the next one. No script does it, and `lanes.refill` stays off. No question goes to the user until the morning note.

**Exit condition:** the pool store has no `pending` or `running` unit, or the spend cap is reached, or the gate says HOLD three checks in a row. Then stop (step 4) and write the morning note.

All paths are from the project's own checkout (its root). The pool store, written `<pool-store>` below, is `program.store` in `frank config show`. A step marked (project tool) names a tool not shipped here: if absent, stop and report BLOCKED with its name.

## Workers
The root launches every unit itself with `task`, and launches the next one as soon as one settles. It also starts a `diagnose` lane for a failed unit and a `verifier` for a landed one. A `task` call to a seat that is switched off is refused; start that lane by name with `frank lane spawn --role <seat>` instead, or switch the seat on with `frank role on <seat>`. The root never writes product code.

## 1. Before the first launch
1. `python3 overnight-gate.py` (project tool) must print `GO`. On `HOLD`, launch nothing and report the line.
2. `frank --version` against `git rev-parse --short=8 origin/<trunk>`. If they differ, run `frank update` once and wait for it.
3. Clean the queue, so nothing landed is done twice:
   - `frank orch --store <pool-store> unit list --state pending` (project tool)
   - for each unit, `gh issue view N --json state,labels`; a closed issue or one a trunk commit already serves (`git log origin/<trunk> --oneline --grep='#N'`) is set aside with `frank orch --store <pool-store> unit set <unit> --state landed` (project tool).
4. Fill the queue in this order, each issue with `python3 issue-brief.py --store <pool-store> N` (project tool; add `--diagnose-first` when it refuses for naming no code file; run with `--dry-run` first and read the line):
   - open `bug` `p1`, oldest first (`gh issue list --state open --label bug --label p1`);
   - then open `bug` `p2`;
   - then issues labelled `ready`.
   Read `issue-brief.py`'s line for each issue. `FIXED-ON-MASTER <sha>` means the work is done and unverified: do not queue it; spawn one `verifier` lane (`shared: true`) that runs the issue's done-when on the installed binary and comments PASS, FAIL or BLOCKED; the root closes on PASS.
   The root picks from this list and launches by hand, and tops it back up on each wake. Units that edit one file run one after another, never together.
   Skip an issue labelled `needs-user` or `landed`, and any issue whose decision is the user's. Two units that edit `crates/frank-settings/src/`, the settings page or `settings-category.py` (project tool) are not queued in the same night's first batch: they go stale against each other.
5. Spend cap: `frank config show | grep -E '^lanes\.(dailyMaxUsd|dailyMaxTokens)'`. If the user gave a number for the night, then before the first launch write the old value of `lanes.dailyMaxUsd` (dollars) or `lanes.dailyMaxTokens` (tokens) into the morning note, `frank config set <key> <number>`, and `frank daemon reload --force` (a plain reload onto the same build does nothing). At that cap the daemon refuses every new lane, whoever starts it; running lanes go on. It counts the whole daemon's completed calls since local midnight, earlier work that day included, and restarts at local midnight. Dollars count metered (API-billed) calls only, not plan-covered ones; tokens count input plus output of every call. For a number for the night, at your first wake after midnight set the key to that number minus what the night spent before midnight, and `frank daemon reload --force`. `frank usage --since <A>h --until <B>h` gives the spend: A is the hours since the first launch, rounded up; B the whole hours since midnight (at 0, drop `--until`). Read `cost` for dollars, `input` plus `output` for tokens; it includes plan-covered calls, so it errs toward stopping early. If nothing is left, set 0.01 dollars or 1 token, never 0 (no cap), and stop (step 4). With no number from the user, change no cap; if both daily keys are 0, the first line of the morning note says the night has no spend ceiling.

## 2. Start
1. After step 2's reload, launch the first units with one `task` call, each named by its unit id, up to the number the user gave or else `task.width.med` at once. After each launch, `frank orch --store <pool-store> unit set <unit> --state running` (project tool). When its lane ends, if `frank orch --store <pool-store> unit list --state running` still lists it, `unit set <unit> --state done` when it reported `READY`, else `--state failed`.
2. `frank daemon status` shows the build the live daemon runs. `frank update` does not swap the live daemon while lanes run, so it can be older than `frank --version`. Make the daemon re-read settings and take the installed build with `frank daemon reload`. Do it **before** any unit is running: a reload waits up to `daemon.drainSecs` (600) for running turns and lanes, and admits no new lane while it waits, so every unit's child spawn is refused for that time. After it, `frank daemon status` must print the installed build.
3. Start the sonar: one `babysitter` lane in sonar mode, named `Sonar`, brief `mode: sonar`, no repository to poll, read-only, for the whole run (seat file section "Sonar mode"). It probes lanes, capacity, landing, queue and the tripwire every 10 minutes and sends the root a line over `hub` only when something changed. Read its lines on each wake and turn each finding into a unit or a fix; respawn it first if it settles.

## 3. The loop: one wake, one drain
The root is woken by a job ending, never by a timer or a poll.
1. For each running unit, start one background job: `frank lane wait <lane> --timeout 7200` (bash `async: true`). A lane that ends wakes the root.
2. On each wake:
   a. Read the lane: `frank lane show <lane> --report`. Trust the branch and the gate line, not the summary.
   b. `READY <sha>`: the daemon lands a unit's lane itself when `task.autoLand` is on (`crates/frank-daemon/src/lanes/runtime.rs`, `land::land_deferred` at the top-level settle), so first check `git merge-base --is-ancestor <sha> origin/<trunk>`. If it is not on the trunk (a STALE or refused landing, or a READY the daemon's claim check refused), land it by hand: find the branch with `git branch -r --contains <sha>` (the lane row's branch is not always the pushed one), `git fetch origin`, then `git merge-tree --write-tree origin/<trunk> origin/<branch>`. Clean: `env -u LAND_TRANSCRIPT land-batch.sh origin/<branch> --name <unit>-batch` (project tool). Run **one batch at a time**; put every head that is ready now into the same call. A `STALE` result is run again once on the new the trunk. A conflict goes to a `rebase-branch` unit.
   c. Not READY (failed, budget, BLOCKED): comment the reason on the issue in one line. A unit that failed twice gets one `diagnose` lane, then is left; never launch it a third time.
   d. After a landing: `git merge-base --is-ancestor <sha> origin/<trunk>`, then `frank orch --store <pool-store> unit set <unit> --state landed --sha <sha>` (project tool), and comment the sha on the issue. Label the issue `landed`; close it only when its done-when was run on the installed binary.
   e. Refill: launch the next units yourself for every one that settled, then start `frank lane wait` jobs for them.
3. Every fifth landing, or when no lane runs: `frank update` if `frank --version` is behind the trunk, then run each newly landed unit's done-when on the installed binary. A unit that fails there gets a new `bug` issue with the command and output, and its own issue is reopened.
4. Every decision that is the user's is parked: write it with its default into the morning note and go on. Never ask mid-run.

## 4. Stop
Every exit, a gate HOLD included:
1. Launch no further unit or lane. Never cancel a running one.
2. Wait for the running lanes and drain them as in step 3, starting nothing.
3. Only then put a cap changed in step 1.5 back to its old value with `frank config set`, and `frank daemon reload --force`.
4. `frank update` if behind; run the outstanding done-whens.

## 5. Morning note
Write `<date>-overnight.md` in the project's handoff directory and give the user the same text:
- one line: units landed, failed, parked; spend (`frank usage` for the window); installed build;
- a table of landed units: issue, sha, what changes for him, verified on the installed binary or not;
- failed units with the one-line reason and what was tried;
- parked decisions as "ask | default if you say nothing";
- anything a unit did outside its rules (copied a login, touched the user's machines).

**Reply:** the morning note.

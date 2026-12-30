# Lane replay

`POT_SIM` is the path of the pot simulator script, which Frank's `docs/pot-sim.md` names; run `export POT_SIM=<that path>` before any command here. Set `VL_SCRATCH` and `FRANK_BIN` too, as `skill://verify-lanes` says.

A replay turns one real lane that failed badly into a scenario that runs again. It is the regression test for a failure the team never wants to see twice.

## Sub-features

- `potsim.py pull` reads one archived lane and writes one scenario file with id `pulled-<name>` (potsim.py:320-383). The file sets `expect = "ANY"` and `check = ""`, and it writes a `[source]` table with the repo, base sha and lane id.
- pull also writes a `[baseline]` table on every pull (potsim.py:320-383, the `[baseline]` line is unconditional). It records the lane state, cost, tokens and wall minutes as the old run measured them.
- A replayed scenario gets a real `check` command written by hand. pull sets `may_block = true`, so a replay may end blocked without failing its check.
- The shipped replays are prewalkfail-58422, prewalkfail-58425, prewalkfail-58426 and prewalkfail-58448. Each carries a `[source]` table (the `scenarios` folder beside the simulator script).
- A replay is the only kind of scenario that carries a real lane's brief and fixtures. Other scenarios are written by hand.

## How to get to it (user POV)

The user has seen a lane fail in a way that must not happen again, and wants that exact lane re-runnable as a regression. The workflow has three steps. First, pull the lane into a scenario file. Second, write its `check` so the command fails on the old harness and passes on the new one. Third, run the scenario under two arms and score both.

## Driving it with potsim

Run every command below from the repo root. The harness finds its own checkout from its script directory. A copy of the simulator's folder under /tmp fails:

    potsim: Command '['git', '-C', '/private/tmp/.../potsim', 'rev-parse', '--show-toplevel']' returned non-zero exit status 128

Read the pull options first:

    python3 "$POT_SIM" pull --help

`--scenarios DIR` is required. It names the directory the pulled file is written into. A replay's directory lives outside the repo, as the score help text says. The lane id is the input, passed as `--lane <lane id>`.

Pull the lane into a scratch scenario directory:

    python3 "$POT_SIM" pull --scenarios $VL_SCRATCH/scenarios --lane <lane id>

`--base <sha>` names the base commit of the pulled lane. It is optional and has no default here.

Then write the `check` line in the pulled file. Dry-run the scenario first. This is free and spawns nothing:

    python3 "$POT_SIM" run --scenarios $VL_SCRATCH/scenarios --root $VL_SCRATCH/root --results $VL_SCRATCH/results --scenario pulled-<name> --arm pot-plain --dry-run

Run the real cell. It needs `build` to have run once under the same --root. Use one rep and the capped budget.

A real run spawns lanes, so it needs a scratch agent dir and a scratch daemon first.

Seed the scratch agent dir with the installed binary. Do not use `frank init --seed-from`; see the gotchas:

    env HOME=$VL_SCRATCH/home FRANK_CODING_AGENT_DIR=$VL_SCRATCH/agent "$FRANK_BIN" init
    cp -R assets/profiles/base/. $VL_SCRATCH/agent/base/
    cp -R assets/roles/. $VL_SCRATCH/agent/roles/

Start a daemon on that agent dir. docs/pot-sim.md:236 says "The scratch daemon must be started on `$AD` ... before `run`, because lanes run on the daemon the agent dir points at." Use the real binary here too. The `frank` on PATH is a wrapper that pins the live agent dir when the caller sets none of FRANK_CODING_AGENT_DIR, FRANK_LANE_DAEMON_SOCKET or FRANK_DAEMON_SOCKET, so name the real binary here too:

    env HOME=$VL_SCRATCH/home FRANK_CODING_AGENT_DIR=$VL_SCRATCH/agent "$FRANK_BIN" daemon start

Check that its pid is not the live daemon's pid before any run. Never point a run at the live ~/.frank/agent or at the wrapper's agent dir.

Every real run needs FRANK_BIN exported, as `skill://verify-lanes` says. Without it potsim spawns `frank` from PATH, which is the wrapper:

    python3 "$POT_SIM" run --scenarios $VL_SCRATCH/scenarios --root $VL_SCRATCH/root --results $VL_SCRATCH/results --scenario pulled-<name> --arm pot-plain --reps 1 --budget-usd 0.25 --cap-usd 0.50 --agent-dir $VL_SCRATCH/agent

Score with the same scenario directory the runs used:

    python3 "$POT_SIM" score --results $VL_SCRATCH/results --scenarios $VL_SCRATCH/scenarios

A pulled scenario has an EMPTY check. Scoring it before the check is written reports no verdict and proves nothing. The check is what makes the replay evidence. Write it, then run the old and new harness through the same two arms.

Every run uses its own --agent-dir and --results under a scratch path. The live ~/.frank/agent is never passed.

## Gotchas

- `pull` refuses to run without `--scenarios`.
- A scenario id must equal its file stem (`potsim_lib.py` beside the simulator script, lines 98-99). Renaming the file without changing `id` fails the load.
- score needs the same `--scenarios` directory the runs used. Without it, score looks in the `scenarios` folder beside the simulator script and reports a missing scenario (`potsim_score.py` beside the simulator script, lines 524-531).
- A replay of a scenario already listed in `seen.tsv` beside the simulator script needs `--rerun-because "<what changed>"`. An empty reason is refused (the simulator script, lines 845-855).
- A real run appends a row to the tracked `seen.tsv` beside the simulator script (the simulator script, line 878). That leaves a one-line diff in the repo. Commit it or revert it deliberately. To restore it, run `git checkout -- "$(dirname "$POT_SIM")/seen.tsv"`, then confirm with `git status --porcelain "$(dirname "$POT_SIM")/seen.tsv"`.
- The `frank` on PATH is a /bin/sh wrapper at ~/.local/bin/frank. It passes a caller's FRANK_CODING_AGENT_DIR, FRANK_LANE_DAEMON_SOCKET or FRANK_DAEMON_SOCKET through, and pins the live agent dir when the caller sets none. A run that sets none silently uses the live agent dir. So every real run needs FRANK_BIN set to the installed binary (docs/pot-sim.md:281 says FRANK_BIN "selects the frank binary for every spawn, wait and cancel").
- `frank init --seed-from <checkout>/assets` refreshes the shared installed seed at `share/frank/seed` beside the binary's `bin` folder. It is not a scratch-only copy. Seed a scratch dir with plain `frank init` and overlay the checkout's assets as shown above.
- Without a live scratch daemon, a real cell ends `spawn-failed` with `"state": "spawn-failed"` and `"notes": "daemon not running (connection refused or no socket)"` in its meta.json. `score` still prints an arm row with `valid n` 0 and `invalid n` 1, where every column from `noticed` on, `no_wait` included, is `n/a`. That row proves nothing. Start the scratch daemon and rerun.

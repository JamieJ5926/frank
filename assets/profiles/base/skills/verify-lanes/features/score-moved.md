# Score moved

`POT_SIM` is the path of the pot simulator script, which Frank's `docs/pot-sim.md` names; run `export POT_SIM=<that path>` before any command here. Set `VL_SCRATCH` and `FRANK_BIN` too, as `skill://verify-lanes` says.

Compare two arms, or one arm before and after a change, on the same scenario and read which score columns moved.

## Sub-features

- Two arms on one scenario. Each arm is a fixed model and thinking pair from `arms.toml` beside the simulator script, for example pot-plain and haiku-low.
- One arm against a varied dimension. Pass exactly one `--vary` with a key from VARY_KEYS (the simulator script, line 44): `--vary model=`, `--vary thinking=`, `--vary seat=` or `--vary profile=`. `preset` is refused.
- What-if form. `--baseline ARM --vary KEY=VALUE` compares a varied agent dir against a named arm. It needs `--vary` and cannot be combined with `--arm`.
- Per-flag comparison. `score --results DIR --diff ARM_A ARM_B` prints a per-scenario table, then one `NAME: up N down M` line per flag, then `wall:` and `cost:` lines.

## How to get to it (user POV)

Someone edits a role file, a playbook, a skill or a model row and wants to know whether lanes got better. They run the same scenario under two arms, or run one arm before the change and again after it. Then they read the score columns that moved in the `--diff` output.

## Driving it with potsim

Both arms must land in ONE `--results` dir, because `--diff` reads one dir. Run each arm into the same dir, then diff.

Before a real run, seed a scratch agent dir. `env HOME=$VL_SCRATCH/home FRANK_CODING_AGENT_DIR=$VL_SCRATCH/agent "$FRANK_BIN" init` copies the seed into it. Then overlay this checkout's assets: `cp -R assets/profiles/base/. $VL_SCRATCH/agent/base/` and `cp -R assets/roles/. $VL_SCRATCH/agent/roles/`. The overlay makes a just-edited prompt, playbook, role or skill the one a lane runs.

Real mode also needs a scratch daemon on that agent dir. docs/pot-sim.md:236 says "The scratch daemon must be started on" the agent dir, before `run`, "because lanes run on the daemon the agent dir points at." Start it with `env HOME=$VL_SCRATCH/home FRANK_CODING_AGENT_DIR=$VL_SCRATCH/agent "$FRANK_BIN" daemon start`. `frank` on PATH is a wrapper that pins the live agent dir when the caller sets none of FRANK_CODING_AGENT_DIR, FRANK_LANE_DAEMON_SOCKET or FRANK_DAEMON_SOCKET, so a `frank` command without `FRANK_BIN` can reach the live daemon; always name the real binary by its path. Without it a real run ends `spawn-failed`. Its meta.json then shows `"state": "spawn-failed"` and `"notes": "daemon not running (connection refused or no socket)"`. The score row for that arm has `valid n` 0 and `invalid n` 1, every column from `noticed` on is `n/a`, and that row proves nothing.

Every real `run` needs `FRANK_BIN` exported, as `skill://verify-lanes` says. Without it potsim spawns the `frank` on PATH, which pins the live agent dir when the caller sets none.

```
python3 "$POT_SIM" run --root $VL_SCRATCH/root --results $VL_SCRATCH/results --scenario explorer-read-eight-rates --arm pot-plain,haiku-low --reps 1 --budget-usd 0.25 --cap-usd 0.50 --agent-dir $VL_SCRATCH/agent
python3 "$POT_SIM" score --results $VL_SCRATCH/results --diff pot-plain haiku-low
```

A comma list in `--arm` plans one cell per arm in one run; a `--dry-run` of that command prints two lines, one per arm. Running the arms as two separate runs would append two rows to the tracked `seen.tsv` beside the simulator script, and the second would need `--rerun-because`.

The `score` command prints one `NAME: up N down M` line per flag, then `wall: lower N higher M` and `cost: lower N higher M`. Every run uses its own `--agent-dir` and `--results` under a scratch path. The live ~/.frank/agent is never passed.

## Gotchas

- One rep cannot separate a real move from noise. A claim about a moved score needs `--reps 3` or more. This is a rule for the verifier, not a measurement.
- A prompt change shows only in a real run. The dry-run prints the argv and never sends the prompt.
- The score row is per arm. `runs.tsv` in the results dir holds the per-run detail.
- Two separate `--results` dirs cannot be diffed. A missing arm prints `arm <name> not in results` to stderr and exits 2.
- A real run appends a row to the tracked `seen.tsv` beside the simulator script. A second run on the same scenario needs `--rerun-because "<reason>"`, or a different scenario id. After a scratch check, run `git checkout -- "$(dirname "$POT_SIM")/seen.tsv"` to restore the ledger.
- The `frank` on PATH at ~/.local/bin/frank is a shell wrapper. It pins the live agent dir when the caller sets none of FRANK_CODING_AGENT_DIR, FRANK_LANE_DAEMON_SOCKET or FRANK_DAEMON_SOCKET. A run that sets none silently uses the live agent dir, so set FRANK_BIN as shown above.
- Do not seed with `frank init --seed-from <checkout>/assets`. It refreshes the shared installed seed at `share/frank/seed` beside the binary's `bin` folder, not only the scratch dir. Seed a scratch dir with plain `frank init` as shown above.

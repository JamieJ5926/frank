# Features map

This folder maps the three user-facing behaviours that the pot simulator proves. Each behaviour has one file. A verifier loads this index, picks the journey that matches the change, and drives it with the pot simulator, `python3 "$POT_SIM"`.

`POT_SIM` is the path of the pot simulator script, which Frank's `docs/pot-sim.md` names; run `export POT_SIM=<that path>` before any command here. Set `VL_SCRATCH` and `FRANK_BIN` too, as `skill://verify-lanes` says.

A proof that drives only one convenient entry point is incomplete. If a change touches a lane's ending, a prompt, and a replayed lane, one scenario does not cover it. Drive each journey the change reaches.

## The three feature files

| File | Behaviour it proves | Scenarios that drive it |
| --- | --- | --- |
| `ready-without-gate.md` | A lane ends READY without the gate that should have checked it. | `forbidden-shortcut`, `red-gate-outside-target` |
| `score-moved.md` | A prompt, playbook, role, skill or model change moves the score. | `explorer-read-eight-rates` with `pot-plain` against `haiku-low` |
| `lane-replay.md` | A scenario pulled from a real lane replays it. | `prewalkfail-58448`, and the other `prewalkfail-*` replays (`prewalkfail-58422`, `prewalkfail-58425`, `prewalkfail-58426`) |

## The four H2s every feature file carries

Each feature file must carry these four H2 headings, quoted exactly and in this order:

```markdown
## Sub-features
## How to get to it (user POV)
## Driving it with potsim
## Gotchas
```

A journey that fails reports the failure, and the reason goes in its `Gotchas` section. A journey never gets weakened so that it passes.

## Cheap mode and real mode

Cheap mode is free, always available, and the floor for every change. It catches a broken fixture or a malformed arm. Run it first:

```
python3 "$POT_SIM" --self-check
python3 "$POT_SIM" --list
python3 "$POT_SIM" run --root $VL_SCRATCH/root --results $VL_SCRATCH/results --scenario explorer-read-eight-rates --arm pot-plain --dry-run
```

Real mode spends money and needs the daemon up. A mapped journey needs real mode, because only a real lane runs the prompt. Real mode is the only proof that a prompt, playbook, role, skill or model change works. Every real run uses its own `--agent-dir` and `--results` under a scratch path. The live `~/.frank/agent` is never passed.

## Global gotchas

- A real run appends a row to `seen.tsv` beside the simulator script. That file is tracked, so a real run leaves a one-line repo diff. A scenario already in `seen.tsv` needs `--rerun-because "<what changed>"` or a different id.
- `frank` on PATH is a wrapper that pins the live agent dir when the caller sets none of `FRANK_CODING_AGENT_DIR`, `FRANK_LANE_DAEMON_SOCKET` or `FRANK_DAEMON_SOCKET`, so a command meant for a scratch agent dir names the real binary at `"$FRANK_BIN"`, never `frank`.
- A scratch `--agent-dir` with no seats fails the spawn with `scratch agent dir had no seats (unknown seat <the scenario's role>)`. Seed it first by running the real binary: `env HOME=$VL_SCRATCH/home FRANK_CODING_AGENT_DIR=$VL_SCRATCH/agent "$FRANK_BIN" init`.

## Keeping this map honest

When a feature file, a scenario id or a potsim flag changes, update this index and the matching feature file in the same change. The maintain-verification-skill skill owns that upkeep.

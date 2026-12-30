---
name: verify-cli
description: "Drive the installed frank CLI and a private scratch daemon the way a user does: version, doctor, daemon start, a scripted prompt turn, status, config show and a session row. Use when a change touches crates/frank-cli, crates/frank-daemon or crates/frank-chat."
covers: crates/frank-cli/, crates/frank-daemon/, crates/frank-daemon-bin/, crates/frank-panel-bin/, crates/frank-providers/, crates/frank-build-stamp/, crates/frank-chat/
---

# verify-cli

One reusable check that exercises the built `frank` binary and a scratch daemon end to end, the way a user does. It is `check.sh` beside this file. A verifier runs it instead of only re-running a unit's gate command.

## Precondition

- The binary under test defaults to `~/.local/share/frank-v3/bin/frank`. Override it with the first argument `$1`.
- The check needs `bash` and `mktemp`. It needs no network.
- It never touches `~/.frank/agent` or the live daemon. It unsets `FRANK_LANE_DAEMON_SOCKET` and points `HOME` and `FRANK_CODING_AGENT_DIR` at a `mktemp -d` directory under `$TMPDIR`.

## Run it

From the repo root:

```
bash assets/profiles/base/skills/verify-cli/check.sh [BINARY] [MODEL]
```

It prints one line per check and exits 0 when every check passes or is skipped. A failure exits non-zero and names the first failing check with what it expected and what it saw.

## What each check proves

1. `version` — `frank --version` prints `frank <semver> (<sha>)`. The user path is asking which build is installed.
2. `doctor` — `frank doctor` prints at least ten `<name> <state> <detail>` rows in a scratch agent dir. Its exit code and its build row are not asserted.
3. `daemon` — `frank daemon start` brings up a scratch daemon, and `frank daemon status --json` names a positive pid and a socket under the scratch dir.
4. `prompt` — `frank --model <MODEL> -p 'Reply with exactly PONG'` prints `PONG` and exits 0. The turn runs inside the scratch daemon.
5. `status` — `frank status` exits 0 and reports the same daemon pid as check 3.
6. `config` — `frank config show` has a `defaultModel = <value> (<source>)` line.
7. `sessions` — `frank sessions query --readonly` over `session_messages` returns a JSON array holding one object with an integer `n`.

## When the prompt check reports SKIP

The `scripted` provider is on by default in every `frank` and `frank-daemon` build (`crates/frank-providers/Cargo.toml`).
A build of `frank-providers` alone with `--no-default-features` leaves it out; on such a binary the prompt check reports:

```
SKIP 4 prompt: this binary has no scripted provider (build with --features scripted) or a MODEL credential
```

To get a real turn, either build with `--features scripted`, or pass a `MODEL` you hold a credential for as `$2`:

```
bash assets/profiles/base/skills/verify-cli/check.sh /path/to/frank vercel/<model>
```

SKIP is not a pass. Report the prompt check as not run, with its reason.

## Reading a failure

- `FAIL 1 version` — the binary does not print the `frank <semver> (<sha>)` line; it is the wrong binary or a broken build.
- `FAIL 2 doctor` — fewer than ten doctor rows; doctor itself is broken or crashed.
- `FAIL 3 daemon` — `daemon start` or `daemon status --json` failed, or the socket is not under the scratch dir.
- `FAIL 4 prompt` — a turn failed for a reason other than a missing provider; the output shows the error.
- `FAIL 5 status` — `frank status` failed or does not report the scratch daemon's pid.
- `FAIL 6 config` — `config show` lost its `defaultModel` line or its source tag.
- `FAIL 7 sessions` — the read-only query failed or its JSON shape changed.

A check that could not run is reported as not run, with its reason. It is never reported as passed.

## Cleanup

The EXIT trap stops only the scratch daemon this check started, using `frank daemon stop` under the scratch env, and removes its `mktemp` directory. The same teardown runs on failure. The check never signals the live daemon and never uses `pkill`, `killall` or `kill`.

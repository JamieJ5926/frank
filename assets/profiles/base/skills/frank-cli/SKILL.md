---
name: frank-cli
description: "Use to pick the frank CLI verb for a daemon, lane, message, config, role, model, status or landing task, one spelling per line; state-changing verbs are marked."
---

# frank CLI

One line per task. Each spelling was checked against `frank <verb> --help` on the pinned build. For procedures, read [drive-frank](../drive-frank/SKILL.md).

Lines marked **(changes state)** start, stop, write, send or land something. Run one only when the task asks for it.

## Daemon

- Status: `frank daemon status --json` (exits 1 when no daemon runs)
- Start: `frank daemon start` **(changes state)**; prints `daemon ready SOCKET`

## Lanes

- Spawn: `frank lane spawn --role explorer --task 'Read the config docs'` **(changes state)**; prints the new lane's id and row
- Wait: `frank lane wait "$ID" --timeout 50` (exits 124 on timeout)
- List: `frank lane list --json`
- Show the final report: `frank lane show "$ID" --report`
- Cancel: `frank lane cancel "$ID"` **(changes state)**
- Steer a running lane: `frank lane send "$ID" 'text'` **(changes state)**
- Message a hub agent or session: `frank msg "$ID" 'text'` **(changes state)**; there is no `send` subcommand

## Config

- Show one key: `frank config show --key tools.lazy`
- Dry-run a change, which prints the diff and writes nothing: `frank config set --dry-run 'tools.lazy=[]' 'update.probes=["prompt","attach"]'`
- Write it: the same line without `--dry-run` **(changes state)**; a bracketed string list may be bare when the whole pair is quoted in the shell (e.g. `'tools.lazy=[read,find]'`), and quoted entries are refused if mixed with bare ones

## Roles, models and prompts

- Role spec: `frank role show reviewer`
- Model catalog: `frank model list`
- Prompt blocks and their sources: `frank prompt dump`

## Status and usage

- Status: `frank status --json`
- Usage totals over the saved sessions: `frank usage`
- Update check, which changes nothing: `frank update --check`

## Gates and landing

- `frank gate devices` is the device gate: one row per device with slots, disk and load. It is not the branch gate.
- Branch gate: `frank-factory gate` **(changes state)**
- Land a gated head: `frank land "$BRANCH"` **(changes state)**; it moves the trunk

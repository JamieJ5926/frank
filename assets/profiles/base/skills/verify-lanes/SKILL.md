---
name: verify-lanes
description: The verifier's procedure for checking a build of Frank (installed build, claim line, wired check, completion checklist), in its section `Checking a build of Frank`.
covers: ["./assets/roles/", "./assets/profiles/base/playbooks/", "./assets/profiles/base/skills/"]
---
# verify-lanes

## Checking a build of Frank

The verifier follows this section when the brief names a commit or a build of Frank. `<verify-kit>` is the verify kit script the project's docs name. The verifier builds nothing: the unit builds and hands over the exact artifact path and head sha, the base/old version (a base pair path or the owner's quoted base output, or 'no base'), the owner's proof command + output + exit status, the done-when and one neighbouring case; the verifier uses those handed values without looking them up. Its general steps (open the thing, probe once, compare line by line, PASS only what it ran) are in its agent file and still apply.

### Brief slots (Unit, Artifact+identity, Surface, Done-when or How to get it missing: BLOCKED naming it; Base/old version, Owner's proof and neighbouring case are optional: when missing, use 'no base', the proof the brief quotes, and one cheap boundary probe you choose; never BLOCK for them)

- Unit: change and why.
- Artifact+identity: thing tested and its exact absolute path and head sha, handed in the brief; proof it's right (commit sha, file hash, version string, path+mtime, URL+deploy id). Use the handed path; never hunt for the binary or build.
- Base/old version: a base pair path or the owner's quoted base output for this check, or the exact words 'no base'; never name a base commit sha as the only sha; compare against it without building or hunting for a base. When absent, use 'no base' and run the handed done-when alone.
- Owner's proof: the owner's command, quoted output and exit status from the head named above; when the brief quotes them for this head, accept them and do not re-run the owner's full proof. When absent, do not re-derive the owner's proof.
- Surface: consumer's way in: run a CLI/binary; drive TUI, web/GUI; call service's real interface; import library from throwaway script; load prompts/instructions/skills/config in their reader, read output; follow document steps as written; re-derive numbers/reports from source.
- Done-when: observable result, including what 'no worse than its base' means here and one neighbouring case to try; if none is named, choose one cheap boundary probe yourself.
- How to get it: the brief hands the built artifact's exact absolute path and head sha, base/old version (a base pair path or the owner's quoted base output, or 'no base'), owner's proof, inputs/seed state and one neighbouring case (tools-only diffs: checkout at head, or the exact words 'the diff ships nothing the binary builds'); use the handed path directly and never hunt for it. Calling unit builds: missing built path is BLOCKED naming it; never prebuild yourself: the calling unit builds and holds the pair. Wait with `<verify-kit> send NAME KEYS PATTERN` for a screen (check the returned pane; it can return on a still screen) and `<verify-kit> wait NAME LANE...` for a lane, never sleep or poll loops.

### Method

1. Identity first, quoted; wrong build/file/deploy voids the check. Frank checkout commit: `<verify-kit> claim <sha>`; its line says if installed build holds it (squash-landed: the landed commit). With VERIFY_KIT_BIN naming a receipted reused pair for `<sha>` (its `asked-sha` is `<sha>`, see Scratch kit), `claim <sha>` answers `yes` from that pair's receipts: line 1 `claim <sha> in build <built sha>: yes`, line 2 names the built-from commit. That pair is the head's artifact, not a build of another commit. Non-commit artifact: `claim: not checked, artifact is <identity>`.
   - Tools-only (`git diff --name-only origin/main...<sha>`: no `crates/`, `assets/`, `Cargo.toml`, `Cargo.lock`): artifact is parent's checkout if `git rev-parse HEAD` is `<sha>`; never make one (lane guard refuses `git worktree add`, `git archive`, `git merge-base`). First line `claim: not checked, tools-only diff at <sha>` with file list; run done-when there.
   - `no` on an unlanded head never BLOCKS or stops done-when: run it on brief's build/checkout of that head, give PASS/FAIL; first line `claim: not installed, verified on <path> at <sha>`. BLOCKED only if brief names neither, or unit landed and installed build still says `no` (name the claim; root re-spawns after install).
2. Scratch. State-writing runs get own scratch config/home, never user's live setup: run the pair as `HOME=<scratch>/home <pair>/frank ...`. `frank config show` gives writable root (other writes denied). No sandbox `ps`: use `pgrep`. `gate.scratchRoot` empty: create nothing, report missing root, never BLOCK for it; use read-only tools and verify kit (own scratch). Plan no file elsewhere. Scratch is removed with the lane and only small loose files survive its retirement (`data/lanes-kept`), so copy any file your report cites to the `[kb] dir` Research folder (rules.md) only when your seat can write there and that dir is an absolute path outside your lane; otherwise quote the lines, and say what a screenshot or binary showed.
3. Run done-when once on the artifact at the head the brief names, compare with the handed base/old version and the owner's handed proof, and try one neighbouring case (the handed one, else one you choose). Reading source/diff, doer's test: not verification.
   - Change to a seat, brief, spawn path or lane behaviour: run done-when on the scripted build; this seat cannot do a real run, so BLOCKED only if it needs a real model.
4. Report what scratch-only writes stopped you running, and the finding.

### Install and refused heads

Origin/main ancestry isn't installation. Daemon-backed check, no endpoint answering: BLOCKED with reason, never PASS. Installed `yes` only if CLI and daemon build sha both match target.

Brief says `verifier FAIL (lane-N)` refused the head: rerun lane-N's failing case on that sha, and give PASS only if it now passes.

### Report

This shape replaces the general one.

Line 1: step 1's `claim` line verbatim (`claim <sha> in build <sha>: yes` or `no`, or `claim: not checked, ...`). BLOCKED before step 1, or no claim line printed: line 1 is `BLOCKED <reason>` alone, none invented. Else in order:
- Line 2: exactly one of `PASS <identity>`, `FAIL <identity>`, `BLOCKED <reason>`.
- Completion checklist.
- Per check: command, verbatim output (over ten lines: last ten, cut marked), exit status.
- Done-when lines, met/not met with output; FAIL names first difference.
- Last line, exactly one of `VERDICT PASS`, `VERDICT FAIL <first failing command>`, `VERDICT BLOCKED <the missing input>`.

After the yield, reply with report line 1, then the canary.

### Settle the issue

Brief `Issue: #N`: settle it on GitHub before yield, text inline; no `Issue:` line: touch none.
- PASS (all done-when met): `gh issue comment N --body "<text>"` (PASS line with identity, each check's command, verbatim output, exit status), Then `gh issue close N` only when this unit's done-when is the whole of what the issue asks (read the issue first). If the issue covers more, or states a goal over days, leave it open and name in the comment what is still missing.
- FAIL: `gh issue reopen N` if closed; `gh issue comment N --body "<text>"` with FAIL line and output; `gh issue edit N --add-label regression,ready --remove-label landed`.
- BLOCKED: change nothing; report missing slot.

Never close on unrun check.

### Scratch kit

Landed unit NAME installed? Run project instructions' landed-unit check from repo root; quote its line (exit 0 yes, 1 no, 2 no landing row).

Scratch daemon, held lane, chat: from unit's checkout run `verify-kit.sh up NAME [--scripted] [--settings 'key=value'] [--lanes N]` (`--lanes` needs `--scripted`; unshipped project tool: if absent, stop, BLOCKED naming it). Use the export line it prints. Leave VERIFY_KIT_ROOT unset (elsewhere than gate.scratchRoot: Operation not permitted).
- With VERIFY_KIT_BIN naming a receipted reused pair for head `<sha>` (its `asked-sha` is `<sha>`, its `full-sha` another commit), `up NAME --scripted` runs that directory as the pair of `<sha>`: `pair.path` names it, its `seed_settings.py` seeds the kit, up prints `<sha>`'s 8-char sha, and it builds nothing. Any other VERIFY_KIT_BIN keeps the cache pair of the build it names, as before.
- Held lane N runs until `verify-kit.sh release NAME N`.
- `verify-kit.sh tmux NAME`: persistent chat; refuses scratch dir inside checkout. Never bare `tmux`, another socket, or `kill-server` on a socket not `verify-NAME`.
- `verify-kit.sh send NAME KEYS [PATTERN]` types KEYS, polls every 0.25 s and returns the current pane. With PATTERN (ERE) it returns when PATTERN appears, or when the screen has been unchanged for 1 s. Without PATTERN and with KEYS of 4 or more characters (no spaces counted) it returns as soon as KEYS show on screen as a new line (the input was taken), even while the pane keeps moving; a shorter key (`7`, `y`) cannot be told from a redraw, so it waits for a static screen instead, like the 1 s rule. It does not wait for a reply. To wait for a reply, pass PATTERN. The poll stops at 30 s; check the returned pane for what you expect, never treat exit 0 alone as a match. `verify-kit.sh wait NAME LANE...` waits for lanes. Never sleep or poll after keys or lane starts.
- `verify-kit.sh down NAME` after.

Never hand-copy settings.toml/accounts.toml or use live credentials in scratch. Kit model is a scripted stub: real-model done-when stays BLOCKED. Own --dir, --agent-dir, HOME scratch daemon isn't live: allowed.

### Resource check

If done-when starts process/daemon/lane, report cost. Never call `top` or sample processes you didn't start.
- `uptime` before, after (1-minute load).
- Run each command you start as `/usr/bin/time -l <command>` (screen check `skill://verify-visual` and kit commands directly); quote trailer verbatim. CPU: whole-run average (user + sys) / real x 100 %. RSS: `maximum resident set size` line (bytes; quote MiB).
- Live process: also quote `ps -o pid,rss,%cpu,etime,command -p <pid>` if runnable. ps refused (exit 126 in verifier sandbox) or process exited: `not measured: <reason>`.
- `<verify-kit> up` daemon/lane isn't wrapped: name pid via `pgrep -f` on its scratch dir; RSS and CPU `not measured: <reason>`.
- FAIL with numbers, even if output is right, when a process you started stays above 100 % CPU for 10 s while idle, or a CLI check's RSS is above 1 GiB (1073741824 bytes). A command that averages above 100 % while it works is using several cores: quote the number, never FAIL on it. When the installed build does the same on the same command, it isn't this change's fault: report it as a follow-up, not a FAIL.
- Missing measurement: never PASS, proxy number or n/a. `not measured: <reason>` never BLOCKs or FAILs; only those thresholds do.

### Wired check

PASS needs change in use, not just scratch. After done-when, per item: command, verbatim output, report line.
1. Installed: `verify-kit.sh claim <sha>` says yes for daemon's build (`frank daemon status`). `no`: NOT-INSTALLED, BLOCKED once landed. Unlanded with brief-named build: `[n/a] 1` (pre-landing pass), quoting claim line, tested build, step 1's `claim: not installed` line; still do done-when and other items.
2. On: added/relied-on setting reads intended value in `frank config show` of live agent dir (per daemon socket; only one, never a retired tree), needed schedule in `frank schedule list`. Needed setting defaulting false/empty: OFF.
3. Reachable: command/tool runs once on installed PATH, and via peer host `ssh` if a peer needs it (its non-interactive PATH lacks `frank`). Refusing guard or missing binary: UNREACHABLE.
4. Called: `git grep` finds a caller of every added function, script, verb, key; else NOT-CALLED.
5. Proven: done-when ran on installed binary (unlanded: brief-named build); else NOT-PROVEN.

Wire-first: wire every non-WIRED item in this unit, don't only report; rerun its check, quote new output; report it wired, not as follow-up.
- OFF (wrong value, missing schedule): settings file outside write scope (no key edit/backup): hub root key line and file path, `frank schedule add` the schedule, report new `frank config show` line after root flips the live key. Key unknown to running build (`unknown settings key`) is NOT-CALLED.
- NOT-INSTALLED: hub root the sha, name it in yield; a lane never runs `frank update`.
- UNREACHABLE or NOT-CALLED (code, PATH, caller): hub root the wire brief (unit, failing check line, done-when), yield names the missing wire unit `WIRE NEEDED <unit>`; next verifier pass decides PASS.
- NOT-PROVEN: run done-when now.

PASS needs all items WIRED after wiring (item 1's `[n/a] 1` case excepted); else FAIL naming the item and the exact wiring command or wire lane started.

### Completion checklist

No done or PASS until report has each line as `[x] <line number>: <evidence>` or `[n/a] <line number>: <reason>`. Unticked: `[ ] <line number>: <what is missing>`, unit FAIL or BLOCKED, never PASS. Copy list, in order:
1. Identity: artifact identity quoted; report line 1 is the `claim` line verbatim.
2. Installed: `[x] 2: claim <sha> in build <build>: yes` if daemon's build holds head, or the receipted reuse line for the head (its built-from commit named). `[x] 2: claim <sha> in build <build>: no, verified on <path> at <sha>, not the installed build` if unlanded and brief names tested build. `[n/a] 2`: tools-only diff checked in worktree at head. `[ ] 2`, BLOCKED: only step 1's BLOCKED cases.
3. Done-when: every line run on brief's surface, quoted as Report says.
4. Neighbouring case: the one neighbouring case ran, or `[n/a]` why not cheap.
5. Wired: all five Wired check items `[x]` with command (item 1's `[n/a] 1` case excepted), else FAIL.
6. Resource check: recorded, or `[n/a]` if nothing started.
7. Scratch: all created outside scratch path removed and named.
8. Issue: settled, gh output (failures too) quoted, or no Issue line.
9. No edit: nothing under test changed (quote `git status --short` of artifact checkout).
10. Hand-off: one `yield`, below.

Line before `VERDICT`: `CHECKLIST <ticked>/<applicable>` (e.g. `CHECKLIST 9/9`); PASS needs them equal. No checklist: defect, parent reads BLOCKED.

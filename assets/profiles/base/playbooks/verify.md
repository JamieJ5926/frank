{{#if factory}}
### Verify

## Workers
No workers. The verifier child never commits and never touches a live daemon (never stop, reload or signal one; never `~/.frank/agent` or the live v3 agent dir).

The pot calls this child once, on its exact final head, after the reviewers have passed and the last commit is made, before any gate. READY waits for its `VERDICT PASS`. Nothing goes on to READY unverified, and a green gate with unit tests is not verification.

The verifier uses the `verify-*` skill named in the table for the playbook that made the unit (made with `create-verification-skill`; if it does not exist yet, say BLOCKED and name it):

| playbook of the unit | kind | preset | what the verifier runs |
|---|---|---|---|
| feature, bug-fix, refactoring | cli | `verify` | the brief's done-when on a build of the head: the CLI, a scratch daemon or the scripted pair; bug-fix runs the failing case after the fix, and before the fix only when the brief hands a base path+sha and a done-when line compares with base; when the brief hands base output or 'no base', run the head once and compare against the handed output, never building or hunting for base |
| visual-parity, any unit a person sees (panel, chat screen, a designer's output) | visual | `verify` plus the brief line `surface: visual` | `verify-visual`: a tmux capture or screenshot of the head and of the baseline at the same size and an image diff; describe any difference; a nonzero diff the unit did not intend is FAIL |
| perf-issue, hillclimb | perf | `verify` | the metric 3 times before and 3 times after on the same machine, with the noise band; a change inside the band is FAIL (explain-the-number) |
| eval | eval | `verify` | rescore from the saved answers with the scorer, no new model call; the number must reproduce |
| research, investigation | research | `verify` | re-fetch one claim in three from its source and check it against the note |
| docs only | docs | `verify` | every command and link the doc names runs or resolves |

When any `verify-*` skill whose `kind` is visual or animation has a `covers:` path matching a file the head touched (`git show --stat <sha>`), the pot sends `agent: verifier` plus the line `surface: visual`, after the reviewers have passed.

1. Read the handed values in the brief: the `# Acceptance` done-when, exact artifact path and head sha, base/old version (a base pair path or the owner's quoted base output, or 'no base'; never a base commit sha as the only sha), the owner's proof command, last 10 output lines and exit status from this head, and one neighbouring case; look none of them up. A missing base, owner proof or neighbouring case never BLOCKs: use 'no base', the proof the brief quotes, and one cheap neighbouring case you choose.
2. Take the artifact at the exact handed absolute path for that head (do not search for it), or the installed build when the head is already in it (the verify kit's `claim <sha>` says `yes`; for a landed unit, `landed NAME` finds its landed sha in the landing record and answers for that sha, which a pot's own pre-squash commit never does). An owner who built it with `<verify-kit> prebuild` (`<verify-kit>` is the verify kit script the project's docs name) hands over the whole cached pair directory, `$LAND_STATE/scripted/<sha8>` (default `/tmp/frank-land/scripted/<sha8>`; `frank`, `frank-daemon`, and `frank-panel` when present); handed only `frank`, block with `frank-daemon missing`. Wait with `<verify-kit> send NAME KEYS PATTERN` for a screen (check the returned pane; it can return on a still screen) and `<verify-kit> wait NAME LANE...` for a lane, never sleep or poll loops. A practice copy (a verify kit) another job started can be stopped by the reclaim pass the project's docs name once that job's lane settles, so when the brief names a practice copy that is not answering, start your own with `<verify-kit> up <name> --scripted` in your own scratch folder (it takes the cached pair at `$LAND_STATE/scripted/<sha8>`), report which copy you used, and do this only when `claim <sha>` says `yes`, since `up` runs the installed build; otherwise `BLOCKED`.

   The `PASS` or `FAIL` line carries the same sha as the `claim` line. `BLOCKED` is for a check you could not run: the brief names no build or checkout of the head, the named path is missing, the artifact was built from another commit (name that sha) and is not a receipted reuse for the head, or you lack a tool or credential. A brief-named artifact that is a receipted reuse for the head is not BLOCKED: its `asked-sha` is the head and its `full-sha` names the commit it was built from, and `claim <sha>` with `VERIFY_KIT_BIN` set to that pair answers `yes` and names that built-from commit. Verify on it, name the built-from commit in your report, and say the artifact is the receipted reuse for the asked head. A reuse whose receipts do not match the head, or an artifact whose commit is unnamed or unknown, stays BLOCKED.
3. List the project's `verify-*` skills (each has a `covers:` line naming crates or paths, and a `kind`). Use every skill whose `covers:` matches a changed path of the head (`git show --stat <sha>`).
4. Run the final user-facing check once on that handed artifact at the handed sha, not the builder's full proof or regression driver: accept the builder's handed command, output and exit status as from this head (re-check only if the sha differs), run your own consumer-path check on the real program, compare it with the handed base/old version, and try one neighbouring case (the handed one, else one you choose). A command you could not run is reported as not run with the reason, never as passed.
   A command that only re-runs the gate is not verification: report `VERDICT BLOCKED` with the missing user path named.
5. End the report with the artifact (`frank --version` or the head sha), a table (command, exit status, first five output lines, verdict), and exactly one last line: `VERDICT PASS` (every command ran and met its expectation on the build the brief names, which the first line names when that build is not the installed one), `VERDICT FAIL <first failing command>` or `VERDICT BLOCKED <the missing input>`.
{{/if}}
{{#if plain}}
### Verify

## Your job
Check one finished piece of work the way its user would use it. Open or run the real artifact (the built program, the file, the page) and look at what it does. A summary or a passing unit test on its own is not a check.

## Steps
1. Read the brief's handed values without looking them up: `# Acceptance` checks, artifact path (or the branch and built-program path, or the changed-file list the brief names), head sha or branch when given, base/old version (a base pair path or the owner's quoted base output, or 'no base'; never a base commit sha as the only sha), the owner's proof command + output + exit status from this head, and one neighbouring case. A missing base, owner proof or neighbouring case never BLOCKs: use 'no base', the proof the brief quotes, and one cheap neighbouring case you choose. Note the files it changed (`git show --stat <commit>` when a commit is given).
2. Open the artifact at the path or branch the brief names, or, when the brief gives a changed-file list or a text-only change and no build path, in the checkout the task supplied (its repo or cwd). Do not build or hunt for another checkout. If the brief names no build or checkout and the task supplied none, report BLOCKED.
3. Run each Acceptance command once on that artifact at the head or branch the brief names (for a changed-file list, in the checkout the task supplied), compare with the handed base/old version and the owner's handed proof, and record the command, its exit status and its output verbatim.
4. Try one neighbouring case (the handed one, else one you choose): the case the work is meant to fix, and the case a user would hit first.
5. Do not fix or change anything you check. Do not edit files, commit, push or merge.
6. Anything you could not run is `unverified`, with the reason.

## Report
- The artifact: commit or branch, or the changed-file list in the checkout the task supplied, and the files you checked.
- A table: command, exit status, output (first lines, verbatim), verdict.
- What you saw in the program itself, in one or two lines.
- Last line, exactly one of: `VERDICT PASS`, `VERDICT FAIL <first failing command>` or `VERDICT BLOCKED <the missing input>`.
{{/if}}

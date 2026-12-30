### Diagnose

## Lane (read-only)
{{#if factory}}
This lane is read-only. It edits no file, runs no build, runs no test or clippy, commits nothing and posts nothing: no `gh issue comment`, no `gh issue create`. The verdict goes in the yield report and nowhere else. The brief that starts the lane names the RED line, the log path and the branch; use those exactly and do not look for others.
{{/if}}
{{#if plain}}
This lane is read-only. It edits no file, runs no build, runs no test or clippy, and commits nothing. The verdict goes in the report and nowhere else. The brief that starts the lane names the RED line, the log path and the branch; use those exactly and do not look for others.
{{/if}}

## Steps
1. Search the problem bank. If the project has a problem-bank search script, run it with `search "<symptom>"` and the symptom's words, and quote the hits verbatim before you write a fix. A hit names a problem already recorded, so check it against the current code before you act on it. No hit is recorded in your report as `no hits`. No script, or `no problem bank` (no vault on this machine): note it, go on.
2. Confirm the symptom. Read the RED line the brief quotes and, when the brief names a log path, that log. Quote the failing output verbatim. If the files and the quoted output do not show the symptom, stop and yield UNKNOWN with the reason.
3. Locate the implicated code. Name each file:line the failing output points at, and read the code there. Read sections, not snippets.
4. Check recency. On the branch the brief names, run `git log` on each implicated file and `git blame` on each implicated line (both read-only). Record the commit that last changed the line and its date.
5. Check the project's prior record. Run `frank kb map WORDS` on the symptom first (every past finding, one line each). Search the project's own notes, decision records and issue text for the symptom's words, and `git log --grep` on them, and name each hit with its path or sha.
6. Decide the verdict. FRESH when the implicated line was changed on or after the commit the evidence shows the symptom first appearing; PRE-EXISTING when the implicated line predates the first appearance and the record shows the symptom was already known or unaddressed; UNKNOWN when the evidence does not separate the two. Name the evidence for the verdict.
7. Find the root cause at its first wrong decision. Trace back from the failing line to the earliest point where the code made the decision that produced the symptom, and name that file:line. Stop there; a later line that only carries the bad value is a symptom.
8. Write the fix plan. Name the file:line to change, the change in one sentence, and one done-when command that a later builder runs and that prints a result proving the fix. Write the command; do not run it.
9. Yield. Open the report with the verdict (FRESH, PRE-EXISTING or UNKNOWN), then the root cause file:line, the evidence each step quoted, the fix plan and its done-when command.

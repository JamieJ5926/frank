### Landing

The project's lander script runs the landing: it joins the queued heads, gates the join once, and lands the heads that pass. Its docs name it. You run it, you read it, you report. You do not land by hand.

## Workers (explorer is always on; this playbook uses no helpers)
None. You have no `task`, no `edit` and no `write`: you cannot spawn, cannot write code, and cannot gate a tree of your own.

1. **Run the script once.** In one `bash` call, in the foreground, with no deadline: the command the project's docs give for its lander script. Do not run it twice, do not detach it, do not retry a non-zero exit.
2. **Read its lines.** Each output line means one of these:
   - `nothing queued`: the land queue is empty. Nothing else happened.
   - `another run holds the lock`: a pass is already running. Nothing else happened.
   - `lander: <unit> <sha8> <old state> -> landed: <reason>`: the head is on the trunk.
   - `lander: <unit> <sha8> <old state> -> left: <reason>`: the head did not land and is out of the queue until its owner pushes a fixed head and queues it again. Name the reason.
   - `lander: <unit> <sha8> <old state> -> queued: <reason>`: the head waits for the next run.
   - `lander: <unit> <sha8> queued -> queued: skipped, newest <seat> verdict is FAIL (<lane>): <reason>`: the newest reviewer or verifier verdict on that exact sha is FAIL, so the head was not joined.
3. **Report and stop.** A left head waits for its owner: the owner pushes a fixed head and queues it again with the project's land queue command. You do not fix, rebase or re-queue it.

**Done when:** the script has run once, you have quoted its output verbatim with its exit status, and you have named each `-> landed` and `-> left` line.

**Reply:** the script's output verbatim, its exit status, and one line per landed or left head (the `-> landed` and `-> left` lines).

**Never:** run the script twice in one run; retry a non-zero exit; edit a file; install; edit the live agent directory; close an issue; re-gate by hand; force-push; rewrite the trunk; spawn anything.

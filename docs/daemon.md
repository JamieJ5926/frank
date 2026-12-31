# The `frank-daemon` binary

`frank-daemon` is the binary of the `frank-daemon-bin` package, built and installed beside `frank`. `frank daemon start`
spawns it: `frank-daemon-control` (`daemon_spawn.rs`) runs `<bin dir>/frank-daemon`, the file
next to the `frank` that was run. Nothing else starts it.

## Starting it over ssh

`frank daemon start` detaches the daemon (a double fork and `setsid`, with stdin on `/dev/null`), so the daemon and the lanes and jobs it runs keep running when the ssh session or script that started them ends. A later session finds them with `frank daemon status`, `frank lane list` and `frank daemon ps`.

The daemon keeps the environment of the shell that started it. A `keyEnv` account (`frank login <provider> --key-env VAR`) reads `VAR` from the daemon's environment, not from each later session's shell. `frank daemon install-service` writes a systemd user unit (or a launchd plist on macOS) that carries only `HOME`, `PATH` and `FRANK_CODING_AGENT_DIR`; add the variable to that unit yourself (`Environment=VAR=...` in systemd) or start the daemon from a shell with the variable set. A daemon restarted without it fails a model call for that account with `model '<id>' via account '<label>' has no key: environment variable <VAR> is unset or empty`.

Source: `crates/frank-daemon-bin/src/main.rs`. It takes the reload carry, installs the providers
(`frank_providers::install`) and the build id (`frank_build_stamp::BUILD_ID`, the stamp `frank` prints),
sets the doc source, takes the daemon log, then calls `frank_daemon::run_from_args`, the daemon library
in `crates/frank-daemon`.

The daemon's `--agent-dir` is the folder its settings, its `[machines]` rows, its lanes and its job output
folders (`<agent dir>/scratch/jobs`) come from, whatever `FRANK_CODING_AGENT_DIR`, the daemon socket
variables or `HOME` say. `run_from_args` hands it to `frank_config::app::set_daemon_agent_dir` before the
first settings read, and sets no environment variable, so a child does not inherit it. A daemon run from a
cargo build folder still gets the redirect in [configuration.md](configuration.md) when that folder is the
live one.

## What it serves

- `frank daemon start` returns once the daemon answers `daemon ready` and its socket path.
- `frank lane spawn` starts a lane on the daemon, and `frank lane list` reads the lane roster from it.
  The daemon asks for a listen backlog of 1024, and the kernel clamps it to `kern.ipc.somaxconn`
  (128 by default on macOS; raising it needs a root sysctl). A burst beyond that while nothing accepts,
  as during a reload's exec until the new image's accept loop runs, is refused. `UnixClient::connect`
  retries a refused connect, pausing 100 ms between tries, only while the `activation.json` for that
  socket is `pending` or `ready` with a live pid and an unexpired `readyByMs`. `readyByMs` is the
  reload's deadline, written from `daemon.reloadReadySecs`. A `ready` record keeps it, because `ready`
  is published before the accept loop runs, so the retry ends at that bound. With no daemon, or a
  stale socket file, it fails at once. The record is
  looked up beside the socket, so a very deep `daemon.dir`, whose socket is moved to a hashed temp
  path, gets no such retry. A lane verb also retries a refused connect for its reattach wait while a
  reload is in flight or a live daemon holds the lifetime lock, so a spawn burst that overflows the
  queue answers instead of printing `daemon not running`; with neither it still fails at once.
- `frank daemon stop` stops the daemon and prints its pid and build. Without `--force`, a stop of a daemon with lanes running asks first when stdin is a terminal and refuses when it is not; it then sends SIGTERM and drains for the full drain budget, and never escalates. `frank daemon stop --force` bypasses that ask and refusal, including when the daemon is already draining (which without `--force` just waits for it to finish and records the operator stop, so a client does not respawn it): it is bounded at about 55 s, escalates SIGTERM, SIGTERM, then SIGKILL, each step only while the same pid still holds the lifetime lock, and may lose unfinished work. The stop takes the startup lock only to write the `STOPPED` marker (and its `restarts.tsv` row and `daemon.log` line) and then send the request, and releases it before the drain wait, so a second stop during a drain is not refused; it records nothing again, and without `--force` it sends no second signal. A stop that finds the lock held by a start is refused and writes nothing. A request that cannot be sent leaves no marker; a drain that outlives the wait keeps it, so no client starts a daemon until `frank daemon start`. When `FRANK_SCRATCH` (a scratch root) is set and the resolved daemon dir is not under it, stop refuses before it writes the `STOPPED` marker or signals anything: it prints both paths and exits non-zero. `frank daemon restart` and `frank daemon reload` refuse the same way, as do the chat's `/daemon stop` and `/daemon restart`; in the chat `--yes` is only the confirmation `/daemon stop` takes (it skips the picker), not a bypass of the scratch refusal. `frank daemon stop` falls back to the daemon's socket stop when the pid cannot be signalled.
- What each stop does to a lane's running `bash` call. Every local `bash` command runs as a recorded job:
  plain, `async: true`, `pty: true`, and a plain one started while `bash.maxJobs` jobs are running. The last
  waits in the foreground, does not count toward `bash.maxJobs`, is never moved to the background, and is killed
  on cancel like any foreground command. A restart, `frank daemon restart`, the chat's `/daemon restart` or
  `frank daemon reload` returns the result of a plain or `async: true` recorded job to the resumed lane; a
  foreground command is waited for up to its wait default, and an `async: true` call gets its job id while the
  job runs on (see [Reload and restart](#reload-and-restart)).
  A `pty: true` command is recorded but does not count toward `bash.maxJobs` and waits in the foreground. It
  cannot run on because its terminal cannot move to the new daemon. On restart or reload, the daemon ends its
  terminal's process group before the new daemon starts; the resumed lane gets the output printed before the cut
  and a line saying the command was cut. A `frank daemon stop` without `--force` leaves other jobs running for
  the daemon that resumes the lane; the next daemon marks a `pty: true` command cut. A seat without the `jobs` tool
  cannot move a command to the background: its command waits in the foreground however long it
  runs (its `timeout` still ends it), and `async: true` still needs the `jobs` tool. A drain that cancels lanes
  kills it. `frank daemon stop --force` ends it: once the
  stopped daemon has released its lock (it handed over, hung and was killed, or crashed during the stop),
  the command reads the daemon's `groups/` records, sends SIGTERM to each process group a lane owns whose
  leader still has the recorded start time, waits up to `bash.killGraceMs` and sends SIGKILL to the rest.
  The lanes stay listed for the next start. It leaves alone a `persist` service (it has no record), a
  group no lane owns, a group whose id was reused, and every group when a successor daemon already serves.
  A group recorded by an older build carries no lane mark and is not ended.
  Before each signal the command writes it into the group's record (`stopped=15`, then `stopped=9` for a
  leader still running after the grace). The next daemon reads a job of that group as ended by signal
  SIGTERM (exit code 143) or SIGKILL (exit code 137), even when its shell wrote 0 on the way out. An exit
  file written before the `stopped=15` record keeps its own code. A command that ends between that
  write and the signal, or in the same file-clock tick, reads as killed, and so does one whose own
  SIGTERM trap exits after the signal.
- A `LaneLand` request (wire op `lane_land`, `frank-rpc` `Op::LaneLand`) is refused with an
  `unsupported` error that names `frank-factory land`. This repo lands branches through
  `frank-factory`, not through the daemon.

Panics unwind in every build (release and dist). The archive index writer catches a panic per job (`crates/frank-archive/src/index.rs#run_writer`, `crates/frank-archive/src/index.rs#write_job`) and goes on with the next job. A panic that escapes `run()` is logged and exits the daemon with code 101 (`crates/frank-daemon/src/lib.rs#run_from_args`). Do not set `panic = "abort"` in `Cargo.toml`: it turns both recovery sites into dead code.

## File modes at start

At start the daemon sets its daemon directory (`daemon.dir`) to mode 0700 and its token file to mode 0600.
The token file is the file named by `--token-file`, or `daemon.tokenFile`, default `token`, inside that
directory. Its Unix socket is set to 0600 when it is bound. Each mode is read back after the change. For the directory
and the token file, a filesystem that does not take the mode refuses the start: the daemon prints one line
naming the path and the mode it wanted, exits non-zero and does not serve. For example:

    frank-daemon: the daemon directory <dir> must be mode 0700: <error>

## Reload and restart

`frank daemon reload` runs the daemon's own binary again from its exec target: the `frank-daemon` the
daemon started from. When that file is gone, the daemon looks for `frank-daemon` in `update.binDir`
and execs the build found there. When no build is there either, the reload is refused and the daemon
keeps serving with its lanes running. `frank daemon reload --force` reloads even when the settings under
the agent dir do not load: the new image starts with the argv this process runs with, and `daemon.log`
names the failed check and who asked (`reload check failed, reload forced, asked by …`).

A reload does not let running chat turns run to their end. Each running turn, the one that asked included,
stops at its next model request, once its current tool calls are done and recorded, and the new build
continues it from there. A turn still inside one tool call or one model reply after `daemon.drainSecs` is
handed over as it is: the new build resumes it with that open call answered as interrupted, or with its
job's text when a job holds it. A wait the restart cut (`task` with `wait`, `hub` with op `wait`, `jobs` with
action `wait`, or the `wait` tool) goes on instead: the resumed turn runs the same call again under its own id
before its next model request, so the transcript holds one call and one result. Its time limit starts again, and
a queued message or a cancel ends it as before the restart. In a lane that `frank lane revive` continues with new
text, a cut wait ends with a result that says the restart ended it, so the text does not sit behind the wait.
On a restart or a reload, a running `bash` call is the exception to the handover above: the resumed lane gets its
job's output as that call's result, after waiting up to the wait default for a foreground command (an `async` call
gets its job id back while the job still runs). A `pty: true` command is ended by the restart or reload, and its
call gets the output it had printed so far and a line that says so. A `bash` call no job was recorded for (a remote
shell, or a call cut before its command started) is answered that the command may still be running, and must not be
run again.
If the reload is refused, the stopped turns go on in the running daemon.
Lanes are handed over without a wait. A lane still being admitted — waiting to be placed or for its folder — keeps its saved start, and the next start runs its admission again with its brief and resume file (`docs/lanes.md`, Queued resumes after a restart). `daemon.log` gets
`frank-daemon: reload drain ended in <ms> ms with <n> turns parked at a request boundary`. A stop is unchanged.

A plain `frank daemon reload` (not `--installed`) whose connection closes before the report is read as the daemon having exec'd first, when it reads the request after the exec. The client then polls the status every `daemon.reloadPollMs` for the build it asked for, for the reload's own wait budget (the drain, exec notice, readiness window and lane-fact write wait the reload reply states), and prints `daemon pid <pid> now runs build <build>` when that build answers. When none answers in time, the error names the close and the build that does answer, or that nothing answers. `frank host update` on a peer waits for the new build in its own way, bounded by `update.readyWaitSecs` (docs/update.md, `frank host update`), not by this reload budget.

The keep-awake hold (`daemon.keepAwake`) does not cross a reload. Just before the exec the old image ends
its own hold child and spawns no other, and the new image takes its own, so the hold is off for that short
span and one daemon has at most one hold child. A `caffeinate` another program started is not touched.
Copies an earlier build left behind stay until that daemon process exits: a reload keeps the pid.

On a key holder, a reload onto a target build that supports relay handover (checked from a marker in the
target binary, as for the main listen socket) carries compatible model-relay endpoints across the exec
instead of restarting them. For a machine row whose relay configuration is unchanged and whose reverse
`-R` forward is live and local relay listener bound, the reload hands the existing listener descriptor
and the running `ssh -R` lease descriptor to the new image rather than closing them. The peer's
`relaySocket` and the key holder's `<daemon.dir>/relay/<name>.sock` keep their bound paths and socket
inodes, and the same ssh process keeps the reverse forward open. The new image adopts both and becomes
their single owner: no second owner closes the lease or rebinds either socket. The `-L` lane-control
forwards are not carried and still stop and restart before the exec as before.

After the exec, normal reconciliation and shutdown still apply to the adopted listener and forward on
the new image. Changing `ssh` or `relaySocket` replaces the reverse forward: the old forward stops and its
replacement starts only after the stop finishes. The local listener is retained as long as the named
machine row still has `relaySocket`; a new row starts its listener. Removing `relaySocket` or the machine
row stops the local listener and removes its socket file. A daemon shutdown also closes the adopted listener and
ends the ssh process by closing its lease. When the reload target is an older build without relay handover support, the
reload uses the old restart behavior: relay forwards and listeners stop before the exec and the new
image binds and starts them again. Neither path promises that model calls already in flight survive
the exec, nor that no caller can see a refused, delayed or cut connection around the reload.

`frank daemon restart` execs the daemon in place onto the installed build (`update.binDir/frank-daemon`)
when the running daemon answers, so the socket is served by the same process throughout. The exec cuts a
connection the old image had already accepted, and the lifetime lock is free until the new image takes it, so
`frank daemon status` asks again within its own timeout while a reload is in flight or a live daemon that
is not draining holds the lock. With no daemon it still answers `daemon not running` at once. `frank host status` asks its local daemon the same way, waiting up to `daemon.startTimeoutMs` for a slow answer, so a busy daemon keeps its fields. When that build
is not in `update.binDir`, it execs `daemon.binary` as a reload does. A refused reload is returned with
its cause and the daemon keeps running: restart does not stop it. Only when no daemon answers does it start one.
Restart's forced reload names its caller (pid and command) in the handover and in a forced-reload log line. `frank daemon restart` sends that forced reload when the daemon answers (`crates/frank-daemon-control/src/daemon.rs#restart`), so it parks running turns at their next model request as a reload does, and never escalates; the chat's `/daemon restart` does not drain: it stops with `Stop::Handover` and starts (`crates/frank-chat/src/cmd_daemon.rs#restart`). A `frank daemon stop --force` is likewise bounded (about 55 s), escalating SIGTERM, SIGTERM, then SIGKILL only while the same pid still holds the lifetime lock.

`frank daemon log --restarts` prints one row per daemon restart: TIME, WHY, OLD BUILD, NEW BUILD, TURNS CUT,
TURNS RESUMED, LANES REVIVED, UNREACHABLE (s) and CAUSE. WHY is `install` for a reload onto an installed build, `manual`
for an explicit reload, and for a death row `crash` (no exit logged) or `signal` (a caught stop signal). CAUSE is what the daemon found about the death: a signal and its sender pid, a macOS
crash report's signal and faulting thread, or `no record`; it is `-` for a reload and for a row read only from
`restarts.tsv`, and a cell longer than 120 characters ends in `…`. Each reload also appends one row to `restarts.tsv` in the
daemon dir (tab-separated: time, why, old sha, new sha, turns cut), written before the exec. A `stop` row and a `manual` row with a caller have a sixth column, `caller`: the asker's pid, its parent chain up to pid 1 with each command line, its cwd, and whether `FRANK_LANE_DEPTH` and `FRANK_LANE_DAEMON_SOCKET` are set (names only, never values); the reload client captures it before the request and sends it on the wire, the daemon sanitises it (tabs and newlines become spaces) before the row, and a reload with no caller keeps the five-column row. A `stop` row's text is one line in `daemon.log` beginning `frank daemon stop: asked by`; a reload's is in its `explicit reload (…)` exit line. A forced reload (`frank daemon reload --force`) reloads even when the settings do not load, and `daemon.log` carries `reload check failed, reload forced, asked by …` (`asked by peer pid unknown` when no caller was captured). `restarts.tsv` is needed
because `daemon.log` keeps only two files of 2,000,000 bytes each; vault skips are summarized (one summary per skipped dir per settle), so they no longer fill the log in seconds.
The daemon also appends one row per event to `stale-batches.tsv` in the daemon dir (tab-separated: time, state, sha, branch, `batch=<id>`, detail) for coalesced stale-head autoland-retry batches; at a real exit (shutdown, committed handover) pending batches are persisted `cancelled` and their groups termed, so a refused handover never kills a retry.
With no `restarts.tsv` the command reads the two log files alone. A cell reads `-` when its value was not
measured: a row read only from `restarts.tsv`, whose log lines have rotated away, prints `-` for TURNS RESUMED,
LANES REVIVED and UNREACHABLE (s), and a death row prints `-` for UNREACHABLE (s) because the log carries no time
of death.

A `crash` row is also written to `restarts.tsv` when the daemon exits unexpectedly: a caught panic or fatal error logs one with the panic/fatal note as its detail, and an idle exit logs one with the idle note. `frank doctor`'s `last exit` row summarizes these rows and the `daemon.log` tail, including the count of `loop lag ms=` over 10000 in the last 24 hours and the maximum.

After a `PASS` install, the install check runs `frank host update <machine>` for each peer whose daemon build differs, one install's peer updates at a time, after the install lock is released. `update.install = manual` turns this off. A failed update prints a `WARN` naming the command and never fails the install. The output is appended to `peer-update.log` beside the install ledger. The peer update also sends the agent folder and fast-forwards the peer's checkout (`docs/update.md`, `frank host update`).

When a session's agent is built, a model row's `warning` line goes out once per process for each distinct text: a daemon writes it to `daemon.log`, and a chat with `chat.placement = "outside"` shows it on its screen. A `/model` switch returns the warning directly, so it shows on every successful switch. A retired-seat notice also goes out once per process for each distinct notice, keyed on the notice text, which names the path; that path can be a folder or a flat file.

### How a daemon says it died

At start the daemon writes at most one line about the run before it. A run that logged no exit gives
`unclean exit: the previous daemon, pid <pid> build <build>, left activation <state> with no exit logged: <cause>`;
a run that exited after a stop signal it caught gives `the previous daemon, pid <pid> build <build>, exited on
<cause>`. Only the unclean line's `<cause>` can name a crash report, a host restart or a missing heartbeat or boot time:
the newest crash report under `~/Library/Logs/DiagnosticReports` for that pid (its signal, its subtype and the faulting
thread), or `no record`. The clean line's `<cause>` names the signal and the pid that sent it, and nothing else.
A clean exit with no caught stop signal writes nothing, and a `frank daemon stop` from the CLI records itself as
`frank daemon stop: asked by` and gets no separate death line, because the asker is already named.

A stop signal (SIGTERM, SIGINT, SIGHUP, SIGQUIT) is named the same way, in two places: beside the handler's `received` line in `daemon.log`, a `signal sender` line naming the sender's pid and command line, its parent chain up to pid 1 with each command line, its cwd, and `unknown` for the daemon's own `FRANK_LANE_DEPTH`/`FRANK_LANE_DAEMON_SOCKET` flags (they are the daemon's, not the sender's); and one `restarts.tsv` row with why `signal`, the current build as the old build, `-` as the new build, and that same text as the caller column, appended at the exit door however it exits (hand over, drain, or forced exit on a second signal) with the turns that door cut as turns cut: a settled drain cuts none, a handover the turns it marked, a timed-out drain the turns still running at its deadline, a second signal the turns still running when it lands. The next start merges that durable row with its log-derived signal row, so one signal death shows once, even when the log row's old build reads `unknown` (the predecessor's activation record was absent); a durable row pairs only with the first signal log row at or after it, so a later death whose durable row failed to land never merges into an older death's row. The sender's command line is cut to `daemon.signalSenderArgvMaxChars` characters (`0` names the pids only); the sender read runs on a thread waited at most a second before the driver proceeds, so a stalled filesystem or a full stderr pipe delays the drain by that bound at most. The handler records only the sender's pid, in one atomic store; everything else is read here, out of signal context. A sender that has already exited by then reads `sender exited before it could be read`, and a signal that carried no sender pid reads `signal sender unknown`; neither cell is ever empty.

A wire stop or a wire reload is written down before the daemon acts on it, with the caller read from the unix
socket: `wire stop asked by pid <pid> <command line>`, and the same for a reload; where the platform gives no
peer pid the line reads `asked by peer pid unknown`. A forced reload whose settings check fails adds
`reload check failed, reload forced, asked by <pid and command>` (or `asked by peer pid unknown` when the
request carried no caller) to `daemon.log`, and the reload's `restarts.tsv` row carries the caller as its
sixth column. `frank daemon stop` from the CLI still sends SIGTERM and
records `frank daemon stop: asked by` with the asker's process chain, so `daemon.log` names the caller either way.

A planned reload or stop that hands the turns over marks each running turn, and the next start resumes it; a drain
that does not hand over marks nothing. A daemon that dies without the handover (SIGKILL, panic, a drain timeout)
leaves the mark unwritten, so the next start reads the tail of each session's transcript and treats an unfinished turn
it finds there as cut: its job journal is kept, and its unanswered tool calls are answered as a handover answers them
(a running job's output, else `aborted`), with each cut wait run again. The turn is resumed with no second user entry when the transcript already
ends on the user's ask, and with the `[common] resumed` note otherwise. A resume the user cancels writes an `aborted`
reply, so a later start does not run that turn again. A user row with no model request written after
it is a branch fork, not a turn, and is left alone. A wake turn, whose prompt is a job-completion notice, is resumed the
same way. A reply that stopped, hit the length limit, was refused, errored or was
aborted ended its turn, so a cancelled turn is never resumed. `frank daemon log --restarts` counts each resume attempt
under TURNS RESUMED, not a completed reply. Lanes are not part of this: a lane cut by a crash is resumed or settled
Failed with `stopped by a daemon restart` by the lane restart path, and `frank lane revive --batch` revives the ones
settled that way. A placed (remote) lane is settled the same way by its own machine: after a peer daemon restart,
such as a `frank host update` on that peer, the peer's new daemon resumes it or settles it Failed. Resumes come from `resume_or_settle_after_restart`
(`crates/frank-daemon/src/lanes/runtime/resume.rs#resume_or_settle_after_restart`) and its paced `pace_resumes`; `sweep_stranded_running`
(`crates/frank-daemon/src/lanes/runtime/resume.rs#sweep_stranded_running`) is only the tail that settles the local Running rows that have no live entry. The placing
daemon's mirror absorbs that terminal state. A restart of the placing daemon itself re-attaches each mirror to its peer: one whose spawn the peer never answered repeats the request stored at `<agent dir>/remote-spawns/<lane>.json` under the same key, which finds the lane the peer already started, and one with no stored request settles `Failed` with `interrupted: the daemon restarted before <machine> accepted the spawn; spawn again with the same key`. A mirror cancelled here while its spawn or cancel was unanswered repeats the stored spawn or the cancel until the peer answers. `frank doctor` fails its lanes row for a placed lane whose placing
daemon reads it as stalled and whose last activity is `PLACED_SILENT_MINUTES` (10) minutes old, and it exits 1.
The placing daemon raises `stalled` only with nothing in flight: no tool call, no yield hold and no open model
request (`agent_tree::is_stalled`). A provider outage wait re-announces itself every `hold_tick`, a third of
`lanes.stallSecs`, so the waiting lane's last event stays fresh. A placed lane whose transcript is not synced yet
takes its last activity from the peer's own timestamps, compared with this machine's clock without offset
correction, so a skewed peer clock moves that check.

Startup order after an exec is: arm the reload deadline (`daemon.reloadReadySecs`),
lifetime lock, orphan-group sweep, `mark_pending`, lane load, session-registry load
(every descriptor file), socket bind or adopt of the exec-carried listener, then
`mark_ready` and the `ready` log line; lane resume runs after ready. The accept loop starts later
still, so a `ready` record does not yet mean the daemon accepts. A child whose
socket is inherited queues on the listener until the new image accepts, up to the kernel's
clamped backlog; a connect beyond it is refused and retried as described under
[What it serves](#what-it-serves).

The reload deadline only rolls back when a rollback can actually run. When the
`frank` beside the daemon reports a build other than the one `frank-daemon.prev`
holds, restoring would split the installed pair, so the rollback is withheld: the
deadline logs one `still starting; no rollback` line, writes no
`frank-daemon.failed`, removes no record and does not exit — the reloaded image
keeps starting in place (the socket resumes answering once it reaches ready,
instead of the machine sitting with no daemon until a client spawns a fresh one).
Only a dead pid takes the withheld path that clears the reload record for a fresh
start, and only a real restore writes `frank-daemon.failed`.

A reload that ran the same build it replaced (`frank daemon reload --force` is the usual case) takes no rollback
at the deadline either. The daemon writes one `still starting` line to `daemon.log`, does not exit and keeps
starting, and a later start prints no rollback refusal. The known cost is that a same-build image that truly hangs
holds the lock until `frank daemon stop --force`. When the builds differ and `frank-daemon.prev` is unreadable or is
not the replaced build, the rollback is refused: the reason is written to `daemon.log` and the daemon exits.

## Scripted build

The `scripted` feature of `frank-cli` builds the scripted provider into both binaries: it forwards to
`frank-providers/scripted`, and `crates/frank-providers/src/lib.rs` installs it in each. It is on by default
(`default = ["scripted"]` in `crates/frank-providers/Cargo.toml`), so every `frank`, `frank-daemon` and release build carries it. Only a build of `frank-providers` alone with `--no-default-features` leaves it out.
A daemon reads the file `FRANK_SCRIPTED_REPLIES_FILE` names once, at the first scripted request
(`crates/frank-ai-scripted/src/lib.rs`). It looks the variable up in its own environment, so a scripted lane
needs it set on `frank daemon start`, not only on `frank lane spawn`; a daemon started without it (and without
`FRANK_SCRIPTED_REPLIES`) fails the lane with
`scripted: FRANK_SCRIPTED_REPLIES or FRANK_SCRIPTED_REPLIES_FILE: environment variable not found`.
`FRANK_SCRIPTED_DELTA_PAUSE_MS` (default 0, read by the daemon once) waits that many milliseconds after
each text or thinking delta of a reply, so a long reply streams over seconds for a scratch panel capture.
A `FRANK_SCRIPTED_REPLIES` entry of `{"hang": true}` is a model request that never answers: it opens the lane's inflight meter and ends only when the lane is cancelled (`crates/frank-ai-scripted/src/lib.rs`).

## Returning freed memory

When a lane settles, and when the idle tick unloads an idle session (`daemon.sessionIdleEvictSecs`),
the daemon returns freed heap pages to the OS: glibc's `malloc_trim(0)` on Linux, libmalloc's `malloc_zone_pressure_relief` over every zone on macOS, so the freed heap pages go back to the OS. Without it glibc
keeps a freed block's pages in its arena, and a settled lane's memory stays resident. The call is in
`crates/frank-daemon/src/heap_release.rs`, made from `LaneSettle::release` (`lanes/settle.rs`) and
the idle tick (`lib.rs`). The trim walks the whole heap, so it runs on its own thread, not on the daemon's
event loop, and the freed pages go back on that thread at least `daemon.releaseFreePagesGapSecs`
after the previous trim, and at once when no trim ran in the last gap. One trim runs at a time; the
settles and ticks that arrive while it runs or inside the gap after it cause one more trim when the gap
ends. Nothing joins the trim thread, so a trim waiting out the gap delays neither a stop, a drain nor a
reload. It is compiled for Linux with glibc and for macOS only; elsewhere it does nothing.

`daemon.releaseFreePages` (default `true`) turns the call off.

`daemon.releaseFreePagesGapSecs` (default `1`) is the minimum number of seconds between two returns
of freed memory to the OS, so that many settles in a row do not run trims back to back and block the
main loop on the allocator's lock. Requests that arrive inside the gap cause one return when it ends.
`0` means no gap. It is used only when `daemon.releaseFreePages` is `true`, and only on macOS or Linux.

## The playbook check at settle

When a lane settles, the daemon starts the playbook check over its transcript off the main loop, in a
blocking task. The settled row is persisted first without a verdict; once the check finishes, its verdict
is recorded on the row and the row is persisted again. A verdict is dropped if the lane runs again,
settles again, or leaves the registry before it lands, and a check still in flight when the daemon exits
is lost. The check first reads only each line's header: a line whose header shows it cannot change the
verdict is skipped without building the full record, while a line that can change it, or whose header
cannot be read, takes the full parse. A lane whose first user message names no playbook is judged at that
message, and no later line is parsed.

The one-line `check-playbook-steps` verdict a settled child's task result carries runs the same check on the
blocking pool.

## Reaping settled job leaders

The daemon's idle tick waits the leaders of settled lane and session jobs, in the same blocking task as the group
reap (`crates/frank-daemon/src/child_reaper.rs`). A job is settled from its journal record (an end, or its
`<log>.exit` file), not from a `waitpid` on its leader, so nothing else waits that leader and it stays a zombie under the
daemon's pid until the tick reaps it. A leader that is still running is never waited, and a settled leader
is waited only once it has been seen exited on two idle ticks in a row, so a supervisor still holding that leader for
its exit code gets there first. The group reap follows the same rule for a leader it kills: one that outlives
its reap grace is queued as pending (`frank_proc::process_groups::register_pending_leader`) and waited on a later
reap pass (`drain_pending_leaders`, by named pid, never `waitpid(-1)`), so no defunct child remains under the
daemon; a broken spawn can still leave one, and `frank doctor`'s `defunct` row counts any it finds.

## How tool and lane children are spawned

A tool or lane child leads a session of its own. `frank`, `frank-print` and `frank-daemon` start it with
`posix_spawn`, not `fork`: they spawn themselves with the hidden first argument `__frank-session`
(`crates/frank-proc/src/exec_helper.rs`), and that entry takes the session, the process limit, the nice level
and the lane's owner token, then execs the real command under the same pid. Before the exec it marks every
descriptor from 3 up except 63 (`OWNER_FD`, the lane owner token) close-on-exec, so the program inherits only
stdio and the owner token; the daemon's log pipe read end and its terminal echo descriptor are close-on-exec too.
On Linux the entry is
`/proc/self/exe`. On macOS it is a hard link, `.frank-exec-helper/image-<device>-<inode>`, in the `.frank-install`
directory for an installed binary (pruning old generations does not reach it) and beside the binary otherwise, so
it survives an update that replaces or deletes the binary. Each binary image has one link, made by the first
process that finds none: a later start leaves it alone, because a link or unlink changes the inode's ctime and
macOS then scans the binary again. Each process holds a shared `flock` on its image until it exits or execs, and
a start removes a link only when it can take the exclusive lock and the link is the file's last name, so the
image of a replaced or removed binary goes once no process runs it. A start also removes the
`<pid>-<binary name>` links that older versions made, once that process is gone. A binary that does not call `frank_proc::exec_helper::init`, another Unix, or a start where the
entry cannot be set up (one line on stderr says why) forks as before. A missing program still fails at the
spawn (`ENOENT`; `EACCES` for a directory or a program without execute permission). A failure inside the
helper after the spawn (an exec format error, a bad interpreter, `setpriority`) exits 127 when the program
or its interpreter is missing and 126 otherwise, with `frank: cannot run <program>: <reason>` on stderr.

## Local listeners in a lane's sandbox

A lane's sandboxed bash may not listen on a TCP port unless its seat is named on `lanes.loopbackListenSeats`, which is empty by default. A lane under approval mode `project` gets the same grant whatever its seat (see [tools.md](tools.md#when-frank-asks)). A listed seat may accept TCP connections on any address of this Mac, so a server it binds to `0.0.0.0` can be reached from the local network, and it may connect to any TCP service on this Mac; binding to `127.0.0.1` keeps a server local. To turn it on for `verifier`, put this line under `[lanes]` in the global `settings.toml`, then start a new daemon process:

```toml
loopbackListenSeats = ["verifier"]
```

## Disk bounds (`frank doctor`)

`frank doctor` prints one row per place below with its on-disk size and bound, and FAILs a row over its bound; the big-store rows after the list are a separate record. The text report prints each group of rows as soon as it
finishes, with the big-store rows last among the checks, before `silent faults`; `--json` prints one array at the end.
The disk rows themselves only measure; each FAIL row's `fix` names the enforcer that reclaims. Two of them run
only when their owners run: the sessions vacuum runs on an explicit prune (`sessions.vacuumAfterPrune`, and
`store_caps` compression can be turned off), and the mirror `gc --auto` runs inside the build script's free-space
prune, not in reaction to `doctor.gitStoreMaxGb`. A FAIL row alone reclaims nothing.

- `lane-targets`: the build output of every lane under the lanes root — `lanes.laneTargetMaxGb` (20 GiB).
  It counts `<lane>/wt/target`, each cargo target (a dir holding `.rustc_info.json`, or a `CACHEDIR.TAG` whose text says `created by cargo`)
  directly in `<lane>`, and every one in `<lane>/tmp` and `<lane>/scratch*`, at any depth; a git checkout
  is not itself a target outside `wt`, symlinks
  are not followed and the 200000-entry scan cap counts per lane. The row shows the settled and running shares
  and holds their total to the bound. Only settled lanes can be cleaned; the daemon's passes are described below.

  `frank lane revive` can continue a lane that ended failed, cancelled or out of budget and has a transcript. The daemon removes the whole lane folder of every ended lane (completed, failed, cancelled or budget) at settle or within one 60 s retire tick, after saving unsaved work to verified bundles under `<agent_dir>/data/lanes-kept`; a revive checks out a fresh worktree from the lane's branch and reapplies `frank/wip/<lane>`. Running or held lanes, a folder a running or held revived lane works in, a held restart casualty (for `max(lanes.casualtyKeepSecs, lanes.worktreeKeepHours)`), `lanes.keepLaneIds`, a dir a live process names or holds open, and a failed save keep their folder.

  The daemon runs two lane target passes. `sweep_lane_targets`, at the retire timer's start and then about once a minute, looks only at the fixed places: `<lane>/wt/target` (when the worktree ignores it), each `<lane>/wt/target.partial.*`, `<lane>/target`, and `<lane>/tmp/target` (only when `tmp` is a real directory, not a symlink), each only where cargo marked it. For each one it removes the dir whole when cargo's own entries are all it holds, else only those entries, and it removes nothing when the dir holds `.git` or a git-tracked file. It lists only each lane folder's top level and never walks a folder's tree; it is the pass that keeps the `lanes.reclaimGraceMinutes` settled lanes clean. `sweep_lane_targets_bounded`, below, looks at those places except `<lane>/wt/target.partial.*`, and also at `<lane>/scratch*/target`, at `tmp` or a `scratch*` itself when cargo built there, and at a cargo target directly in `<lane>`. Settle retire removes the whole lane dir (see "What a settled lane keeps" below). The reclaim or refusal trigger is decided by
  `crates/frank-loadbalance` (`disk.rs`).

  The bounded pass runs at daemon start and then on the first heartbeat tick an hour or more after the last one the
  serve loop asked for (`daemon.heartbeatSecs` 0 means at start only; the root daemon of a split does not
  repeat it). Two bounded passes never run at once. No lane start waits for a pass or makes it skip: it claims a lane dir only
  while it deletes in it (a dir a retire thread or the other pass holds is skipped), and a starting lane's row is stored in `lanes.tsv` before the lane is placed. A repeat also keeps the output of a settled lane
  held for its child's wake run. A pass over folders that need nothing reads each lane folder's top level and a few fixed paths, and lists the processes only when the total is over the bound (the minute pass lists them only when it found candidate output).

  The bounded pass takes a target only at the fixed places: `<lane>/wt/target`, whether or not the worktree ignores it, a cargo target directly in
  `<lane>` (such as `<lane>/target`), and in `<lane>/tmp` and each `<lane>/scratch*` the folder itself and its `target`;
  each needs a cargo marker (the test above) and no file
  git tracks. A folder of copied programs, `<lane>/builds` or `<lane>/bin`, has no such layout and stays. The row
  applies the same layout test, without the git questions. It runs on a thread of its own, so neither
  the daemon's start nor its serve loop waits for it, and it claims each lane dir before it removes anything in it. It removes oldest first until the total is within the bound. From
  `<lane>/wt/target` it takes only cargo's own entries: profile and target-triple dirs, `CACHEDIR.TAG`,
  `.rustc_info.json`, cargo's lock and report files, the `.seed-sha` build stamp, `doc`, `tmp` and `package`.
  Each goes whole, a hand-made file inside one included. Anything else at the target's top level stays, and so
  does the target. From any other target in the lane dir, one directly in it included, it takes only build output
  (`cargo_parts`): in each profile dir the files cargo would name so in `deps`, `examples`, `build` and
  `incremental` (`build/<pkg>/out` whole), and each program or library a `<stem>.d` beside it names. Every
  other file stays, `doc`, `tmp`, `package`, the marker files and notes included, and so do a profile dir or
  folder holding a git checkout and any symlink.
  A target whose removal would free under 64 MiB is skipped. A target is never taken while a process's command line names it
  or a running lane uses its lane dir: the lane itself, a lane it was revived from, the dir its cwd is in, or one
  a bash or eval call of its transcript works in. The sweep uses the roster the daemon held when the pass
  began and reads
  `lanes.tsv` again right before each removal, so a lane revived during the pass keeps its target; a failed process listing or an unreadable `lanes.tsv` ends the pass. When the
  total stays over the bound and running lanes hold some of it, one log line says so.
- `tmp-roots`: `${TMPDIR:-/tmp}` scratch roots — `doctor.tmpMaxGb` (10 GiB); the reclaim or refusal trigger is decided by
  `crates/frank-loadbalance` (`disk.rs`).
- `git-store`: the build mirror `$root/mirror.git` — `doctor.gitStoreMaxGb` (20 GiB); the build script's
  remote prune runs `git --git-dir="$root/mirror.git" gc --auto --prune=2.weeks.ago` after its worktree prune;
  the reclaim or refusal trigger is decided by `crates/frank-loadbalance` (`disk.rs`).
- `transcripts`: the session transcript tree — `sessions.maxBytesGb` (0 = off); daemon `store_caps`
  compresses oldest plain transcripts until under bound, never deletes; the reclaim or refusal trigger is
  decided by `crates/frank-loadbalance` (`disk.rs`).
- `sessions_db`: `sessions.sqlite` — `doctor.sessionsDbMaxGb` (20 GiB); report-and-FAIL only, the
  archive vacuum is owned by `frank-archive` cuts (`sessions.vacuumAfterPrune` after a prune); the reclaim or
  refusal trigger is decided by `crates/frank-loadbalance` (`disk.rs`).
- `metrics_db`: the metrics index — `metrics.maxDbBytes` (8589934592 bytes); daemon `archive_loop`
  prune via `crates/frank-archive` rollup; the reclaim or refusal trigger is decided by
  `crates/frank-loadbalance` (`disk.rs`). The prune holds the database's write lock one step at a time
  (a delete sub-window, an FTS merge step or a vacuum step), and pauses after about a second of holds, so the
  call writer and other writers get in; the log's `longest write lock` is the longest such hold, not the wait for it.
  The prune finds the row windows that hold rows to delete with plain reads before it takes the write lock, and takes the lock only for their sub-windows.
- `lane-tmp`: `<lane dir>/tmp` under the lanes root — `doctor.laneTmpMaxGb` (10 GiB), applied only to lanes
  that are not running (a folder with no roster row counts as settled; a running revived lane's origin folder counts as running). Running lanes' total and largest lane
  are printed as information. The 200000-entry scan cap counts per lane. An ended lane's whole folder, `tmp` included,
  goes at settle or on the 60 s retire tick unless kept (see "What a settled lane keeps" below). The reclaim or refusal trigger is decided by `crates/frank-loadbalance` (`disk.rs`).

The `sessions_backup` row (`crates/frank-diagnostics/src/backup_row.rs`) judges the age of a file, not its size. It shows
the daemon's rolling copy of the session archive (`sessions.sqlite.bak.zst`): its path, size and age, and how long ago
the live file changed. It passes while the copy is younger than twice `backup.sessionsSecs`, and FAILs when the copy is
missing, empty or older. One missing copy passes, saying `first copy is due`: the archive file was created less than 15
minutes ago (or less than twice `backup.sessionsSecs`, when that is shorter). The age is the file's creation time, which
writes do not move and a restore cannot set, so a replaced file passes for those minutes only; on a filesystem that
records no creation time a missing copy always FAILs.

The daemon's backup thread (`crates/frank-daemon/src/backup_loop.rs`) makes a missing or late copy as it starts, then
one every `backup.sessionsSecs`. When it finds no archive yet, as on a new install, it looks again after 5 minutes (or
`backup.sessionsSecs`, when that is shorter). A failed copy waits 5 minutes, then twice as long each time, up to
`backup.sessionsSecs`. It logs the reason only when it changes. The fix is `frank daemon reload --force`, since the daemon makes a due copy as it starts and a
plain reload does nothing on an unchanged build; the `session backup:` lines in `daemon.log` say why a copy failed. With
`backup.sessionsSecs = 0` the row passes with a `warning:` that copies are off, and with no archive yet it passes and says so.

The `cold_files` row (`crates/frank-diagnostics/src/cold_row.rs`) judges the cold files of the session archive. With
`sessionSearch.coldDir` unset it passes and says that cold storage is off. Otherwise it shows the folder, the number of
registered files and the size of all cold files, and FAILs with the name of each registered file that is missing, has
another size than its SQLite header states, cannot be opened, or no longer matches its registered sha256. These checks run
every time, except the sha256, which reads the whole file: it is read again when the last matching result is 7 days old, or
at once when the file's size or modification time changed. A run starts no further sha256 after 2 seconds of them, so the
rest wait for the next run, the longest unread first; one large file can take longer. The results are kept in
`<agent>/data/cold-checks.tsv`, columns `checked_ms`, `bytes`, `mtime_ns`, `sha256` and `path`; remove the file to have
every sha256 read again. For each bad file the row counts the sessions that still have a transcript, and its fix names
the ways back ("A lost cold file" in [sessions.md](sessions.md#a-lost-cold-file)). An unregistered `messages-*.sqlite` in
the folder is named after `warning:` and does not fail the row, because no row is lost with it and it can belong to
another archive.

The big-store rows are a separate record (`store_rows` in `crates/frank-diagnostics/src/store_rows.rs`), one per
store: `transcripts`, `sessions_db`, `metrics`, `land_state` (`gate.root`),
`lanes_workspace` (`lanes.workspaceDir`), `agent_data` (`<agent>/data`), `agent_home` (`gate.home`, the agent directory's
parent by default, or the agent directory itself when it is not named `agent`), then one row per
`[[doctor.extraStores]]` entry (`name`, `path`, optional `maxGb`; `~` expands; empty by default, project settable), then
`scratch_root` (`gate.scratchRoot`, when set), then one failed row per rejected `[[doctor.extraStores]]` entry. Each row
shows the path, bytes and GiB, the change since the sample nearest 24 hours ago (within 12 h) and nearest 7 days
ago (within 24 h), `n/a` when there is no such sample, and the cap when one is set. The caps are
`sessions.maxBytesGb` for `transcripts`, `doctor.sessionsDbMaxGb` for `sessions_db`, `metrics.maxDbBytes` for
`metrics` (shown only; the `metrics_db` row above judges it), `doctor.lanesMaxGb` (200 GiB, 0 = no cap) for
`lanes_workspace`, `gate.scratchRootMaxGb` for `scratch_root`, and `maxGb` for an extra store. A `lanes_workspace` row
over its cap FAILs and names the `lane-reclaim` schedule as its cleaner; that schedule is the maintainers' and is not in
the public copy. A path that does not exist is skipped.

Each run measures and samples the database files. A directory store is walked and sampled when its last sample is
`doctor.storeWalkHours` old (default 6; 0 walks on every run); until then the run reuses that sample's bytes, adds no
row, shows when it was sampled (`sampled HH:MM`, with the date when from another day) and computes its changes from
that time. A store over its cap is walked on every run: a sample over a cap that its row judges is never reused, so a
cleaned store passes on the next run. Samples append to `<agent>/data/store-sizes.tsv`, columns `ts`, `store`, `path`, `bytes`
and `measure`; `measure` is `tree` for a whole-tree walk and empty for a database file. Older four-column rows
still read, but four-column `transcripts` rows, which missed nested transcripts, are not used as a baseline.
Samples older than a day are thinned to the last per store per day. The size is apparent bytes, a hard-linked
file counted once, symlinks not followed, the same measure as `mo analyze`. Each `frank doctor` run takes the samples, so run it
(or schedule it) as often as you want history. The walk runs on its own threads beside the other checks.

### What a settled lane keeps

An ended lane (completed, failed, cancelled or budget) leaves no lane folder and no `SCRATCH_PREFIXES` dirs under
`gate.scratchRoot` (`lane-<N>`, `v<N>`, `verify-<N>`, `verifier-<N>`, `kit-<N>`) at settle or within one 60 s retire tick
(`crates/frank-daemon/src/lane_workspace/retire.rs`, `crates/frank-daemon/src/orch/mod.rs`). Before the folder goes, the
daemon commits the lane's own `wt` leftovers to `frank/wip/<lane>` (unless already committed) and saves unsaved work in
every git repository under it to verified bundles under `<agent_dir>/data/lanes-kept/<lane>.<n>.bundle`; a save failure
keeps the folder and logs its path and reason. The whole folder is renamed to `.retiring-<lane id>-<nanoseconds>` and
deleted on a thread of its own; a failed delete is retried by `sweep_retired` at daemon start and on each 60 s tick. The same settle also retires the folders directly in the daemon's temp folder (`TMPDIR`) named for the lane's own number, `lane-<N>` or `lane<N>` followed by the end of the name or a non-digit (`retire_tmp_lane_dirs`): `lane-example` never takes `lane-example`. A folder that holds a git repository with work no remote holds is kept whole, and a link is never followed. A
revive checks out a fresh worktree from the lane's branch and reapplies `frank/wip/<lane>`.

A folder is kept only while the lane is running or held (including a held restart casualty for
`max(lanes.casualtyKeepSecs, lanes.worktreeKeepHours)`), another live lane works in it, `lanes.keepLaneIds` names it,
a live process names a path in it or holds a file open under it, or a save failed.

`frank lane revive` also continues a lane whose transcript the sweep compressed to `.jsonl.zst`
(`sessions.compressAfterDays`): the revived lane restores the plain file, as a resumed chat does. A lane whose
transcript is gone in both forms is refused at the call with `did not save the session file this spawn resumes`,
or, when the session was moved to another host, with where it went.

The other ways to carry a lane on read the compressed file too: a resume after a daemon restart,
`frank lane revive --batch`, and `frank lane spawn --resume <file>` given the plain path. The sweep keeps the
transcript's write time, so a compressed transcript is as old to `daemon.restartResumeMaxAgeSecs` and
`lanes.casualtyKeepSecs` as the plain one was.

The daemon runs one open-path listing at a time for lane cleanup (`open_paths` in
`crates/frank-daemon/src/lane_workspace/retire.rs`). On Linux one `/proc` walk builds it (descriptors, working and root
directories, executed program, mapped files and bound unix sockets); elsewhere it is one `lsof` listing. Each listing
covers the whole host because an unrelated process can
hold a lane file open. Checks that arrive after a listing starts wait together for a fresh next listing; they do not use
results from the one already running. A failed or overdue listing leaves open files unknown, even if `lsof` has exited
but its output is still open at the deadline. The checks waiting on that listing do not retire their folders. A successful
listing with no holder does not stop an otherwise eligible folder from retiring. The command-line check shares one listing
of every process's arguments and environment the same way (`command_lines`), read in process with no `ps`
(`KERN_PROCARGS2` on macOS, `/proc` on Linux): checks that arrive while a listing runs wait together for the next
one, and a failed listing leaves the command-line check unknown. macOS shows no environment there for an Apple-signed
system program, and no arguments for another user's process.

The lanes-root retire sweep, which retires the folder of any ended lane not kept by the rules above this way,
runs at daemon start and then every 60 seconds; setting `daemon.heartbeatSecs` to 0 still disables the timer but not the start's sweep. At start it reads
`lanes.tsv` and `lanes-archive.tsv`; the timer reads them only until one read has succeeded, and after that only
lists the lanes root and judges each lane from the daemon's memory. While either file exists but cannot be read
and no read has yet succeeded, the sweep deletes nothing and tries again on the next tick.

The daemon runs a scheduled `git gc --auto` on its `--cwd` (`crates/frank-daemon/src/git_gc.rs`, started from `crates/frank-daemon/src/lib.rs`). Each pass runs `git -c gc.autoDetach=false gc --auto`: it repacks only when git's own thresholds ask for it (`gc.auto` loose objects, `gc.autoPackLimit` packs) instead of rewriting every pack in the repository on each pass, and `gc.autoDetach=false` keeps the pass in the foreground so the marker is written only after it finished. Passes are `daemon.gitGcSecs` apart, also across daemon reloads and restarts: a pass that succeeds writes `frank-git-gc` in the repository's git directory, and a starting daemon waits out the rest of the interval since that file's modification time. A missing, unreadable or future-dated file counts as never run, so the first pass then runs at daemon start. A failed `git gc` is not recorded. A scratch daemon (agent directory under the temp directory or `/tmp`) and a lane-scoped one (under `lanes/<lane>/`) never run the pass. A pass is skipped, and retried after `daemon.gitGcRetrySecs`, when a process whose command line names `frank-factory gate`, `frank-factory.`, `frank-factory land`, `frank land`, or one of this repository's own landing scripts, is running (the full list is in `git_gc.rs`), or when the process list cannot be read.

## Job journal and exit-record writes

The daemon serves every chat and RPC on one thread, so the job bookkeeping's fsyncs run off it. A job's capture file
is created on the blocking pool, with the registry lock released, once its slot is reserved. A job's journal
(`journal.rs`) is written by a `jobs-journal` writer thread that runs only while there is something to write: a change
queues the registry's current state and starts a thread when none runs, and the thread writes the newest queued state
and exits once the queue is empty, so the last change is the one left on disk. When the OS refuses a thread, `submit`
writes the state in place under the slot lock. A job's exit record
(`<log>.exit`) is written on the blocking pool, and a supervisor reports the job ended only after that write
returns. Capture and exit files discarded by `take`, `prune`, a dropped registry or a discarded journal, and bash spill
files, are queued to one `capture-unlink` thread (`crates/frank-tools/src/jobs/unlink.rs`), which removes them off the
thread that serves turns; a file is therefore gone shortly after the take or prune that queued it, not synchronously.
When the OS refuses that thread, the queue removes the file in place. A journal write can therefore lag the change
that queued it by one write. A drain and a handover (which leads to an exit or an exec that runs no destructors) first
wait until every job journal this process writes is on disk and every queued removal is done (`flush_journals`):
each session's registry, a session whose turn holds its chat, and each lane's registry. Every normal process exit (the
daemon, `frank`, `frank-print`, and a chat restart before its exec) calls `flush_journals`, so the removals queued so
far are drained before it leaves.

A daemon ends only the jobs its own agent folder's daemon started. Each journal record carries that folder as
its `owner`, and a record is this daemon's only when its owner is this daemon's agent folder. A record whose
owner is another agent folder is left alone: `end_jobs` neither kills its group nor removes its capture
file, logs once that it left the group alone, and drops the record from this folder's copy of the journal;
a registry that opens a journal (`Jobs::with_journal`) skips such a record the same way instead of adopting
it. A record written before `owner` existed (an older build) is treated as this daemon's only while its
capture file lies under this daemon's agent folder; any other legacy record is left alone as above. A
normal restart, a `daemon stop --force` and start, or a binary swapped in place keep the same agent folder,
so a daemon still ends or resumes the leftovers of its own earlier run.

When a daemon discards a job journal (`discard_journal` or `discard_jobs_keep_answers` in
`crates/frank-tools/src/jobs/journal.rs`), `end_jobs` kills each of its own groups it records as running and keeps the
capture file of a job that wrote no exit file (it was still running), and keeps the capture and `<log>.exit`
file of any record whose capture file was modified less than 24 hours ago (`CAPTURE_KEEP_SECS`). Every older
capture and its exit file are queued for removal. A journal with kept records is rewritten with those records only, so
the next start discards it again (a lane that is not resumed is revisited by `discard_unresumed_journals`)
and queues the removal of its capture once that file is older than 24 hours; a journal left with no records and no kept
answers is removed.

## The serve loop and the session archive

The serve loop's own future is polled only on its own wakes, not on lane wakes. Anything it must react to needs a waker in its `select!`.

The daemon serves every in-process lane turn, every tool call and every RPC on one thread, the serve loop, a
single-threaded tokio runtime.
Blocking work there stalls the whole daemon and the chat until it returns. Nothing opens or writes the
session archive (`sessions.sqlite`) on that thread:

- task-spawn lane facts are handed per child to the same one facts writer thread as settle facts (`lane_facts::submit_lane_facts`); the spawn does not wait for the write;
- settle facts go through `record_settle_facts` in `crates/frank-daemon/src/lanes/settle.rs`, which counts commits in `spawn_blocking` and hands the facts to the one facts writer thread of the archive (`lane_facts::submit_lane_facts`); the lane's settle does not wait for the write. The writer keeps one connection and writes in arrival order, up to 256 lanes per transaction. A locked archive keeps the batch and retries until it is written (`lane settle facts kept while the archive is locked` in `daemon.log`); any other error prints each lane and drops it. The queue holds 65536 lanes; at that bound a settling lane waits up to the archive busy timeout for room, then prints its facts and drops them;
- the settle state of an ended lane goes through `record_settle_state` in the same file, which hands the write to the archive's one `frank-settle-state` thread, and the settle waits for the ack. The thread keeps one open connection to the archive and marks the lanes it has received in arrival order, up to 128 per immediate transaction (`session_archive::mark_lanes_settled`), then writes each lane's `lane_runs.report` from its final transcript (`session_archive::ingest_lane_report`), under the same busy budget and retry on a locked archive. A verifier seat lane is written on its own, straight after the batch before it: `mark_lane_settled`, `ingest_verdict_lane`, and the ready head queued on its own thread. A burst of lanes ending at once therefore does not open the archive once per lane or hold a blocking-pool thread on its write lock;
- a job's labels after its lane ends go through `record_job_labels` in the same file on one ordered thread, `frank-job-labels`, in the order the lanes ended, in `archive_write` under the same budget; a daemon that stops before the write leaves it to the next archive pass;
- a reviewer lane's verdict is written at settle, not left to the next pass: `record_settle_review` in the same file (`crates/frank-daemon/src/lanes/settle.rs#record_settle_review`, called from `crates/frank-daemon/src/lanes/runtime/turn.rs` for the reviewer seat) runs in `spawn_blocking`, writes a stub `lane_runs` row (`INSERT OR IGNORE`, `SETTLE_LANE_STUB`) for a lane the pass has not archived yet, marks the lane settled and ingests the review run (`session_archive::ingest_review_run`), retrying a busy or locked archive up to about 120 s (250 ms doubling to a 5 s cap between attempts; any other error returns at once), so the review gate normally sees the verdict without waiting for the next archive pass; if that write fails, the fallback is the next pass's `backfill_review_runs` (`crates/frank-archive/src/session_archive/review.rs#backfill_review_runs`), whose wall-clock bound is unverified live — no measured minutes are claimed for it. When the ingest leaves a reviewer PASS as the lane's newest `review_runs` row (`review_pass_head` in `crates/frank-archive/src/session_archive/queue_trigger.rs`), the settle spawns a thread that runs `queue_ready_head` in the same file for the lane's project directory, else its cwd: in the main checkout it runs `python3 <task.readyRescueScript> --head <sha> --queue` (nothing when that key or `task.landQueueScript` is empty) unless `python3 <task.landQueueScript> list` already shows that sha (by a prefix of at least 7 characters) as queued, batched, held or landed, so the head is queued at once instead of waiting for the next run of `task.readyRescueScript`; a project with no such script is left silent, a failed script call is logged and left to the timer, and each script call is bounded at 60 s; A verifier lane's `verdict` row and lane_runs.report are written the same way at settle: `record_settle_state` calls `session_archive::ingest_verdict_lane`, which synthesizes the lane row if needed and runs the archive pass's own `backfill_lane_reports` and `backfill_lane_verdicts` for that lane alone, then queues a PASS through `queue_ready_head` on its own thread.
- the archive pass runs in a short-lived `frank-daemon --archive-pass` child process, which the archive thread in `crates/frank-daemon/src/archive_loop.rs` starts every `sessionSearch.archiveSecs` (default 600) measured from the previous pass's start — so passes start `max(archiveSecs, pass duration)` apart, a pass longer than the interval being followed at once — and waits for, so the pass heap returns to the OS at child exit, and the child takes the sessions root, index file, archive file and `metrics.enabled` the daemon resolved at its start (a pin whose path is not UTF-8 travels to the child by environment, `FRANK_ARCHIVE_INDEX_PATH`/`FRANK_ARCHIVE_ARCHIVE_PATH`/`FRANK_ARCHIVE_SESSION_ROOT`, because argv cannot carry it); a pass still running after ten intervals (at least 60 s) is killed and logged as timed out, and the child ends itself at that same deadline (exit 124), so a hung pass cannot hold the archive lock past a reload; the daemon also passes its own pid (`--daemon-pid`), and the child ends itself (exit 1) as soon as that process is no longer its parent, so a pass does not keep running after `frank daemon stop` or a killed daemon (a reload execs at the same pid, so a pass runs through it; a `--archive-pass` run by hand without the flag runs to its end); a pass ended that way leaves the archive usable, its lock free and its checkpoints for the next pass; the pass pins the index file the daemon resolved for both ingestion and prune, so a live `metrics.dbPath` edit does not split them, and it writes the archive file the daemon resolved (`--archive-path`), so a live `sessionSearch.archivePath` edit cannot split it from the settle facts; a last-good floor whose record is unreadable at pass time runs that pass on the slim floor and notes it in `daemon.log`. The child's stderr is `daemon.log` itself, opened to append, and its stdout is discarded: it writes its own stamped `session archive phases:`, retry and result lines there, so a pass that runs across a reload still reports and still prunes; the daemon logs only a pass it could not start, one it killed at the deadline or one that exited non-zero. The child does not rotate the log: a pass still running when `daemon.log` rotates writes its later lines to `daemon.log.1` (and loses them if it rotates twice during the pass), so read both files; other lines the pass's libraries print carry no time stamp, and a foreground daemon does not echo the pass's lines to its terminal. A pass costs one `stat` and two checkpoint lookups per session file whether or not the file changed, so the interval is what divides that cost: a 282k-file tree on 2026-12-11 cost about 12 s of one core per pass in a debug build, not counting the content read of the files that did move. The two lookups go through a cached prepared statement (`Connection::prepare_cached` in `is_checkpointed` and `is_headerless`), so no SQL is parsed per file; the same pass's metrics prune (`prune_metrics` in `crates/frank-daemon/src/archive_loop.rs`) opens the index with the pinned `metrics.busyTimeoutMs` raised to at least 30 s and, on a locked database, retries the whole prune and reclaim up to five times after the first attempt (2/5/10/20/30 s, each logged), always with `may_rewrite = false` for both prune and reclaim, so converting a default-vacuum index remains `frank usage --prune` only;
- ask outcomes are recorded by `record_ask_outcomes_detached` in `crates/frank-tools-lanes/src/answers.rs`, which queues the finished turn; at most 4 blocking tasks (`ASK_WORKERS`, started on demand with `detach`, a dropped `tokio::task::spawn_blocking` handle, and ending when the queue is empty) drain the queue, so at most 4 judge calls and archive waits run at once and the settle facts writer is not involved. The queue holds 65536 turns (`ASK_QUEUE`); a turn arriving at a full queue is printed as left to the next archive pass and dropped, and only a root transcript is queued. A lock that outlasts the archive busy timeout fails that one job, and the next pass backfills it. When the runtime stops, the workers keep taking jobs for the archive busy timeout, then print how many ask outcomes are left to the next archive pass and drop them (a job already running is waited for). The runtime calls it from `crates/frank-runtime/src/runtime/chat.rs#end_run`;
- the user-message ask label is written by `record_user_ask` in `crates/frank-runtime/src/runtime/chat.rs`, in its own tokio task, which waits for the transcript writer without holding a blocking thread and then runs the label in `tokio::task::spawn_blocking` (crates/frank-runtime/src/runtime/chat.rs#record_user_ask); a read-only session open waits only for lines queued for its own file. A session whose header names a lane starts no task, because a lane's message is never labelled and the entry sink and the archive pass archive it; it still starts one when the global `sessionSearch.enabled` is off (no sink) or `sessionSearch.archiveSecs` is `0` (no pass);
- session pruning runs `crate::store_caps::prune_sessions_db` for the `SessionsPrune` op in `crates/frank-daemon/src/server.rs`, inside `tokio::task::spawn_blocking` (crates/frank-daemon/src/server.rs#serve). After the prune's reclaim (`VACUUM` or incremental vacuum, when it runs one), and at the end of each successful archive pass (the daemon's timer or `frank sessions archive`), `sessions.sqlite` gets a truncating WAL checkpoint: passive first, then truncate, with the same helper as the metrics index. It never waits; if a reader or writer is in the way, the WAL is left for the next pass and the pass still succeeds. A prune that returns early — `sessions.vacuumAfterPrune` off, no archive file, or `sessions.incrementalVacuum` off on a file already in `auto_vacuum=2` — does not checkpoint. When the reclaim ran, the prune's log line, `frank-daemon: sessions prune reclaim: ...`, ends with the main file and WAL bytes before and after, so a prune that gave nothing back is visible; an early return prints `skipped`, `skipped: incrementalVacuum is off` or `absent` with no byte counts.

A reload and a handover wait up to the archive busy timeout (`sessionSearch.archiveBusyTimeoutMs`) for the queued lane-fact writes (task-spawn and settle) before they exit; a write still queued at that deadline is lost with the process. A stop without `--force` waits for them the same way as it exits. The reload reply states the daemon's whole wait budget (drain, exec notice, readiness window and this write wait), so `frank daemon reload` waits on the daemon's own number, not a copy from its own settings. A forced exit (the second signal, a drain that ran out of time, or a settled drain that leaves background jobs for the next daemon) does not wait, and neither does a `frank daemon stop --force`: bounded at about 55 s, it escalates SIGTERM, SIGTERM, then SIGKILL, each step only while the same pid still holds the lifetime lock, so it may cut unfinished work short. A stop without `--force` never escalates: it drains for the full budget and is reported if the daemon outlives it.

Spawn facts use the same writer, so its log lines naming settle facts cover them too. Writes still queued when a reload or handover deadline passes, or a stop gives up, are logged by count (`N lane facts writes still queued after M ms; they are lost if this process exits now`, `stopping with N lane facts writes still queued; they are lost`).

Hub mail reads run off the loop as well. The consuming reads run on the blocking pool (`Hub::drain_inbox`, with `spawn_blocking`): `HubTool::inbox` and `wait`, the `hand_over_mail` call in `task/spawn.rs`, the `read_mail` RPC and the `hub_agents` roster (`crates/frank-daemon/src/lanes/runtime/control.rs`, `crates/frank-tools-lanes/src/tools/hub.rs`, `crates/frank-tools-lanes/src/msg/mod.rs`). A read past a cursor takes nothing and runs as a peek (`Hub::peek_inbox`). A caller dropped during such an await loses what its take drained, though the take still happened. The turn-time reads are off the loop too: `deliver_mail_off_loop`, `read_unread` and `read_unpointed` (`crates/frank-daemon/src/lanes/runtime/events.rs`), `mail_waiting`, `point_at_mail`, `Mailbox::unpointed_off_loop` (`turn_holding.rs`) and `in_inbox` (`resume.rs`). Two reads stay synchronous on the loop on purpose: `deliver_mail` at a `TurnEnd` from the synchronous `on_lane_event` sink (`events.rs`), and the hold-end `Mailbox::unpointed` reads (`turn.rs` and `turn_holding.rs`). The first sits in a sink that cannot await. The second must not await between the read and the end of the hold, or the mail could change under the hold's decision.

The `placed:<lane>` mail read that a placing machine sends on each poll runs as one job on the `frank-lane-files-writer` thread (`crates/frank-daemon/src/lanes/runtime/lane_files.rs`), because it writes as well as reads: it touches the lane's mark, writes or removes its `.ended` file, then reads the outbox, in that order (`placed_mail_in` in `crates/frank-daemon/src/lanes/runtime/remote/root_mail.rs`). The thread runs one job at a time in the order the requests came, and the loop awaits the job's result, so a slow disk delays that reply only. A job the thread did not finish answers with an error, and the placing machine reads the same bytes again on its next poll. The same thread writes the placed marks and the saved starts a restart reads (`crates/frank-daemon/src/lanes/runtime/queued.rs`). `mark_placed`, which marks a lane another machine places here, is one job on it, so it runs after the last read of an earlier lane of that name, and the spawn waits for it. The mark under the lane's own id is queued before the lane's saved start, so a saved start on disk has its mark. A clean exit, a forced exit, a handover and a reload wait for the queued jobs.

The pass's copy of model calls into `usage_events` (`archive_usage` in `crates/frank-archive/src/session_archive.rs`) does each of its four writes (copy drop, insert, backfill, turn backfill) in two steps: it first stages the rows in a temp table, which reads the metrics index and the archive without the archive's write lock, then applies only those rows. The writers above therefore wait for the apply, not for a scan of the whole usage history.

A start's settings fallback is read off the loop too. The checkout walk over the kept settings (`checkout_of` in `crates/frank-daemon/src/lanes/runtime/last_good.rs`, which stats each kept folder's `.git`) and the keep sweep (`keep_read`, which stats every kept folder) run on the blocking pool in `host_shared_off_thread` (`accessors.rs`) and in `place_and_start`'s `spawn_wire` (`spawn.rs`), so a cold start does not hold the loop on a slow volume. Before a start's reservation, `admit` and `move_lane` read the folder the request names on the blocking pool (`warm_settings`, `last_good.rs`), keeping its settings with their checkout. `check_settings_at_start` (called from `reserve_admission`) then finds that folder kept and walks nothing on the loop. What still walks on the loop: the sync `host_shared`, `spawn_detached` (the sync spawn, which has no warm-up before it), and a start whose folder `reserve_admission` derives only late, such as a resumed lane's worktree.

A chat's session transcript is leased and loaded on a blocking thread (`crates/frank-runtime/src/runtime/setup.rs#open_session`), so a large session does not hold the loop for that. The history reads behind the build, `get_state` and an attach also run on the blocking pool, from an owned snapshot of the session (`SessionReader`), and an attach adds what the session appended meanwhile to what it read (`SessionManager::extend_page`). It reads the history page again only when the history was rewritten, or when the appended entries hold a compaction, a brief amendment, or a tool result whose call is in neither the appended replies nor the last reply already read. The build then yields once. A second open of a file that is still being opened waits for the first and joins it.

A session's mirror reply builds only the entries the `rpc.mirrorMaxBytes` window keeps, not whole lists cut down afterwards. An open session that has been mirrored keeps per entry its serialized item lengths and whether its tool result or call was accepted (`crates/frank-session/src/session/store/views.rs#ViewMemo`: 20 bytes per entry in `Sizes`, plus the branch index, call-id and per-reply call-number maps, about 4-5 MB at 79,000 entries), and clears that memo when the store epoch changes. Each reply reads and parses an entry it builds once for all the views, reading adjacent lines in one read, and remembers the calls `last_call` rejected so a later call does not read their bodies again. The reply is unchanged on the wire. Measured at 79,000 entries (a 119.7 MB session, dist build): daemon CPU per plain refresh fell from 474 ms to 124 ms, and from 1721 ms to 192 ms with tree, branch and fork asked; phys_footprint after 20 plain replies was 60 to 65 MB.

A held loop shows in `daemon.log` as `loop lag ms=<n> last=<arm> cpu_ms=<n> held_ms=<n>` once a wait in the idle arm exceeds
`daemon.slowStepMs` (`crates/frank-daemon/src/slow_step.rs`). `last` names the arm or spawned task that
held the loop for the longest part of the late time. A task's polls are timed only when it is started
through `slow_step::spawn_named`; polls shorter than `daemon.slowStepMs` divided by 64 are not recorded.
`last=none` when no recorded span overlaps the late time, as when the process was stopped or many short
polls ran; `last=unknown` when a span overwritten in the ring could have been longer. A new daemon task
starts through `slow_step::spawn_named` so its polls are timed and it can be named. The log also shows
`stall sample <path> (<reason>)` when `daemon.stallDeadlineSecs` is
above 0, the runtime misses a heartbeat for that long and the sampler writes its sample
(`crates/frank-daemon/src/stall_sample.rs`). On Linux a daemon with more threads than
`daemon.stallSampleMaxThreads` takes no sample. The Linux watchdog sends the daemon `SIGCONT` when gdb ends,
however it ends, so a `SIGSTOP` a user sends during a sample is undone.

`held_ms` is how much of the late time that arm or task poll covered. Close to `ms`, it held the loop. Small,
something that is not recorded did: short polls, an untimed task or a stopped process. With `last=none` it
is 0. With `last=unknown` it is the longest span still in the ring, and an overwritten one may have been longer.
`last=serve_connection` ends with `op=<name>`, the request's wire name (`op=status`, `op=attach`), when that
poll was serving one; a poll that served several requests names the last. Without `op` the connection was
between requests. Lines from an older daemon have no `held_ms` or `op`.

`cpu_ms` is the CPU time the daemon's thread used in the same late time as `ms`. Near `ms` means the thread
was computing. Well below `ms` means it was blocked or waiting for a CPU, and the line does not say which of
the two. When the late time starts inside a recorded poll or arm, that span's CPU time is split in proportion
to the wall time on each side, so the value is an estimate for that span. When it starts outside one, the CPU
time since the last reading counts, up to the late time. The slow step line,
`slow step arm=<name> ms=<n> lanes=<n> cpu_ms=<n>`, carries the same field for the arm's own span, and an arm
that awaits includes the task polls that ran during it. Lines from an older daemon have no `cpu_ms`.

A transcript append no longer walks every settled entry of its session: its span snapshot is taken only before the session's first write, and the entry sink's hand-over searches back from the last entry it handed over, not from the first.

On macOS the daemon raises only its loop thread to the user-initiated class (priority 37) before the runtime
starts, so the loop wins a core over nice-0 busy processes. Child processes and other daemon threads stay at
31, and Linux is unchanged. A refused call logs one line and startup continues.

The idle tick starts the inbox expiry (`inbox::tick`, `crates/frank-daemon/src/inbox.rs`) and does not wait for
it, so a slow inbox write does not hold the loop. The expiry still defaults each due item and delivers it; a tick
starts no new expiry while the last is unfinished, so at most one runs, and a failed expiry is retried on a later
tick. A stop, a handover and a reload wait for a running expiry and its delivery, up to `daemon.drainSecs`, before
they refuse new turns, and a draining daemon starts no new expiry, so its due items stay open for the next daemon.
A second stop signal, a kill, or a write longer than `daemon.drainSecs` can still lose a delivery.

### Status reads the held generation

`frank daemon status` answers `approvalMode` and `anthropicAccounts` from the held generation without walking the loader inputs or reloading on the event loop; freshness rides the seat-refresh tick (`daemon.seatRefreshMs`, default 1000). The resolver's input-stamp check is cached for `daemon.generationStampTtlMs` (default 2000 ms; 0 walks every read on the spawn, seat and settle paths), so concurrent reads on those paths share one walk — status never walks. The resolver and the panel's settings check share the process's one stamp cache, keyed by the set of loader inputs, so each set is walked once per window. The two sets differ only when a reload changes an input the settings name (a root, or the gate's deny file), because the panel's check keeps the daemon's start setup. An edit of the daemon's own settings is applied to its process-wide values (the OAuth, login, ship, usage and credential limits) by the seat-refresh tick, right after the tick takes its stamp, as well as by the panel publish, so it applies with or without a panel open. An edit reaches spawn resolution, the panel's settings check and the seat-refresh tick's reload after at most that window (all three read the same cache), and the background refresh still reloads off-loop. The chat's side panel uses the same setting for its own check, and runs the walk on a blocking thread rather than its own loop, so a publish never waits on it; a walk that finds an edit redraws even an idle chat, and a settings or rule edit reaches the panel up to that window later, at the next rebuild after it. A changed working directory or trust override reloads at once, and 0 walks on every rebuild. A `task` spawn reuses the seats and task settings of its last check until an input file moves; it walks those files on every spawn, with no TTL. `frank daemon status --json` answers `refill` (boolean), the pool switch as the daemon's last refill pass read it; a daemon whose lanes run in another daemon (`daemon.lanesDir`, [Two daemons: root and lanes](#two-daemons-root-and-lanes)) runs no refill pass and omits it.

The status reply's missing tools (`missingTools`) are the last list the daemon probed: a list a minute old, or probed for another `update.binDir`, is still answered at once, and the call that finds it stale starts one refresh on a separate thread off the loop (at most one at a time) for a later status to read. The first probe starts on its own thread during start-up and the daemon does not wait for it. A status reply before that probe ends answers `["tools not probed yet"]`. That entry is not a program name: it means the daemon is still checking its tools. `frank doctor`, `frank host status` and a refused writer spawn say it is still checking and to try again, without naming `frank daemon install-service` or PATH. A placing daemon still refuses a writer spawn on that machine until the probe ends (normally well under a second after start; as long as `python3` takes to answer), sets no cooldown for it, and automatic placement moves to the next machine.

The status reply's forecast rows and the child budget check read per-lane subtree spend totals the daemon keeps as lanes are admitted and spend, so their cost does not grow with the lane archive.

The lane registry (`crates/frank-daemon/src/orch/registry.rs`) keeps an index from each parent id to its child ids in admission order, updated as lanes enter and leave the roster. It holds about 40 to 70 bytes for each lane that has a parent, plus about 80 bytes for each parent (an estimate from the string and vector sizes, not measured). Looking up a lane's children or walking its descendants costs that lane's own subtree, not the whole roster. Archived rows whose archive write failed are not indexed and are read in addition until a later write lands them.

A single lane's row (the reply to a spawn and to other one-lane operations) is built from that lane, its own and its parent's successor, and the lanes under it that its open `task` wait reaches, not from the whole roster; a lane that is not running also reads the `calls` of every lane under it. The daemon keeps the successor map when a new lane revives none and has no session file, and when a lane that revives none records its first session file and no other lane holds that file, so an ordinary spawn does not rebuild it; other changes (a settle, a revive, a removal) still do.

The day's spend (the daily ceilings, the refill caps and `spend`'s daily cap) is read from a running total in the metrics index, not summed from the day's `call` rows. The table `day_spend` holds tokens, priced calls and cost per 15-minute UTC slot and account, and three triggers on `call` (`day_spend_ai`, `day_spend_ad`, `day_spend_au`) keep it on every insert, update and delete, whichever binary writes. When a trigger is missing (a new or rebuilt index, or one an older build wrote), the first spend read creates the table and triggers and fills them from the last two days of calls in one write transaction; older slots are never read and may be incomplete (`crates/frank-archive/src/metrics/plan_value.rs#ensure_day_spend`). The refresh also reads the `call` rows stamped after now, normally none, to leave them out of the metered cost.

### What `daemon ps` reads

`frank daemon ps`, and every other `Sessions` request, answers on the serve loop from memory, apart from the lease file it reads for each unloaded session's `build` ([below](#the-build-each-session-runs-on)), which it reads on its own named thread, `frank-sessions-build`, spawned for that request. It reads each session's entry and, for its `children` count, each roster lane's parent, session and state: the running or unknown lanes whose parent is the session, or with no parent whose session it is. The side panel's `sessions` rows count by parent only, and add the chat's running `task` subagents. A `Sessions` request takes no turn on the blocking pool; its lease reads run on that thread and the rows come back through a oneshot, so a pool that lanes fill as they start or end does not delay it, and a thread that cannot start or a reader that stops answers with an error, never with builds missing, and it builds no lane row. It therefore samples no process loads and records no process peaks, starts no `[machines]` roster poll and applies no settings edit. `frank lane list` and the side panel sample loads, record peaks and start due roster polls, and the seat-refresh tick applies settings edits.

### What `frank lane list` reads

A full `frank lane list` (`Op::Lanes` with no lane id) reads its disk inputs on one thread of its own, `frank-lanes-read`, spawned for that request (`LaneRuntime::list_rows` in `crates/frank-daemon/src/lanes/runtime/rows.rs`): a pending process settings edit (`ProcessSettings::apply_edits`), the build-slot holds and queue tickets, the running lanes' process loads, and the ledgers that name delivered lanes. The rows are then built on the serve loop from memory and the settled ones marked `delivered`. Reading each of the four on its own thread put four hand-offs on the one runtime thread between the request and its answer, and while a burst of lanes ends that thread serves a thousand settle tasks before it returns to the request. A single-lane `frank lane list` and the `lane follow` reply still read through `rows` (`frank-lanes-slots`, `frank-lanes-loads`) after the process settings check's `frank-settings-edit` thread.

### Profile, playbooks and prompt texts at a lane start

The setup a generation holds keeps the selected profile, the playbook list and the prompt texts, so later lane starts that use that setup read none of them again. Each use takes a `stat` of every file and folder the product was read from (`profiles/`, `base/instructions/`, the playbook folders and `texts/`), and the product is read again when one moved: its mtime, ctime, size or inode. An edit, an added, removed or renamed file, a replacement within the same second and a changed `activeProfile` therefore show at the next lane start, as before. A lane whose directory has no held setup reads them once for itself.

## Panel token reads from the metrics index

The side panel's token usage (`panel.usageTokens`) reads the metrics index, the database the call writer fills, through a read-only connection (`crates/frank-archive/src/index.rs#Location::open_read_only`). That read takes no write lock and creates, migrates and writes nothing. It keeps that one connection between reads and reopens when the file's device and inode move, so a file replaced in place (`frank usage --rebuild`, a restore) is read anew rather than through the connection still holding the old one. The rollup generation is kept current by the write path, one call per recorded call (`crates/frank-archive/src/metrics/ingest.rs#record_call`), not by the reader. So `metrics.busyTimeoutMs` does not decide whether the panel's read succeeds: that read sets its own busy timeout, and it reports no tokens while the file does not exist. A path it cannot read is an error in `daemon.log`, not an empty panel.

## Relayed calls in the metrics index

A call a peer machine makes through this machine's relay server is written to this machine's metrics index as a `call` row, under the peer's conversation key digest and lane, with `machine` set to the peer's name as the relay listener knows it (`crates/frank-runtime/src/relay.rs#RelayServer::record_calls`). A call this machine makes itself keeps `machine` NULL. Each relayed call takes its own entry id, starting `relay-`. The relay request names no role, so `role` stays NULL on these rows. Nothing is written when `metrics.enabled` is off.

A call of a lane this machine placed on the peer is also in that lane's mirrored journal here, and the index counts it once (`crates/frank-archive/src/metrics/copies.rs#write_call`). The two rows are paired on provider, requested model, attempt, request start, done time and the input, output, cache read and cache write token counts, one to one, so two calls that ran in the same milliseconds stay two. The journal's row is the one kept, since it holds the seat and turn, and it takes the relayed row's `machine` and `lane`; this holds whichever of the two arrives first. The lane is the relayed row's because that is the id this machine lists for the placed lane and keeps its `lane_runs` row under, while the mirrored journal header names the peer's own id (`crates/frank-runtime/src/relay.rs#RelayServer::holder_lane`). Ingesting the journal again keeps it. A relayed call no lane made leaves the journal's lane. A relayed call with no journal row here counts as it is. Rows an older build wrote twice are merged by `ensure_wide_index` on the writer thread (`copies.rs#merge_relayed`). Each pass reads only the rows written since the last one ended, so rows an older build writes during a rollout are merged by a later pass. It finds pairs with no write lock held, merges 100 per transaction, sleeps after each for as long as it held the lock, and keeps its place in the `relay_merge` table; the `relay_merge_reuse` trigger moves that place back when the newest row is deleted, since its rowid is used again.

The `call_account` index on `call` is `(account, ts_ms, cost_nano)`; the plan-limit window sums read it (`crates/frank-archive/src/metrics/plan_value.rs#plan_values`). A new index file has it at once from the schema. An existing file on the narrow `(account)` index is upgraded by `ensure_wide_index` on the writer thread (`crates/frank-archive/src/metrics/schema.rs#ensure_wide_index`), queued once per database per process by `record_catch_up` (`crates/frank-archive/src/index.rs#record_catch_up`, reached from the daemon's `sessionSearch.archiveSecs` pass and any other run of the session archive). `ensure_wide_index` scans `call` once with a read that takes no write lock, then drops and recreates `call_account` in one transaction that rechecks the index first, so no reader sees the table without an account index. On 3.6M rows / 8.4 GB, building the index cold held the write lock 28-41 s, past the writer's 35 s busy timeout; after the read the transaction held it 3.0-5.1 s. The index grew from 65 MB to 99 MB. The forecast now carries each window's plan value on its row (`crates/frank-archive/src/metrics/forecast.rs#Forecast`), so the panel's plan-limit read prices the windows once per refresh (`crates/frank-chat/src/app/sidebar_feed/usage.rs#read_plan_limits`) instead of calling `plan_values` again.

## Two daemons: root and lanes

The root chat runs on the daemon at `daemon.dir`: its session, its chat and its inbox; schedules fire on the lane daemon.
The lanes run on the daemon at `daemon.lanesDir` when that is set, else on `daemon.dir` as before.
`frank lane ...` and the chat's `task` tool both resolve their socket from `daemon.lanesDir`, so the
root's lane tools follow it, while the root's own session stays on `daemon.dir`.

- Leave `daemon.lanesDir` empty and both roles share one daemon, as before.
- Set it to a second daemon's directory to split them. The second daemon needs its own
  `daemon.dir` in its own agent directory.
- The machine guard refuses a second non-scratch daemon while the first holds it. The second
  agent directory must set `daemon.machineGuard = false`. A scratch agent directory under the temp
  directory or `/tmp` never takes the guard and needs no setting.
- A scratch daemon (agent directory under the temp directory or `/tmp`) exits once it has been idle for
  `daemon.scratchIdleExitSecs` (20 by default), even when `daemon.idleExitSecs` is 0. A held test
  that must outlive its idle time sets `daemon.scratchIdleExitSecs = 0` in its own settings.
- The same cap applies to a lane-scoped daemon, whose `--dir` sits under a `lanes/<lane…>/` directory
  (`frank_settings::daemon::is_lane_scoped`, read by `idle_exit_secs` in `frank-daemon-control`): it
  exists for that lane's own test and has no owner once the lane settles. Such a daemon also starts no
  peer forwards, because an open forward keeps `idle_for` non-zero and the daemon could then never exit
  on idle.
- A scratch or lane-scoped daemon also exits when its `--dir` is removed or replaced, whatever the idle
  keys say. The check runs on the idle tick, so at most one quiet period (`daemon.heartbeatSecs`, or
  `daemon.idleTickMs` when that is longer) later when the daemon is quiet.

With `daemon.lanesDir` set, the daemon at `daemon.dir` is the root daemon and runs none of the lane-scaled
work: no pool top-up or refill tick, no refill feed, no schedules, no lane resume or remote reattach, no
scratch sweep and no peer forwards (`DaemonSettings::lanes_elsewhere` in `crates/frank-daemon/src/lib.rs`).
The lane daemon runs them. The archive, spill and backup loops stay on the root daemon: they cover its own
sessions. To split them, give the second daemon its own agent directory as above, set
`daemon.lanesDir` to its daemon directory, and start both daemons.

The daemon that owns the peer forwards checks `[machines]` on every `daemon.seatRefreshMs` tick, against the
generation its seat resolver holds, so the forwards follow an edit live with no reload needed. A removed row
stops its forward. A changed row (its `ssh`, `socket` or `relaySocket`) stops its forwards first and starts new
ones only after every stop finishes, so no two ssh processes race the same `<daemon.dir>/peers/<name>.sock`. A
new row starts its forwards, and an unchanged row keeps its running ones. The seat resolver's input-stamp cache
(`daemon.generationStampTtlMs`) can delay the tick's view of an edit by up to that window. The panel's settings
check reads the same cache, so for one set of loader inputs both walk them once per window; the two sets differ only
when a reload changes an input the settings name.

The daemon reconciles its relay listeners on the same `daemon.seatRefreshMs` tick, from the same settings
generation as the forwards. A row that gains a non-empty `relaySocket` gets `<daemon.dir>/relay/<name>.sock`.
A row that is removed, or loses the key, stops accepting and its socket file is removed. An unchanged row keeps
its listener and connections. Calls already being served when a row goes away are left to finish: the daemon
does not cut them, because each is a model request already under way. Where this daemon owns the row's `-R`
forward, though, stopping that forward ends the transport those replies travel over. A connection still waiting
for a `relay.maxInFlight` slot is closed. A bind that fails is retried on later ticks, and is logged only when
the error changes. The listener also runs in daemons whose forwards are off (lane-scoped, or lanes elsewhere).
A daemon that starts with no such row can gain one.

The relay server reads the global settings layer from the daemon's held generation at the start of each call,
for the request line's `relay.requestLimit` and `httpIdleTimeoutMs` (and an immediate refusal's write
deadline), and again after it gets its `relay.maxInFlight` slot, for the route, stream options, metrics and
reply deadlines. A settings or `accounts.toml` change applies to the next relayed call within one
`daemon.seatRefreshMs` tick, and a change made while a call waits for a slot applies to that call. A new
generation drops the kept routes; a reply already streaming is not cut. What each account has spent against its
`usageLimitTokens` is kept per machine and model, by account label, and the next route counts on from it, so an
edit does not give an account its limit again. It is forgotten when the daemon restarts, or when no call has used
that machine and model for `relay.routeIdleSecs`. Cooldowns are held by the daemon process, not the route, and a
new generation leaves them.
A login file added or changed under `authDir` does not by itself make a new generation. `relay.maxInFlight` is
read when a listener binds: an existing listener keeps its slots, and a row added later takes the value from
the generation that adds it.

The relay server puts `httpIdleTimeoutMs` on the peer in two places. The whole request line must arrive within
it, counted from when the daemon starts reading the connection; a peer that sends none or part of a line is
closed with no reply. Each reply line (every event, `done` and `refused`) must be written within it, counted
from the start of that write, so a long reply that keeps moving is never cut. A peer that stops reading is
closed; if the model call is still streaming it is cancelled and gives up its `relay.maxInFlight` slot.
`httpIdleTimeoutMs = 0` sets neither deadline.

The same daemon runs one reverse forward for each `[machines.<name>]` row that sets a non-empty `relaySocket`:
`ssh -N -T <options> -R <relaySocket>:<daemon.dir>/relay/<name>.sock -- <ssh>`, as a process of its own
beside that row's `-L` forward and restarted on the same backoff when it exits. It binds the machine's
`relaySocket` and carries it back to this daemon's relay listener socket
(`<daemon.dir>/relay/<name>.sock`), so a relay bind failure or restart does not drop the `-L` forward that
carries lane control. A row with `relaySocket` unset or empty starts only `-L`. A scratch daemon (agent dir or
daemon dir under the OS temp dir or `/tmp`) and a lane-scoped daemon open no reverse forward; a scratch daemon
still opens the `-L` forward. `relay.connectTimeoutMs` bounds the
peer's relay connect and its accepted line. Before each `-R` ssh starts, the supervisor runs one ssh to the same
peer with the same `-o` options and the remote shell command `if test -S '<relaySocket>'; then rm -f '<relaySocket>'; fi`,
bounded by `ForwardPolicy.up_timeout` and the cancel token; a failure ends that attempt with the error (or
`Cancelled`). This clears a stale unix socket left on the peer by a killed relay ssh, which otherwise makes every
`ssh -R` fail with `remote port forwarding failed for listen path ...` because `StreamLocalBindUnlink` is a
client option and does not reach the peer sshd bind. `test -S` leaves a regular file at a mistyped `relaySocket`
path untouched. Peer `-L` forwards are unchanged (they unlink their own local socket as before).

A relay forward is reported `Up` only after its ssh is alive, this daemon's relay listener socket exists, and a
one-shot ssh on the peer (`test -S` on the reverse socket, repeated after `ForwardPolicy.up_poll`, the pause
doubling up to `backoff_initial.max(up_poll)`, until it succeeds) has seen the socket bound. If the socket is not seen within `ForwardPolicy.up_timeout`, the forward
goes down with the forward-failed error and restarts with backoff. A bind failure that ssh reports ends ssh at
once (`ExitOnForwardFailure`). Nothing probes the peer once a relay forward is `Up`. A peer forward is `Up`
when ssh has created the local socket.

The daemon that owns a forward writes one `daemon.log` line each time its link changes state:
`frank-daemon: machine <name>: <lanes|relay> forward <up|down|stopped> after <seconds>s <state before>`, where
`lanes` is the `-L` forward, `relay` the `-R` one, the state before is `starting`, `up` or `down`, and a `down`
line ends with `: <the ssh error>` on one line, with the user and password taken out of any address in it. Retries
write nothing. A forward that stays down is named again, as `forward still down after <seconds>s: <error>`, at
the first failed attempt ten minutes or more after its last line. After a drop because no hello got through, ssh
reports `Up` again even when the far daemon still answers nothing, so that `up` line is written only once the link
has lasted `(helloIntervalSecs + helloTimeoutSecs) * helloFailures` seconds plus one.

A lane daemon held with `SIGSTOP` does not stall the root: the root chat answers, `daemon ps` lists the
session, and the `task` tool and `frank lane list` return a no-answer error once the hello wait
(`lanes.callTimeoutSecs` for the tool, twice `daemon.startTimeoutMs` for the CLI) runs out. A lane's result
reaches the root session as a `Background job task has completed` notice, also after the lane daemon restarts.
When the connection of a `task` wait on a lane daemon's `lane_follow` is cut, it redials and sends `lane_follow`
again, pausing `lanes.followPollMs` between tries, for a window of twice `daemon.startTimeoutMs` per outage (any
answer, or an attempt that itself lasts the window, starts a fresh window); past the window it returns the
transport error. A daemon refusal and a lane that is no longer on the daemon are final.
### Credentials of a placed lane

A placed lane resolves its credentials on the machine that runs it. That machine reads its own agent directory's model catalog, the shipped rows with its `models.toml` overlaid on them (`crates/frank-ai/src/catalog.rs#load_merged`), then its `accounts.toml` and its logins. Before the placement's credential check, the placing daemon ships its locally held shared logins — every eligible stored login, not filtered to the lane or its models — to every `[machines]` row without a `relaySocket` (see the shipment paragraph below), and sends the model ids the lane walks. A row that sets `relaySocket` gets the key holder's model rows instead, written to `<agent_dir>/relay.toml` on the peer with no credential, no accounts and no headers, and the peer's relayed calls go to the key holder's relay socket. It does not send key files; an API-key credential must already resolve on the machine that runs the lane.

Shared logins are files at `<agent_dir>/oauth/<provider>-<label>.json`, and every shipment goes to the `[machines]` rows without a `relaySocket` that the settings load gives the process (`login_ship::configure`, `frank-runtime` setup), never to a single placement target. Three paths send them outward. A refresh that rotates a login sends `Op::PutLogin` to every row (`refresh::ship_login`, called from `refresh.rs` after `refresh_locked`). The placement preflight `place` (called by `place_and_start`, `crates/frank-daemon/src/lanes/runtime/spawn.rs#place_and_start`) runs `login_ship::ship_stored` before the placement's credential check and `SpawnLane`, so every eligible stored, non-received login goes to every row, not only the placed peer. A received login that is expired or was marked by a 401 first sends `Op::ShipLogins` to every row (`refresh::pull_owners`); each peer answers by running `ship_stored` itself, which sends its own logins as `Op::PutLogin` to its own rows. The receiving daemon handles `Op::PutLogin` with `login_ship::receive`, which writes the file marked received and never refreshes it; a received login does not ship onward.

### Relayed rows and the peer's own row

A machine whose `[machines]` row has a `relaySocket` receives the key holder's model rows over `Op::PutRelayRows`, written to `<agent_dir>/relay.toml` (`frank_settings::relay::write_relay_file`). A row loaded from `relay.toml` carries the key holder's socket in `ModelRow.relay`, is admitted with no credential (the placement check included), and its calls stream through `frank_ai::relay::RelayProvider` to the key holder. The provider of a relayed row stays on without an account on the peer, unless `enabledProviders` or `disabledProviders` says otherwise. The placement check probes the relay socket (`frank_ai::relay::probe`). When the relay does not answer and the peer's own row for the model has no credential that resolves, the check tries the later rows of the chain, and refuses the lane, naming the relay, only when none works.

When `relay.toml` replaces a row the machine already had under the same `provider/id`, the loader (`crates/frank-ai/src/catalog.rs#load_merged`) keeps the replaced row as that relayed row's `fallback`: the peer's own row for the same model key. A route built over the relayed row (`Route::new`, `crates/frank-ai/src/accounts.rs`) puts the peer-local row second, so a failed relay connect — a retryable transport `ProviderError` — moves the route to the peer's own row once the retries are spent. A peer-local row that names an account the peer's `accounts.toml` does not define is left out of the route. A machine with no local row for the model takes its normal failure path when the key holder is unreachable, so a Mac that is asleep fails every placed lane that has no local row. The relayed row stays first, and while its cooling window is open the route stays on the peer-local row under the default `revert = cooldown-expiry` and `accounts.retryPrimaryEachRequest = false`, so a later turn skips the connect wait. A chain's `fallbackOn` still decides whether a transport failure moves to the next step. On a route that has a relayed step, a failure to set up a non-relayed row — no working login, so the error is not a `ProviderError` — is treated as `Refused` (`crates/frank-runtime/src/runtime/route.rs#RouteStream`): the route moves to the next step at once, when there is one and `fallbackOn` admits it; `fallbackOn = usage-limit` does not admit it. A cancelled call is not refused.

### Rejoining a root session from a shell

`frank daemon attach <session id or name>` rejoins a named root session from a plain shell. It prints the
history as readable lines (`user: text`, `assistant: text`, `tool: <name> <args>` for a tool call,
`tool: <name> done|error ...` for its result), then a `running turn <id>` line when a turn is running
(the in-flight reply text is not available from this daemon; the snapshot's `partial` field exists for
other daemons), then the live events in the same readable form (deltas and thinking suppressed)
until stdin ends. `--json` keeps the raw form: every message of any role as one `{"type":"message"}`
line, and the live events as raw JSON records. The session argument takes an id, a unique id prefix, a
title or a root label (the command in `crates/frank-cli/src/daemon_args.rs`, the follow in
`crates/frank-daemon-control/src/attach.rs`). A title shared by several held sessions is refused with
`frank: more than one session titled <title>: <id>, <id>; name it by id` (exit 1, ids sorted). These
commands refuse it: `frank daemon attach`, `frank daemon send --session`, `frank daemon steer`,
`frank daemon rpc --session`, `frank daemon close`, `frank daemon asks --session`,
`frank daemon answer --session`, `frank msg` and `frank session cmd`. `frank -p --session NAME`, with or without `--mode json`, refuses it too and sends nothing.

`frank daemon cancel` differs on purpose. Among the sessions with that title, it cancels the one that holds a turn.
When none holds a turn, it says `no turn is running`. It refuses only when more than one holds a turn, with
`frank: more than one session titled <title> holds a turn; cancel it by id`.

`frank daemon attach <NAME> --once` prints the history and the running state and exits: at once when no
turn is running, else when the running turn ends. `frank daemon attach <NAME> --once --message "..."`
also sends exactly one message to the session on the same attach connection (a steer while a turn runs,
a prompt while idle) and exits when that turn ends, without waiting for stdin. A steer is best-effort:
if the turn ends before the daemon drains it, the steer may be dropped. `--once` exits nonzero, with
the daemon's error text, when the daemon refuses the sent message or when the waited-for turn ends
with an error. It also exits nonzero, saying the daemon closed the connection before the turn ended,
when the connection closes while it is waiting for a turn's end (this does not mean the turn failed).
Without `--once` a `--message` is still sent once and the follow then runs until stdin
ends or the daemon closes.

For `frank daemon attach` and other non-interactive clients, an attach while a `!` command (or an rpc bash
run) holds the session prints the stored history and the running state at once, then the command's result
when it ends; `--once` waits for that end. The command's partial output is not printed. With `!!`
(`excludeFromContext`) the output is not in context and never reaches the attached client: attach prints the
history and `running turn <id>`, then ends with `--once`; the rpc bash reply does carry the output. If an
attach falls behind and events are dropped (a full queue, `daemon.subscriberQueueDepth`), `--once` checks
whether the turn still runs and follows it on when it does. When the daemon reports dropped events, `--once`
prints one notice on stderr however the wait ends. It says this attach fell behind and `<N>` events were
dropped, and tells the user to run `frank daemon attach <id>` again to read the history. This holds when
the turn had already ended at the re-attach, when it was still running and ended later, when the wait ends
with an error, and when the connection closes after that report. A client stopped for longer than
`daemon.writeTimeoutSecs` can have its connection closed with no report: `--once` then prints no notice,
only that the daemon closed the connection, and exits nonzero. The exit status is the ending's own. A run
that dropped nothing prints no notice.
An attach during a
compaction or a reload waits for it to finish. An attach bind (`frank daemon attach`, `frank -p --session`) on a
session whose chat a command holds (compaction) waits as long as the daemon keeps answering. Its hello waits at
most `rpc.callTimeoutSecs`. After half of that time in silence, the client sends one read-only status request.
Any reply, busy included, restarts the limit. A full limit of silence fails with `daemon call timed out`.
A SIGINT or SIGTERM ends a waiting `frank -p --session` without sending the message. An open bind
(`frank daemon send`, `frank daemon rpc`) on such a session does not wait: it is refused `session is busy`
at once. An open of a new or unloaded session is still bounded by `rpc.callTimeoutSecs` while it loads, because
the daemon reads nothing meanwhile. The chat's own attach and open are bounded only by silence, by the same
status request rule. The interactive chat is also refused `session is busy` for a command holding its chat,
so it does not wait that command out. An attach by
root label whose root's session the daemon already holds takes the same path as an attach by session id.
A `--message` sent during a `!` command is refused as busy.

Over the socket, `switch_session` naming a session the daemon already holds moves the connection to it and
replies with its id, even while the current session's turn runs. With `resolveOnly: true` the daemon only names
that session, and the connection stays where it is until the sender's attach succeeds. The interactive chat's
`/resume` sends it, so a refused attach leaves the chat on the old session. A `switch_session` whose name is
a title shared by more than one held session is refused with
`more than one session titled <title>: <id>, <id>; name it by id`, and the connection stays where it is.

Mid-reply, a typed `/resume` and the alt+0 picker take one path: the picker opens beside the reply and the pick
waits in the chat. Picking a held session leaves the running turn alone and attaches it; picking a session nobody
holds while a turn runs is refused as busy.
After an Attach to a different session, everything belonging to the old session is dropped,
including every such broadcast queued and unread before the `Attached` reply. The build refresh
and look change notices belong to no session, so they survive the switch. The daemon carries
them from the old subscription to the new one and sends them after the `Attached` reply. The
client keeps them through the drop, on a resync too.

Every client attached to a session follows it through `/new` (rpc `new_session`) and through a switch to a
session nobody holds: its later requests and events are the new session's. A switch to a session the
daemon already holds moves only the client that asked; the others stay where they were.

A background job or task child belongs to the session that started it. `/new`, `/resume`, `/fork` and idle `/clone` leave a running one
running, and its settled result is delivered only to that session: the chat it is delivered to is the one whose session
that is, never the session the chat moved to. A result that settles while its session is not current stays undelivered
and keeps the chat loaded until that session is opened again. An idle chat reads its transcript for delivered results only for a child it could take up again: one with no running or finished-unclaimed row, whose lane is still known. An old result the transcript already holds is remembered for that run while the daemon runs, so later idle ticks do not read the transcript for it again.

A switch does not move a job out of its session's journal file. The old session's file keeps the jobs the registry held at the switch and its ask answers; the new session's file holds the same jobs. A restart discards a session's journal only when that session is not resumed and no kept journal names it as a job's owner. A job a kept journal holds keeps running even when another journal that names it is discarded.

`frank sessions show ID --steps` prints one block per step of the session's full transcript. Use it to read
what the attach view leaves out.

Lane results reach the root session as a notice that starts `Background job <id> has completed`, written by
`crates/frank-tools-lanes/src/tools/task/card.rs`; several settled jobs produce one notice that counts them.

### Scheduled tools and their working directory

A scheduled tool runs with the schedule's own cwd; the daemon reads it and the task text from its
`schedules.json`. Schedules are registered with `frank schedule add` / `remove` / `sync`
(`crates/frank-daemon/src/schedule.rs`).

A save of `schedules.json` re-reads the file and merges it with the daemon's rows: user-owned fields (`spec`, `spawn` and `command`) come from disk, so an edit made while the daemon runs is kept, and runtime fields (`next_due_ms`, `last_fired_ms`, `last_lane`, `last_error`, `last_result`, `consecutive_failures`, `clamped_from_ms`) come from memory. A file the daemon cannot parse is never overwritten; the schedule change fails with the parse error instead.

`frank schedule list` shows how many fires in a row failed: `failures N` in the text line (between the last lane and the last error) and `consecutiveFailures` in `--json`. The row keeps it as `consecutive_failures`. A start that fails adds 1 and a good fire sets it back to 0. A fire put off does not count: one held (its last lane still runs, the machine has no free slot, or admission would refuse it) or one admission refuses at the start, which is retried after `daemon.scheduleMinIntervalSecs`. A fire the daemon could not record in `schedules.json` never starts, so it does not count either. A file written before the field existed reads as 0. The count raises no alert and disables nothing.

A schedule row has a `spawn` (a lane, from its TOML `task`), a `command`, or both; a row with neither is refused. In `schedules.json` a command is `command: { argv, cwd, timeoutMs, okExit }`, and its last run is the runtime field `lastResult: { exitCode, timedOut, output, atMs }`. `exitCode` is absent when a signal or the time limit ended the run; `output` is the last 65536 bytes of its stdout and then its stderr. On a timeout, `output` keeps what the process wrote before the kill (whatever is still readable within a short bounded wait), followed by `killed: no exit within N s`, where N is the time limit in seconds.

A command row runs `argv` directly, with no shell, in `cwd`, and starts no lane for the run. The run is on a thread of its own, so the tick never waits on it, and the process group is killed when `timeoutMs` passes. A row never runs twice at once: a fire that comes while its run is going, or while the lane its failure agent started still runs, is skipped and the row waits for its next due time. `next_due_ms` is saved before the run starts, so a daemon stopped mid-run does not run the row again at the next start. A program that cannot start fails with exit code 127 and its error as the output.

A command row does not run while the daemon is stopping or paused (`frank daemon pause`). Its fire is held like a lane fire: the row stays due and no failure is counted. Its failure agent is not started either, and `last_error` says so. When the daemon stops or reloads while a command runs, it kills that command's process group.

A run succeeds when its exit code is 0 or one of the row's `okExit` codes (`ok_exit` in a schedules file: a list of exit codes beside 0 that count as success, default empty). A run fails when its exit code is any other non-zero value, when a signal ends it, when the time limit kills it, or when a line of its output contains the word `FAILED` (a whitespace-separated `FAILED` or `FAILED:...` token, so a size-prefixed `FAILED to remove` line counts), even with exit code 0. A failed run sets `last_error` (`command exited <code>: <last line>`, `command timed out: <last line>`, `command killed by a signal: <last line>` or `command printed a FAILED line: <last line>`) and adds 1 to `consecutive_failures`; its result is kept as `last_result`. A run that succeeds sets the count back to 0 and clears `last_error`. The failure fields belong to the command run: when the failure agent's lane settles later, the daemon leaves the row's `last_error` and `consecutive_failures` unchanged, and the next command run sets them. When the row also has a `spawn`, the daemon starts that agent once with the command's output appended to its task; when the row has none, it only shows as failed. If that agent is held, `last_error` gives the reason and the next failed run tries again; if it cannot start, `last_error` says so.

`frank schedule list` appends `command exit <code>: <last output line>` to a row's text line once it has a `lastResult`. The code is `timeout` or `signal` when the run has no exit code.

The lane retro (`lanes.retroScript`) runs when a lane settles: a relative path resolves against the update worktree (`update.worktreeDir`, kept at the installed build commit by `frank update`) when the file exists there, else against the daemon's `--cwd`; an absolute path is unchanged. The daemon collects the lanes that settle over about a minute and runs the script once for all of them; a lane that settles while a run is in flight joins the next batch, and a lane still waiting is kept in a `retro-pending-<16 hex>.txt` sidecar beside `lanes.tsv`, so a restart finishes it.

A schedule is changed with `frank schedule add`, `frank schedule remove` or `frank schedule sync`, never by editing `schedules.json` under a running daemon.

### Registering the declared schedules

`frank schedule sync <file> [--apply [--replace]] [--only <id>]...` compares the schedules a TOML file declares with the
live ones. Write the file yourself. A minimal `schedules.toml` in the directory you run from, with one command row (`cwd` must be absolute):

```toml
[defaults]
cwd = "/absolute/path/to/your/project"

[[schedules]]
name = "hello"
every = 3600
command = ["echo", "hello"]
```

Then run the three commands on that file:

```
frank schedule sync schedules.toml                       # report only
frank schedule sync schedules.toml --apply               # add every missing schedule
frank schedule sync schedules.toml --apply --only hello  # add one
```

It prints one line per declared row, then the live schedules the file does not name, then the counts:

| Line | Meaning | `--apply` | `--apply --replace` |
|---|---|---|---|
| `<id>  off: <reason>` (`<id>  off, but registered: <reason>` when it is live) | the row has `off = "<reason>"`; it is not counted as missing or different, also with `--only` | nothing | nothing |
| `<id>  registered` | live, and the same as the row | nothing | nothing |
| `<id>  missing` | not live | adds it | adds it |
| `<id>  different: <fields>` | live, and these fields differ from the row (`cadence` is `every` or `cron`; the command fields are `command`, `command.cwd`, `command.timeout` and `command.ok_exit`, and `task` names the failure agent's text) | nothing | swaps it for the row |
| `<id>  <state>, but its row cannot be registered: <why>` | the row lacks a field; the exit code is 1 | nothing | nothing |
| `live but not in the file, never removed: <ids>` | live schedules with no row | nothing | nothing |

Without `--apply` it changes nothing. It never removes a live schedule the file does not name; `frank schedule remove`
does that. `--replace` compares every field of the live row, so one set by hand that the file does not declare, such as
a model, shows as different and is dropped by the swap. A swapped schedule starts a new interval, and it forgets its last
lane, so do not swap one whose lane is still running. If the daemon refuses the new row, the old one is put back. The
command stops at the first change the daemon refuses, and a second run does what is left. A missing or different row
leaves the exit code at 0. A file that cannot be read, holds one name twice or lacks an `--only` id exits 2.

Each `[[schedules]]` table gives `name` (the schedule id), `every` in seconds or `cron` (`cron` wins when both are there),
`task` (the failure agent's instruction for a command row), or `command` (or both), and when needed `budget` (a list of `KEY=N`, as `--budget` takes them) and `label` (the name when absent). `role`
and an absolute `cwd` come from the table, else from the file's `[defaults]`. `command` is the program and its arguments, run directly from `cwd`, and `timeout` is its time limit in seconds (default 300). `ok_exit` is a list of exit codes beside 0 that count as success (default empty). Other keys are ignored. A task lane is
read-only, as with `frank schedule add` without `--write`.

## Pausing lane work

`frank daemon pause` writes the pause marker (`PAUSED` in the daemon directory) and drains: no new lane
starts, no schedule launch, no continuation of a held lane, and every running lane finishes on its own.
The reply names the lanes it leaves running, and `frank daemon status` and `frank status` print
`paused (draining N lanes)` while the marker exists. `frank daemon pause --cancel` also cancels each running lane
through `frank lane cancel`, one call per lane. `frank daemon resume` removes the marker and
starts nothing. Chats are untouched by either form. `frank config set lanes.refill false` stops the pool's new launches within one `lanes.refillTickSecs` while other lanes keep being admitted, unlike a pause; with `lanes.refillTickSecs = 0` the change counts at the next lane settle.

## Lane limit marker

The marker `LANE_LIMIT` in the daemon directory (`<agent dir>/daemon/LANE_LIMIT` by default) caps child lanes while the daemon stalls under load. It holds one
line, `<N> <episode-id>`, such as `60 ep-20261225-0312`. The daemon only reads
the marker: write it yourself or from your own watcher, and remove it to lift the limit. The stall guard steps are not part of this copy.

While the marker exists, the daemon refuses only a new child lane (a lane with a parent), and only once N child
lanes (running lanes with a parent) already run. These are exempt:

- root lanes
- schedule lanes, which carry no parent
- resumes
- revives

Nothing that is running is cancelled, so the count falls as lanes settle. An unreadable or malformed marker sets no
limit and is logged with one line. With no marker there is no limit.

## Placement

A spawn that names no machine can be placed on a peer when `remote.autoPlace` is on. The crate `frank-loadbalance` (`crates/frank-loadbalance`) is the one owner of the balance verb table in `crates/frank-loadbalance/src/verbs.rs`, which is the verb list `frank balance` prints; the ranking lives in `crates/frank-loadbalance/src/rank.rs` (`frank_loadbalance::rank::rank_lanes`). Machines that answered their last poll come first, ranked by priority, then by capacity, then by cpu. The priority is the machine's `[machines.<name>]` row. The capacity is one number per machine:

    capacity = lanes_running + busy_slots + mem

- `lanes_running` is the number of lanes the machine runs. It is absent until a daemon connection reports it, and counts as 0 then.
- `busy_slots` is the live build claims whose build runs on the machine (`HostInfo.gate_slots_used`); a claim routed to another machine or a dead claim is not counted.
- `mem` is the share of RAM in use, from 0 to 1.

A machine whose RAM share is unknown has no capacity and ranks after every known one. A machine that has not answered yet follows the answered ones in configuration order. A machine cooling down after a refusal (or a poll with no answer) drains: it is listed last and is not tried until its cooldown ends, `remote.refusalCooldownSecs` (`Refusals::state`). This machine goes first when it is held by no `remote.localMax` or `remote.placeLoadFactor` limit and its `remote.localPriority` is at or below the first peer's priority, and last otherwise. The cpu and memory figures on a machine row come from one ssh probe per poll, the script `frank balance probe` runs on Darwin and Linux. The build slot calls that verb (`balance_probe`) in place of its own ssh probe.

The placement ranking can be printed without placing a lane: `frank balance place --dry-run --class lane --json` reads `[machines]` and the `remote.*` settings, probes each machine, and prints `{"class":"lane","ranked":[{"machine":...,"why":...}]}`. It does not dial the daemon, so lane counts are left unset and each `why` says `lanes not read`.

A child lane takes its parent's machine by default. A child of a lane on a peer follows it there, and a lane sharing its parent's checkout stays with it. At or over the load ceiling, a child with a local parent and a separate checkout or a read-only lane can go to a configured peer. An unpushed review head (or `HEAD` for a read-only lane with no review head) still keeps the lane here, unless that `HEAD` equals the placed base: a recognized lane worktree's `HEAD` is that base, so its read-only lane with no review head moves.

The same brief-path rules apply to read-only and write lanes. The sender replaces paths of the lane's target repository tracked in the start commit with their repository-root-relative paths (`.` for the root), which the peer resolves in the lane's worktree at the selected commit; paths of another repository stay local. Local-only paths, including gitignored files, keep the lane here.

`placed=<machine or local> why=<reason>` explains the choice. A local path that kept the lane here appears in the reason. For a ranked peer the reason quotes its capacity to two decimals, for example `capacity 3.42`. A machine that is not measured reads `capacity unknown`. The `autoPlace` default is set in `crates/frank-settings/src/remote.rs` and is not changed by this section.

## Model relay

A machine named by a `[machines.<name>]` row with a non-empty `relaySocket` is a relay peer: the key holder serves its model rows over the relay socket, so a lane placed there needs no credential on that machine. `/attach MACHINE` sends the same rows before moving a [root chat](proxy.md#a-moved-chats-calls) to that peer, and its calls use the same relay socket. At placement the placing daemon ships its model rows to the machine the placement targets when its `[machines]` row sets `relaySocket`, and they carry no credential. It ships only the rows it can serve: the row's provider is on and the key holder has the account or login for it. The credential check reads no credential for a relayed row whose relay socket answers. When a relay probe fails, the check tries the later rows of the chain and refuses the lane, naming the relay, only when none works.

The key holder sends its rows over `Op::PutRelayRows`, and the peer writes them atomically to `<agent_dir>/relay.toml` (`frank_settings::relay::write_relay_file`). The file holds rows only: `[[model]]` rows, each a `models.toml` row plus `relaySocket`, the peer-side path of the relay socket. No row carries a secret, and `headers` is never sent. A row loaded from `relay.toml` is admitted with no credential and its calls stream through the relay to the key holder. On a provider error the key holder's relay server advances its route: the failing account cools and, while no event has yet been sent to the peer, the call is resent on the next account of the same row inside the same relayed call; when no untried account remains, or an event was already sent, the peer gets the `refused` reply. Shipment fails when the peer does not name `put_relay_rows`, and it refuses a held (carried) model the key holder cannot serve over the relay.

The key holder keeps one route (the usage ledger and `usageLimitTokens` caps) per machine and model, shared by every conversation that uses the model on that machine, while the account a conversation starts on is chosen per conversation and model. The peer remembers in memory the account named by the last call of the conversation's last reply that did not end in an error or abort, and sends it on the next request for that conversation and model in the optional request field `account`. When a resumed chat seeds this hint from its last call, it does so only if that call used the same provider and model as the row the chat resumes on. The holder starts its pick on that account when it is on the step and not disabled, and otherwise starts as an unpinned route does. With no `account` field and a non-empty `session`, it instead starts the pick on one of the step's enabled accounts chosen by a stable hash of `session` (the conversation's digest) modulo their count; with neither, the pick starts as an unpinned route does. Without `usageLimitTokens` on the step the pick keeps the start account while it is available and moves off it only as it would for any account (limit, cap or refusal); when any account on the step sets `usageLimitTokens`, the pick takes the available account with the most headroom instead, so the start wins only ties. The peer keeps no label on disk, so after the peer itself restarts it sends none and the hash decides. An older peer sends no `account` field, and an older holder ignores it. Because calls share one route, a failure is charged to and advances from the account that failed, not whichever account another call left the route on.

The request's `options` carry the optional field `cacheRetention`, the prompt-cache lifetime the peer's call asks for: its lane seat's, else the peer's own `cacheRetention` setting. The key holder uses it when it is present and its own `cacheRetention` setting when it is not. A key holder older than the field ignores it.

Across a key-holder exec reload to a target with relay handover support, an unchanged relay endpoint's live reverse forward and local relay listener carry over as described under [Reload and restart](#reload-and-restart): the peer's `relaySocket` and the key holder's `<daemon.dir>/relay/<name>.sock` keep their socket inodes, and once the new image is serving, fresh calls on the peer use the new image's relay server without a replacement `ssh -R` having rebound the peer socket. The carried listener and lease have one owner in the new image, so later edits to or removal of the machine row, loss of `relaySocket`, and daemon shutdown still stop the relay and close its listener and forward. Removing or changing the row also removes the local listener socket file; a socket file left stale by a process exit is replaced on the next bind. Reloading onto an older target without relay handover restarts the relay forwards and listeners instead.

Carrying the endpoint does not carry a model call that is already in flight across the exec, and it does not rule out a relay cut. When the relay is unreachable, the chat says “The machine holding your accounts is out of reach; the chat will carry on when the link is back.” This counts as a relay cut (`FailureCode::RELAY_UNREACHABLE`, `HARNESS-RELAY`). If the relay socket closes or a read fails before the reply's `done`, as when a reload cuts an in-flight call or restarts the relay on an older target, the agent loop sends the call again to the same model, with the usual retry backoff, within `retry.maxRetries` and `retry.maxEpisodeRetries`. It is resent even after thinking or partial text, as long as no tool call in the cut reply completed, and the new reply replaces the cut one. A cut reply with a completed tool call, a refusal, a 4xx or a timeout takes the path it took before, and once the retries are spent the cut behaves as before. Once the retries are spent on an unreachable relay, a root chat on a relayed row waits for its own relay probe (every `retry.outageProbeMs`, up to `retry.outageWaitSecs`) and goes on when the relay answers, while lanes wait on the provider outage probe.

## Chat placement: inside or outside the daemon

`chat.placement` (`daemon` by default) chooses where the interactive chat's turn loop runs.
`daemon` is today's behaviour: the chat is a client, the daemon runs the turn, and the section
below describes what happens when that daemon goes away. `outside` runs the turn loop in the
chat process itself, on the session file the chat owns; the daemon is never opened on that file
while the chat runs outside, so there is exactly one writer.

With `outside`:

- A turn in flight when the daemon is killed (`kill -9`), reloaded or stopped finishes in the
  chat process, typed text is not lost, and no relaunch is needed. The next message is answered
  the same way. The daemon need not exist at all: an outside chat starts with no daemon process, and startup does not dial the daemon for it; daemon-backed calls dial on demand.
- Daemon-backed calls — lanes (`task` and the lane tools, when the lane spawner is set), the hub
  and the panel — still go over the daemon RPC client. While the daemon is away they fail politely
  with `the daemon is away: this chat runs its turns outside it`, and these recover on their own:
  the first daemon-backed call after the daemon starts again dials it, posts one notice that the
  daemon is back, and succeeds.
- Some session commands do not work in an outside chat, whether the daemon is up or not, and do
  not recover when it returns: `/rewind`, `/undo`, `/branch`, `/clone`, `/name`, `/reload`,
  `/goal`, `/share`, `/handoff`, `/profile`, `/export`, `/tree`, `/thinking`, renaming or
  deleting a session in the `/resume` picker, and the model and thinking cycle keys. They answer
  `this does not work in a chat whose turns run outside the daemon (chat.placement = "outside")`.
  With the daemon away in a chat that never connected, `/profile` says `the daemon is away: ...`.
- Lane results, background job notices and hub mail pointers reach the outside chat through
  its local runtime completion watch: the same wake messages a daemon wake turn carries, shown
  as a notice turn while the chat is idle. That holds while the daemon is down too, for mail
  already file-backed and for locally settled children.
- Enter during an outside reply queues a steer (or, with the follow-up key, a follow-up) on the
  chat's own in-process session; the model takes the steer before its next call.
- `!` and `!!`, `/compact`, `/model`, `/new`, `/resume` and `/fork` run on the in-process session, with
  no daemon request: the same session methods the daemon calls, and the chat rebuilds its view from the
  daemon's own `mirror` command answered in process. `/resume` lists this project's sessions (with no
  running or queued marks, which only the daemon knows) and its search and preview read in process. A
  new or switched session takes its own write lease and drops the old one; `/fork` moves the lease to
  the branch file. While a turn runs, `!` is refused, `/compact`, `/fork` and `/new` stop the reply
  first, and `/resume` opens beside the reply but a pick (or a session tab) is refused with
  `session is busy: switch_session needs an idle session`, because the reply runs in this process and
  leaving it would drop it. A background-job wake turn counts as a running send the same way, so a pick
  during it, including during its run-start compaction, is refused as busy too. A search or preview the
  picker is still reading is dropped by the switch.
  `/model` typed while a reply runs waits for the reply to end and applies to the next turn, unless a
  daemon that serves `turn_settings` has answered this chat's hello; then it applies to the reply's
  next request. A `!` run shows its output when it ends, not as it
  arrives.
- At launch `--fork` is refused with a line naming the setting. `-c`, `--session-id`, `--session <id>`,
  `--session PATH` (a path to a session file) and a fresh session work.

The outside chat does get the daemon's panel feed, on the same feed task a daemon chat runs,
but with auto-start turned off for it: the task dials and reconnects when a daemon answers and
never starts one, so a killed or stopped daemon stays down, and a down daemon costs the chat one
`panel: daemon unavailable` warning per outage while its turns run on without it. The outside
chat also dials at its first daemon-backed call. The top bar's session tabs read the session rows
the panel feed carries (`PanelState.sessions`), so they update with each feed document and the chat
sends no session-list request for them.

One writer per transcript, in both placements: whoever manages a transcript holds its lifetime lease from open to
close — the flock on `<file>.jsonl.lock` recorded by pid — and a second open of the same file, daemon or outside
chat, refuses with a message naming the holder's pid. The daemon refuses a session file an outside chat holds the
lifetime lease on, so the chat stays the only writer of that file while it runs; an outside chat likewise refuses a
transcript a daemon chat holds. A lease held by this daemon process itself — for example a surviving journal clone
after the chat left the registry — is joined on reopen, never refused; an outside pid's lease still refuses. `/plan` and `/advisor` in an outside chat apply locally: the plan toggle applies its rebuild before the next turn, so the following turn runs the read-only tools and plan instruction. The same holds for the vibe and subagents toggles: an outside-placement chat applies plan, vibe and subagents changes in its own process, and a failed rebuild keeps the requested mode and retries on the next send. A mode change staged mid-turn takes effect at the turn-end rebuild, with no second rebuild at the next send.

Transcript lines are written off the daemon loop. Before a daemon connection is sent a `message_end` event, it waits
until the writer thread has processed every queued transcript write (`send_owed` in `crates/frank-daemon/src/server.rs`),
so a hard kill of the daemon does not lose an entry the client was told of. The `message_end` of a message whose line
was refused, failed (a full disk) or was skipped behind a failed one is withheld, as is every `message_end` when the
writer is gone or drops the sync marker unrun (`transcript_written` returns `false`); the daemon prints
`frank-daemon: message_end withheld: its line is not in the transcript` to stderr. A turn that ends with a line unwritten
ends with the error `the transcript was not written: …` in `turn_ended`. The reply still reaches its reader: `frank -p`
prints it on stdout, the error on stderr, and exits 1, the status of any failed turn (`--mode json` streams the reply and
exits 1 the same way), and a failed lane keeps it as its report. That lane's report mail, and its `--report-to` line,
open with `<lane> failed: the transcript was not written: …` and then the reply, so a reply that opens `READY` does not
read as a completed lane's report; `msg.wakeOnRoutine` never suppresses that mail. The
`prompt` tool of `frank mcp serve` answers with `isError: true` and two text blocks, the reply and then the error. The session
keeps every unwritten line, in order, and each later append tries them all again; the first that succeeds writes each
once, with its own id and parent. They are held in memory only, so closing the session or stopping the daemon while the
disk is still full loses them. A session
that keeps no transcript withholds nothing. This is not an fsync, so power loss is not
covered, and neither is an interactive chat placed outside the daemon.

There is a third place the setting is designed to grow into — a chat reached from another
device — but this unit builds nothing for it; the enum's room for it is the whole design. Setting
`chat.placement = "daemon"` restores the installed behaviour exactly; the built-in default is
`daemon`, so nothing changes until a user sets `outside` in their own settings.

## A chat and the daemon going away

A chat attached to a daemon session keeps running when the daemon stops, reloads or is replaced.
The connection closes, and the chat rejoins the same socket:

- It dials until a daemon answers, and reattaches to the same session. The daemon opens the session
  from its file, and the chat refetches the mirror and sends the cancel or queued prompts it held.
  That open is the directory's first discovery open in the process, so it first decides whether any
  legacy-named journal needs the rename sweep: when every plain `.jsonl` name is already
  canonical-shaped (`<timestamp>_<id>.jsonl`), no header is read and no rename runs; a
  legacy-shaped name still triggers the full sweep, which reads every header as before.
  A session keeps the id it was created with across a reload or a restart, even when its file has not
  been written yet: the daemon reopens it under the id its descriptor names, so a client bound to that
  id never gets a `no session named` reply.
- A session the daemon loads again (a restart, an update, an idle unload) keeps the system prompt and tool
  list it stored, so the provider's prompt cache still hits. An edit to `AGENTS.md`, a rule or a skill, or a
  newer build's tool definitions, reaches the chat on `/reload`, not on the reopen. A stored tool the new
  build no longer has stays listed, and a call to it answers `not found`; a new tool joins the list. A running
  chat whose context key is unchanged keeps the system prompt and tool list it sent: a changed instruction block
  reaches the model once, as a trailing `instruction-update` message, and a changed tool list (a tool policy, an
  MCP server or a lazy device) rebuilds the prompt and tools at the next settle, which runs at the start or the end
  of a turn. A key change (model, mode, profile, plan, vibe, subagents, root skills, `/reload`, or resume with a new
  key) rebuilds the prompt; `/new` and `/model` do too, and adding or removing a skill changes that context. A
  compaction sends the changed blocks again once, since the window it cuts may have dropped their updates.
  `session_start` hooks get `resume` when the transcript is on disk, and `startup` for a claimed session never
  written.
- Such a session also keeps the choices it was opened with or last set: plan, vibe, fast and subagents-off
  modes, `--approve`/`--no-approve`, `--approval-mode`, `--models`, `--no-context-files`, `--no-skills`,
  `--no-prompt-templates`, `--no-extensions` and `--no-mcp`. The daemon records them in the session's
  descriptor (`daemon.dir/sessions/<id>.json`, field `choices`). A descriptor written by an older build has
  none, and its session loads as a plain chat. A flag the request that loads the session names (trust,
  approval mode, profile, thinking) wins over the record; `frank daemon send` and `frank daemon rpc` always
  name the trust they resolved themselves. A reload gives no right taken away since the record: a `no` stored
  for the project (`/trust no`) beats a recorded `--approve`, and a recorded `--approval-mode` is dropped when
  `tools.approvalMode` has become stricter than both it and what the setting said when the flag was given
  (`/new` in such a chat drops it the same way). If fast mode cannot be turned back on, the session opens
  without it and warns. `--tools`, `--exclude-tools`, `--allow`,
  `--system-prompt` and `--append-system-prompt` do not reach a daemon session at all, so there is nothing to
  keep.
- For the reattach wait (twice `daemon.startTimeoutMs`, so 20 s by default; not a key of its own) the rejoin shows the
  link as reconnecting. After that it shows one warning that the daemon has not answered, the link
  reads down, and the dial goes on. The pause between tries starts at `daemon.redialPauseMs` after the first miss and doubles on each miss up to `daemon.redialMaxPauseMs`; it does not wait for the reattach wait first.
- The dial runs in a task of its own, so the chat keeps drawing and reading keys while the link is
  down. A command sent while the link is not up returns "the daemon is down, reconnecting" at once,
  and the chat sends again once the link reads up.
- `daemon.autoStart` on starts a daemon when nothing answers, as before. Off, the warning names
  `/daemon start`. After an operator's `frank daemon stop` the daemon directory holds a `STOPPED`
  marker: a client that finds no daemon prints one line naming the stop and starts nothing until
  `frank daemon start` removes the marker. `frank daemon stop` writes the marker under the startup lock
  before it asks the daemon to stop, and removes it when the request cannot be sent, so a start racing
  the stop either holds the lock first (and the stop is refused) or reads the marker under it.
  Each stop request and each start writes its row to `restarts.tsv`; a stop row's sixth column is the `caller`, as is a manual reload row's when the client sent one. The client's refusal while that stop holds names the last `stop` row's time and caller when `restarts.tsv` has it.
- A refusal from the same daemon is retried like a lost connection until the reattach wait has
  passed; then it ends the rejoin with an error, for example a session the daemon no longer has. A
  refusal from a replacement daemon (its pid differs from the one before the outage) ends the rejoin
  at once. A
  closed connection never exits the chat: an idle chat sees the close and arms the redial on its next reload poll (2 s by default), with no key press.

Each subscriber to a session has a queue of `daemon.subscriberQueueDepth` messages. The shipped default is 256;
0 means unbounded and is reached only by setting it explicitly. The one rule: a full queue drops the event and
counts it. A peer that negotiated protocol minor 53 or later stays attached and receives one `resync` message
carrying the number dropped, sent before its next write; the client refetches its session snapshot, which carries
the session's last terminal `/btw` outcome, so a dropped side-question answer still finishes its card. A peer below
minor 53 cannot decode that marker, so overflow closes its connection and it rejoins for a snapshot. The daemon logs the first drop of an episode,
naming the session. A peer that stops reading is ended by the write deadline, `daemon.writeTimeoutSecs`, on
every connection, Unix socket included. Its shipped default is 10; 0 waits forever and is reached only by
setting it explicitly. For a peer at minor 53 or later a full queue by itself never ends its connection.

The chat's connection to the daemon has its own broadcast queue of the same `daemon.subscriberQueueDepth` messages.
When that queue is full, the chat drops the broadcast and owes one `resync`, unless a `resync` is already pending;
a `resync` the daemon sends while one is pending adds no second, since the one refetch covers every event dropped so far;
the turn loop's resync refetches the session snapshot through reattach. The resync then draws from the refreshed snapshot the messages and tool calls the dropped events did not bring, in order, and ends the turn as the snapshot shows it ended: a reply between the turn's prompt and its end that ends the turn (not a tool-use reply) is the outcome, its own end event draws any failure or cut-off row with no unconfirmed error added, and a reply the chat streamed only part of before the drop gets the rest of its text and thinking from the snapshot (thinking first), and a reply whose streamed text or thinking has a hole between what streamed and the ended reply's content is drawn again from the ended reply's whole content, in order, with its tool cards left where they are; only a snapshot with no such reply, or one whose replay cannot find the message the chat last drew, leaves the outcome unconfirmed. A turn the snapshot shows still running keeps being followed. Live events the refreshed mirror already holds are skipped, so a message the snapshot brought is not drawn twice, unless the replay could not find the message the chat last drew. A full client queue never ends the chat's
connection by itself; the connection ends only when its queues are closed.

### Start-up while the daemon is slow

A `frank` started while the daemon is slow does not exit on its first timed-out call. It retries the open
within `daemon.attachRetrySecs` (60 s by default), pausing `daemon.redialPauseMs` between tries, and the
waiting frame shows `daemon busy, retrying` in place of its starting line. When that window is spent it exits
with `frank: opening the chat's session on the daemon: daemon call timed out`.

### Turns during a reload

A turn that a draining daemon refuses (`the daemon is draining and refuses new turns`, shown during
`frank daemon reload`) does not fail the turn or end the chat. The chat shows `the daemon is reloading; the
line is held and sends when the new image answers`, holds the line, and sends it by itself after the new
image answers, on the same session, with no relaunch. The status line is drawn once for that drain, not once
per refused line, and it draws again for a later drain; the link settles with `daemon restarted, reattached`.

Lines typed while the daemon is away are held the same way and sent once the link is back. Held lines are
sent in the order they were typed, whichever way they were held: one queue holds them, and a line a drain
refused goes back at the number it was typed with, so a later line never overtakes an earlier one even when
the refused one is answered last.

### The build each session runs on

`frank daemon ps` prints a `build` column, and `--json` carries `build`: the short commit of the process that
serves the session's turns. That is the daemon's own build, except for a session whose transcript another
process leases, such as a chat with `chat.placement = "outside"`: its row carries the build that process wrote
on the second line of `<file>.jsonl.lock`, under its pid. The column prints `-` (and `--json` omits the field)
when that process is an older build that wrote none. An outside chat has a row only for a session the daemon
already holds. The feed's `sessions` rows carry no `build`.

### Outside chat and the flock lease

With `chat.placement = "outside"` the chat runs its turn loop in its own process and owns its session
transcript under a lifetime flock on `<file>.jsonl.lock`, whichever placement opened the session. A
second writer opening the same transcript is refused naming the holder: the daemon refuses an
outside-held session with `session held by an outside chat (pid <N>)`, and a writer opening a
transcript another process already leases is refused at the write lease with
`session is already being written: <path> (held by pid <pid>)`. (The daemon registry also refuses a
second chat over a running lane's transcript file with
`session file is held by lane <lane>; refusing a second chat`; a daemon-held registry session is
joined, not refused.) Rejoining in the same daemon process joins the daemon's own lease
(ledger `rejoin-joins-daemon-lease`) instead of taking a second flock on the same transcript, so a
chat left open can always be reopened in the same daemon process.
Killing the daemon (`kill -9`) mid-turn does not end an outside chat: it keeps answering turns on its
own session. Follow-ups tracked as an earlier issue, #412 and #415 (plan mode after a failed rebuild,
daemon-side mode changes, sidecar pid race); #414, the outside feed, is done:
an outside chat now takes the panel feed without ever starting a daemon.

## Closing a session

`frank daemon close <session>` ends one session for good. The daemon removes it from its registry map, so it is neither reloaded nor evicted back in, and its session JSONL file stays on disk. A job the closed session holds for another session keeps running: that session's journal holds it. A session with an attached client is refused until its clients detach. A session with a turn running or queued, or with unsettled children, is refused with a non-zero exit. Child hand-off to the root chat is not implemented.

## Not in this build

The media tools (`generate_image`, `tts`) are registered in the tool table (`crates/frank-runtime/src/tool_table.rs`).
They are opt-in: a run offers them when `defaultTools` names them, and `modelRoles.image` and
`modelRoles.speech` point at an `openai-images` and an `openai-speech` catalog row. No other extra tool
is installed, and the old `tools.rs` install seam is not lifted: the table holds the registrations.

## Write-lease ownership

One rule decides who may write a session file. A manager opened on a free file is its writer. A manager
opened on a file another manager of this process owns is a candidate, which cannot write until
`SessionManager::install` makes it the writer. `install` is the only takeover.

| State | Who may append | What fences it |
| --- | --- | --- |
| Side writer (`WriteAccess::Side`: append_calls_at_tip memory rows, rename_session_file) | always, via the flock or a joined in-process lease | nothing; it never owns the file |
| Lifetime open of a free file (also `take_lifetime_lease`) | the writer | a later `install` |
| Lifetime open of a file another manager owns | a candidate: nothing; its first persist is refused `session lease superseded by a same-process reopen` | the writer, until this manager is installed |
| Daemon reopen of a file whose lease outlived its chat (a leftover journal clone; no held or lane chat writes it) | the daemon decides while it holds the file's reservation, and the open installs the manager before the first row (`Chat::new_in_installing`) | only a later `install` |
| Lane build, including a revive or `lane spawn --resume` | the lane chat's manager is installed as it opens; the daemon admits the resume only after `release_open_session` found no running lane and no open, attached or busy chat on the file (an idle chat with no client is unloaded), and a plain `--resume` keeps the file's reservation until the lane's row names its transcript | only a later `install` |
| Plain manager appending (`open`, no lifetime lease) | takes the lease on its first write, and owns it only if nothing else does | an owner is never seized |
| Installed chat (daemon adopt, `adopt_identity` kept path, persist_claimed join) | the writer | only a later `install` |
| Switch build (`/resume`, `/new`) | writes only if its file was free; a loser changes nothing | the writer; `adopt_identity` installs the kept entry |
| Delete from a chat (`SessionManager::delete_files`) | only a manager that may write; the lease is held until the files are gone, and a failed delete keeps it | check_lease_owner |
| Switch to a held session (id, plain path, or file:// URL) | the held chat; no second manager is built (held_named resolves all three forms and joins), except a held session whose transcript file was deleted: that switch is refused with `no session with id <id>` before the bind, the chat stays on its session, and no file is created | n/a |
| Two switches racing to one unheld file | the winner parked by adopt_identity; the loser is dropped having been installed nowhere, and the winner is installed when its entry is kept | the held check in adopt_identity |
| Second process, same session id (persist_claimed join) | waits by polling a non-blocking try-lease, holding the id lock only per attempt | the flock; never waits on a lease while holding the id lock |
| Rewind after temp-writer rows landed | adopts the file tail first without moving the leaf, so the turns are counted back on the selected branch | check_lease_owner as above |

The owner counter lives on the shared WriteLeaseInner (owner: AtomicU64);
`install` increments it, and a lifetime open takes it from 0 to 1. The flock is per
open-file-description, so a same-process second open joins the lease instead of failing, and the
counter then decides the writer.

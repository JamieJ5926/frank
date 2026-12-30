#!/usr/bin/env python3
"""lane-rss.py: measure per-running-idle-lane daemon RSS, footprint, CPU and heap attribution.

    python3 tests/bench/lane-rss.py --bin-dir NAME:DIR [--bin-dir NAME:DIR ...]
        [--seed NAME:DIR] [--lanes 1,10,50] [--runs 3] [--daemon-cwd DIR]
        [--rules-dir DIR] [--cpu-window SECS] [--heap DIR] [--summary] [--json PATH]

Each (build, run) starts one fresh scratch `frank-daemon` in its own temp dir with HOME and
FRANK_CODING_AGENT_DIR isolated, `[init] seedDir` pinned under the scratch dir, and seeded by
`frank init --seed-from` (the repo's `assets/` by default; `--seed NAME:DIR` overrides a build).
Builds are interleaved across runs so host load noise lands on every build alike.

Lanes run against the built-in `scripted/scripted-1` provider with `FRANK_SCRIPTED_REPLY_PAUSE_MS=3600000`
so every lane stays running and waiting on its reply, and `FRANK_SCRIPTED_REPLIES_FILE` prefilled with
enough `Done.` replies (the scripted provider does not cycle). At each level in `--lanes` (sorted
ascending), lanes are spawned up to that count and waited until `frank lane list --json` shows all
of them in state `running`; a run where any lane settles, fails, or is missing is recorded as an error.

At each level, daemon RSS (`ps -o rss`), physical footprint (`/usr/bin/footprint -p`), CPU percent
over a short window (`ps -o cputime=`), and `lane list` state counts are sampled. When `--heap DIR`
is given, one extra diagnostic run per build launches the daemon with `MallocStackLogging=1` and at
the first and last level saves `vmmap -summary`, `footprint -p`, `heap --sortBySize`, and
`malloc_history -allBySize` into DIR.

Every daemon started by this script is stopped on exit, including on error.

Lifted: the scratch env, seeding, AGENTS.md guard, binary sha helper and daemon stop from
tests/bench/rss-ablate.py; the scripted idle-lane daemon method from
notes notes/chat-rss-cpu-2026-12-02.md.
"""
import argparse
import collections
import json
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

REPO = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".."))
DARWIN = platform.system() == "Darwin"
TMP_BASE = os.environ.get("LANE_RSS_TMP", "/private/tmp")
RUN_TIMEOUT_S = 180
DAEMON_READY_TIMEOUT_S = 20.0
LANE_READY_TIMEOUT_S = 60.0
CPU_WINDOW_S = 5.0
SETTLE_DELAY_S = 1.0
PAUSE_MS = 3600000
DEFAULT_DAEMON_CWD = os.environ.get("LANE_RSS_DAEMON_CWD", "")


def default_daemon_cwd():
    """Prefer LANE_RSS_DAEMON_CWD when it names a directory, else the repo root."""
    return DEFAULT_DAEMON_CWD if os.path.isdir(DEFAULT_DAEMON_CWD) else REPO


class RunError(Exception):
    pass


def write(path, text):
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


def scratch_env(home, agent, extra=None):
    env = {k: v for k, v in os.environ.items() if k != "FRANK_CODING_AGENT_SESSION_DIR"}
    env.update(HOME=home, FRANK_CODING_AGENT_DIR=agent)
    if extra:
        env.update(extra)
    return env


def default_seed():
    """The repo's assets/ when this script sits in a checkout (a .git entry beside assets/), else None."""
    assets = os.path.join(REPO, "assets")
    if os.path.isdir(assets) and os.path.exists(os.path.join(REPO, ".git")):
        return assets
    return None


def context_above(cwd):
    """The AGENTS.md files frank would load for `cwd`: the one in cwd and in each ancestor."""
    found = []
    d = cwd
    while True:
        p = os.path.join(d, "AGENTS.md")
        if os.path.isfile(p):
            found.append(p)
        parent = os.path.dirname(d)
        if parent == d:
            return found
        d = parent


def scratch_daemons(tmp):
    """Each frank-daemon whose command line names this run's scratch dir, as (pid, RSS KiB, command line)."""
    out = subprocess.run(["ps", "-axo", "pid=,rss=,args="], capture_output=True, text=True).stdout
    found = []
    for line in out.splitlines():
        parts = line.strip().split(None, 2)
        if len(parts) == 3 and "frank-daemon" in parts[2] and tmp + os.sep in parts[2]:
            found.append((int(parts[0]), int(parts[1]), parts[2]))
    return found


def stop_scratch_daemons(tmp, extra_pids=()):
    """Stop every frank-daemon naming `tmp` plus any explicit pids, waiting up to 5 s each."""
    pids = {p for p, _, _ in scratch_daemons(tmp)} | {p for p in extra_pids if p}
    for pid in pids:
        try:
            os.kill(pid, 15)
        except OSError:
            pass
    for pid in pids:
        for _ in range(100):
            try:
                os.kill(pid, 0)
            except OSError:
                break
            time.sleep(0.05)
        else:
            try:
                os.kill(pid, 9)
            except OSError:
                pass


def binary_sha(binary):
    tmp = tempfile.mkdtemp(prefix="lane-rss-ver.", dir=TMP_BASE)
    try:
        home, agent = os.path.join(tmp, "home"), os.path.join(tmp, "agent")
        os.mkdir(home)
        os.mkdir(agent)
        r = subprocess.run([binary, "--version"], env=scratch_env(home, agent), stdin=subprocess.DEVNULL,
                           capture_output=True, text=True)
        first = ((r.stdout or r.stderr).splitlines() or [""])[0]
        found = re.findall(r"\(([^()]*)\)", first)
        if r.returncode != 0 or not found:
            raise RunError(f"no sha in --version output for {binary}: {first!r}")
        return found[-1], first
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def parse_named_dir(text):
    name, _, path = text.partition(":")
    if not name or not path:
        raise argparse.ArgumentTypeError(f"want NAME:DIR, got {text!r}")
    return name, os.path.abspath(path)


def parse_lanes(text):
    try:
        levels = sorted({int(x.strip()) for x in text.split(",") if x.strip()})
    except ValueError as e:
        raise argparse.ArgumentTypeError(f"bad --lanes {text!r}: {e}")
    if len(levels) < 2 or levels[0] < 1:
        raise argparse.ArgumentTypeError("--lanes needs at least two positive integers, e.g. 1,10,50")
    return levels


def scratch_max_total(levels):
    """The scratch daemon's lanes.maxTotal: the highest --lanes level plus 100, as the cost ramp sets it."""
    return levels[-1] + 100


def ps_rss_kib_and_cpu_s(pid):
    """Return (rss_kib, cpu_seconds) for `pid` from `ps -o rss=,time=`."""
    r = subprocess.run(["ps", "-o", "rss=,time=", "-p", str(pid)], capture_output=True, text=True)
    if r.returncode != 0 or not r.stdout.strip():
        raise RunError(f"daemon pid {pid} exited before sample")
    parts = r.stdout.strip().split()
    if len(parts) < 2:
        raise RunError(f"unexpected ps output for pid {pid}: {r.stdout!r}")
    rss_kib = int(parts[0])
    # macOS `ps -o time=` formats as [DD-]HH:MM:SS or MM:SS.cc
    t = parts[1]
    days = 0
    if "-" in t:
        d_s, t = t.split("-", 1)
        days = int(d_s)
    fields = t.split(":")
    if len(fields) == 3:
        cpu_s = days * 86400 + int(fields[0]) * 3600 + int(fields[1]) * 60 + float(fields[2])
    elif len(fields) == 2:
        cpu_s = days * 86400 + int(fields[0]) * 60 + float(fields[1])
    else:
        cpu_s = float(fields[0])
    return rss_kib, cpu_s


FOOTPRINT_RE = re.compile(r"Footprint:\s+([\d.]+)\s*([KMG]?B)\b")
UNIT_KIB = {"B": 1 / 1024, "KB": 1.0, "MB": 1024.0, "GB": 1024.0 * 1024.0}


def sample_footprint_kib(pid):
    """Run `/usr/bin/footprint -f bytes -p <pid>` and return (footprint_kib, raw_output)."""
    if not DARWIN:
        return None, ""
    r = subprocess.run(["/usr/bin/footprint", "-f", "bytes", "-p", str(pid)], capture_output=True, text=True, timeout=60)
    raw = r.stdout + r.stderr
    m = FOOTPRINT_RE.search(raw)
    if not m:
        raise RunError(f"footprint -p {pid} had no Footprint line (rc={r.returncode}): {raw[:300]!r}")
    return float(m.group(1)) * UNIT_KIB[m.group(2)], raw


def lane_states(frank_bin, env, cwd):
    """Return a Counter of lane states from `frank lane list --json`."""
    r = subprocess.run([frank_bin, "lane", "list", "--json", "--limit", "0"], env=env, cwd=cwd,
                       stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=30)
    if r.returncode != 0:
        raise RunError(f"lane list --json exited {r.returncode}: {(r.stderr or r.stdout).strip()[:300]}")
    try:
        data = json.loads(r.stdout)
    except ValueError as e:
        raise RunError(f"lane list --json invalid JSON: {e}: {r.stdout[:200]!r}")
    rows = data if isinstance(data, list) else data.get("lanes", data.get("rows", []))
    counts = collections.Counter()
    for row in rows:
        if isinstance(row, dict):
            kind = row.get("kind", "lane")
            if kind == "job":
                continue
            state = str(row.get("state", "unknown")).lower()
            counts[state] += 1
    return counts


def spawn_lane(frank_bin, env, cwd, idx):
    argv = [frank_bin, "lane", "spawn", "--task", f"lane-rss idle hold #{idx}",
            "--model", "scripted/scripted-1", "--cwd", cwd, "--json"]
    r = subprocess.run(argv, env=env, cwd=cwd, stdin=subprocess.DEVNULL,
                       capture_output=True, text=True, timeout=30)
    if r.returncode != 0:
        raise RunError(f"lane spawn #{idx} exited {r.returncode}: {(r.stderr or r.stdout).strip()[:300]}")


def wait_for_running_lanes(frank_bin, env, cwd, expected, dproc):
    deadline = time.monotonic() + LANE_READY_TIMEOUT_S
    last = collections.Counter()
    while time.monotonic() < deadline:
        if dproc.poll() is not None:
            raise RunError(f"frank-daemon exited early with code {dproc.returncode}")
        last = lane_states(frank_bin, env, cwd)
        non_running = {k: v for k, v in last.items() if k != "running" and v > 0}
        if non_running:
            raise RunError(f"lanes left running state at target={expected}: {dict(last)}")
        if last.get("running", 0) == expected:
            return last
        time.sleep(0.2)
    raise RunError(f"timed out waiting for {expected} running lanes; saw {dict(last)}")


def wait_for_daemon_ready(frank_bin, env, cwd, sock_path, dproc):
    deadline = time.monotonic() + DAEMON_READY_TIMEOUT_S
    while time.monotonic() < deadline:
        if dproc.poll() is not None:
            raise RunError(f"frank-daemon exited during startup with code {dproc.returncode}")
        if os.path.exists(sock_path):
            r = subprocess.run([frank_bin, "daemon", "status", "--json"], env=env, cwd=cwd,
                               stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=10)
            if r.returncode == 0:
                return
        time.sleep(0.1)
    raise RunError(f"frank-daemon did not become ready at {sock_path} within {DAEMON_READY_TIMEOUT_S}s")


def capture_heap_artifacts(pid, out_dir, prefix):
    """Save vmmap -summary, footprint -p, heap --sortBySize and malloc_history -allBySize for `pid`."""
    os.makedirs(out_dir, exist_ok=True)
    cmds = [
        ("vmmap.txt", ["vmmap", "-summary", str(pid)]),
        ("footprint.txt", ["/usr/bin/footprint", "-p", str(pid)]),
        ("heap.txt", ["heap", "--sortBySize", str(pid)]),
        ("malloc_history.txt", ["malloc_history", str(pid), "-allBySize"]),
    ]
    saved = []
    for suffix, argv in cmds:
        path = os.path.join(out_dir, f"{prefix}.{suffix}")
        try:
            r = subprocess.run(argv, capture_output=True, text=True, timeout=180)
            write(path, r.stdout + ("\n--- STDERR ---\n" + r.stderr if r.stderr else ""))
            saved.append(path)
        except (OSError, subprocess.SubprocessError) as e:
            write(path, f"ERROR running {argv}: {e}\n")
            saved.append(path)
    return saved


def run_one(name, bin_dir, seed_dir, levels, daemon_cwd, cpu_window_s,
            heap_dir=None, heap_tag=None, rules_dir=None):
    """Run one fresh scratch daemon through `levels` and return a run result dict."""
    frank_bin = os.path.join(bin_dir, "frank")
    daemon_bin = os.path.join(bin_dir, "frank-daemon")
    tmp = tempfile.mkdtemp(prefix=f"lane-rss.{name}.", dir=TMP_BASE)
    dproc = None
    try:
        home = os.path.join(tmp, "home")
        agent = os.path.join(tmp, "agent")
        ddir = os.path.join(agent, "daemon")
        cwd = os.path.join(tmp, "cwd")
        for d in (home, agent, ddir, cwd):
            os.mkdir(d)
        above = context_above(cwd)
        if above:
            raise RunError("AGENTS.md above scratch cwd: " + ", ".join(above))
        seed_target = os.path.join(tmp, "share", "frank", "seed")
        settings_text = (
            f'[init]\nseedDir = "{seed_target}"\n\n'
            "[daemon]\nscratchIdleExitSecs = 900\n\n"
            f"[lanes]\nmaxTotal = {scratch_max_total(levels)}\n"
        )
        write(os.path.join(agent, "settings.toml"), settings_text)
        init_env = scratch_env(home, agent)
        seeded = subprocess.run([frank_bin, "init", "--seed-from", seed_dir], env=init_env, cwd=cwd,
                                stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=RUN_TIMEOUT_S)
        if seeded.returncode != 0:
            raise RunError(f"init --seed-from exited {seeded.returncode}: {seeded.stderr.strip()[-400:]}")
        # Re-write settings.toml so seed defaults cannot override our scratchIdleExitSecs, seedDir or lanes.maxTotal.
        write(os.path.join(agent, "settings.toml"), settings_text)
        if rules_dir:
            dst_rules = os.path.join(agent, "rules")
            os.makedirs(dst_rules, exist_ok=True)
            for fn in os.listdir(rules_dir):
                src = os.path.join(rules_dir, fn)
                if fn.endswith(".md") and os.path.isfile(src):
                    shutil.copy2(src, os.path.join(dst_rules, fn))

        max_lanes = levels[-1]
        replies_path = os.path.join(tmp, "replies.json")
        one_reply = {
            "content": [{"type": "text", "text": "Done."}],
            "api": "scripted",
            "provider": "scripted",
            "model": "scripted-1",
            "usage": {"input": 1, "output": 1},
            "stopReason": "stop",
            "timestamp": 1,
        }
        write(replies_path, json.dumps([one_reply] * (max_lanes + 10)))

        d_extra = {
            "FRANK_SCRIPTED_REPLIES_FILE": replies_path,
            "FRANK_SCRIPTED_REPLY_PAUSE_MS": str(PAUSE_MS),
        }
        if heap_dir is not None:
            d_extra["MallocStackLogging"] = "1"
        d_env = scratch_env(home, agent, d_extra)
        d_out = os.path.join(tmp, "daemon.out")
        d_err = os.path.join(tmp, "daemon.err")
        with open(d_out, "wb") as fo, open(d_err, "wb") as fe:
            dproc = subprocess.Popen(
                [daemon_bin, "--dir", ddir, "--agent-dir", agent, "--cwd", daemon_cwd],
                cwd=daemon_cwd,
                env=d_env,
                stdin=subprocess.DEVNULL,
                stdout=fo,
                stderr=fe,
            )

        sock_path = os.path.join(ddir, "daemon.sock")
        wait_for_daemon_ready(frank_bin, init_env, cwd, sock_path, dproc)

        spawned = 0
        samples = {}
        heap_files = []
        first_level, last_level = levels[0], levels[-1]
        for target in levels:
            while spawned < target:
                spawned += 1
                spawn_lane(frank_bin, init_env, cwd, spawned)
            states = wait_for_running_lanes(frank_bin, init_env, cwd, target, dproc)
            time.sleep(SETTLE_DELAY_S)
            # Re-verify states after settle and measure CPU over cpu_window_s.
            rss0_kib, cpu0_s = ps_rss_kib_and_cpu_s(dproc.pid)
            t0 = time.monotonic()
            if cpu_window_s > 0:
                time.sleep(cpu_window_s)
            dt = max(time.monotonic() - t0, 1e-6)
            rss_kib, cpu1_s = ps_rss_kib_and_cpu_s(dproc.pid)
            cpu_pct = max(0.0, (cpu1_s - cpu0_s) / dt * 100.0) if cpu_window_s > 0 else 0.0
            fp_kib, _ = sample_footprint_kib(dproc.pid)
            states_after = lane_states(frank_bin, init_env, cwd)
            non_running = {k: v for k, v in states_after.items() if k != "running" and v > 0}
            if non_running or states_after.get("running", 0) != target:
                raise RunError(f"lanes drifted at target={target}: {dict(states_after)}")
            samples[str(target)] = {
                "lanes": target,
                "rss_kib": rss_kib,
                "rss_mib": rss_kib / 1024.0,
                "footprint_kib": fp_kib,
                "footprint_mib": (fp_kib / 1024.0) if fp_kib is not None else None,
                "cpu_pct": cpu_pct,
                "states": dict(states_after),
            }
            if heap_dir is not None and target in (first_level, last_level):
                prefix = f"{heap_tag or name}-L{target}"
                heap_files.extend(capture_heap_artifacts(dproc.pid, heap_dir, prefix))

        span = last_level - first_level
        s_first = samples[str(first_level)]
        s_last = samples[str(last_level)]
        rss_per_lane_mib = (s_last["rss_mib"] - s_first["rss_mib"]) / span
        fp_per_lane_mib = (
            (s_last["footprint_mib"] - s_first["footprint_mib"]) / span
            if s_first["footprint_mib"] is not None and s_last["footprint_mib"] is not None
            else None
        )
        return {
            "ok": True,
            "error": None,
            "pid": dproc.pid,
            "rss_per_lane_mib": rss_per_lane_mib,
            "footprint_per_lane_mib": fp_per_lane_mib,
            "last_cpu_pct": s_last["cpu_pct"],
            "levels": samples,
            "heap_files": heap_files,
        }
    except (RunError, OSError, subprocess.SubprocessError) as e:
        err_note = str(e)
        d_err_path = os.path.join(tmp, "daemon.err")
        if os.path.isfile(d_err_path):
            try:
                tail = open(d_err_path, encoding="utf-8", errors="replace").read().strip()[-300:]
                if tail:
                    err_note += f" | daemon.err: {tail}"
            except OSError:
                pass
        return {
            "ok": False,
            "error": err_note,
            "pid": dproc.pid if dproc else None,
            "rss_per_lane_mib": None,
            "footprint_per_lane_mib": None,
            "last_cpu_pct": None,
            "levels": {},
            "heap_files": [],
        }
    finally:
        stop_scratch_daemons(tmp, extra_pids=(dproc.pid if dproc else None,))
        if dproc is not None:
            try:
                dproc.wait(timeout=5)
            except subprocess.SubprocessError:
                pass
        shutil.rmtree(tmp, ignore_errors=True)


def format_table(builds, results, levels):
    first_l, last_l = levels[0], levels[-1]
    hdr = (
        f"{'build':<14} {'sha':<10} {'RSS/lane MiB':>12} {'RSS range':>17} "
        f"{'foot/lane MiB':>13} {'foot range':>17} {'CPU% @' + str(last_l):>10} {'ok':>3} {'err':>3}"
    )
    lines = [f"marginal per running idle lane ({first_l} to {last_l}, divided by {last_l - first_l})", hdr]
    for name, info in builds.items():
        runs = results[name]
        ok = [r for r in runs if r["ok"]]
        errs = len(runs) - len(ok)
        if not ok:
            lines.append(f"{name:<14} {info['sha']:<10} {'-':>12} {'-':>17} {'-':>13} {'-':>17} {'-':>10} {0:>3} {errs:>3}")
            continue
        rss_vals = [r["rss_per_lane_mib"] for r in ok]
        fp_vals = [r["footprint_per_lane_mib"] for r in ok if r["footprint_per_lane_mib"] is not None]
        cpu_vals = [r["last_cpu_pct"] for r in ok]
        rss_med = statistics.median(rss_vals)
        rss_rng = f"{min(rss_vals):.2f} to {max(rss_vals):.2f}"
        if fp_vals:
            fp_med_s = f"{statistics.median(fp_vals):>13.2f}"
            fp_rng = f"{min(fp_vals):.2f} to {max(fp_vals):.2f}"
        else:
            fp_med_s = f"{'-':>13}"
            fp_rng = "-"
        cpu_med = statistics.median(cpu_vals)
        lines.append(
            f"{name:<14} {info['sha']:<10} {rss_med:>12.2f} {rss_rng:>17} "
            f"{fp_med_s} {fp_rng:>17} {cpu_med:>9.2f}% {len(ok):>3} {errs:>3}"
        )
    return lines


def main(argv):
    ap = argparse.ArgumentParser(description="Measure per-running-idle-lane daemon RSS, footprint, CPU and heap.")
    ap.add_argument("--bin-dir", action="append", required=True, type=parse_named_dir, metavar="NAME:DIR",
                    help="a directory holding frank and frank-daemon; repeatable")
    ap.add_argument("--seed", action="append", default=[], type=parse_named_dir, metavar="NAME:DIR",
                    help="seed folder for NAME's `frank init --seed-from` (default repo assets/); repeatable")
    ap.add_argument("--lanes", default="1,10,50", type=parse_lanes, metavar="1,10,50",
                    help="comma-separated lane counts (default 1,10,50)")
    ap.add_argument("--runs", type=int, default=3, metavar="N", help="interleaved runs per build (default 3)")
    ap.add_argument("--daemon-cwd", default=default_daemon_cwd(), metavar="DIR",
                    help="cwd for frank-daemon (default $LANE_RSS_DAEMON_CWD if it is a directory, else repo root)")
    ap.add_argument("--rules-dir", metavar="DIR",
                    help="copy rule .md files from DIR into each scratch agent's rules/ directory")
    ap.add_argument("--cpu-window", type=float, default=CPU_WINDOW_S, metavar="SECS",
                    help=f"seconds to sample daemon CPU at each level (default {CPU_WINDOW_S})")
    ap.add_argument("--heap", metavar="DIR",
                    help="run one MallocStackLogging=1 pass per build and save vmmap/footprint/heap/malloc_history at first and last level into DIR")
    ap.add_argument("--summary", action="store_true", help="print the per-lane summary table")
    ap.add_argument("--json", metavar="PATH", help="write full results and table as JSON")
    args = ap.parse_args(argv)

    if args.runs < 1:
        print(f"lane-rss: --runs must be >= 1, got {args.runs}", file=sys.stderr)
        return 2

    base_seed = default_seed()
    seeds = {}
    for name, sdir in args.seed:
        if name in seeds:
            print(f"lane-rss: duplicate --seed name {name!r}", file=sys.stderr)
            return 2
        seeds[name] = sdir
    builds = {}
    for name, bdir in args.bin_dir:
        if name in builds:
            print(f"lane-rss: duplicate --bin-dir name {name!r}", file=sys.stderr)
            return 2
        frank_bin = os.path.join(bdir, "frank")
        daemon_bin = os.path.join(bdir, "frank-daemon")
        for b in (frank_bin, daemon_bin):
            if not (os.path.isfile(b) and os.access(b, os.X_OK)):
                print(f"lane-rss: not an executable: {b}", file=sys.stderr)
                return 2
        seed_dir = seeds.get(name) or base_seed
        if not seed_dir or not os.path.isdir(seed_dir):
            print(f"lane-rss: no valid seed dir for {name}; pass --seed {name}:DIR", file=sys.stderr)
            return 2
        try:
            sha, version = binary_sha(frank_bin)
        except (RunError, OSError) as e:
            print(f"lane-rss: {e}", file=sys.stderr)
            return 2
        builds[name] = {"bin_dir": bdir, "seed_dir": seed_dir, "sha": sha, "version": version}

    for name in seeds:
        if name not in builds:
            print(f"lane-rss: --seed names {name!r}, which no --bin-dir names", file=sys.stderr)
            return 2

    if not os.path.isdir(args.daemon_cwd):
        print(f"lane-rss: --daemon-cwd is not a directory: {args.daemon_cwd}", file=sys.stderr)
        return 2
    if args.rules_dir and not os.path.isdir(args.rules_dir):
        print(f"lane-rss: --rules-dir is not a directory: {args.rules_dir}", file=sys.stderr)
        return 2

    results = {name: [] for name in builds}
    for _ in range(args.runs):
        for name, info in builds.items():
            res = run_one(name, info["bin_dir"], info["seed_dir"], args.lanes, args.daemon_cwd,
                          args.cpu_window, rules_dir=args.rules_dir)
            results[name].append(res)

    heap_runs = {}
    if args.heap:
        os.makedirs(args.heap, exist_ok=True)
        for name, info in builds.items():
            tag = f"{name}-{info['sha']}"
            heap_runs[name] = run_one(
                name, info["bin_dir"], info["seed_dir"], args.lanes, args.daemon_cwd,
                cpu_window_s=0.0, heap_dir=args.heap, heap_tag=tag, rules_dir=args.rules_dir,
            )

    table_lines = format_table(builds, results, args.lanes)
    if args.summary:
        for name, info in builds.items():
            print(f"{name}: {info['version']} ({info['bin_dir']})")
        print(f"lanes: {','.join(str(x) for x in args.lanes)}  runs: {args.runs}")
        print("\n".join(table_lines))
        for name, runs in results.items():
            for i, r in enumerate(runs, 1):
                if not r["ok"]:
                    print(f"error {name} run {i}: {r['error']}", file=sys.stderr)
        if args.heap:
            for name, hr in heap_runs.items():
                status = f"{len(hr['heap_files'])} files" if hr["ok"] else f"ERROR: {hr['error']}"
                print(f"heap {name}: {status}")

    if args.json:
        doc = {
            "lanes": args.lanes,
            "runs": args.runs,
            "maxTotal": scratch_max_total(args.lanes),
            "daemon_cwd": args.daemon_cwd,
            "builds": builds,
            "table": table_lines,
            "results": results,
            "heap_runs": heap_runs,
        }
        with open(args.json, "w", encoding="utf-8") as f:
            json.dump(doc, f, indent=2)
            f.write("\n")

    any_err = any(not r["ok"] for runs in results.values() for r in runs)
    return 1 if any_err else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

#!/usr/bin/env bash
# run.sh: every benchmark tier on one frank binary, in one command. Each cell is one metric. A cell prints within noise,
# regressed, improved, WARN, ZEROBASE, BADTOL, NOBASE, MISSING or PENDING against the tier's baseline; PENDING and WARN never fail a run, but a
# PENDING cell whose baseline row exists is MISSING.
#
#   bash tests/bench/run.sh <t0|t1|t2|t3|t2-fast|t2-tbench> [--binary <frank>] [--profile NAME] [--record | --compare [FILE] | --noise-only] [--runs N]
#                           [--aa-pairs N] [--noise-out FILE] [--out DIR] [--check-crate CRATE] [--old-frank DIR]
#   bash tests/bench/run.sh t2-tbench [--record | --compare [FILE]] [--profile NAME] [any argument of tests/bench/tbench41/run.py, --help too]
#   bash tests/bench/run.sh t0 --compare-pair --base BIN --head BIN --profile NAME [--runs N] [--aa-pairs N]
#                           [--fixture DIR] [--base-fixture DIR] [--head-fixture DIR]
#   --binary defaults to target/debug/frank (under CARGO_TARGET_DIR when it is set); the run exits 2 when that file is not executable.
#
# A/A noise (t0 and t3): --record and --compare also time the same binary against itself (see aa_measure below), and a
# change counts only beyond the noise band max(tolerance_pct, 2 x A/A noise). --noise-only runs only that control, prints each
# metric's A/A noise and a suggested tolerance, and writes the same table to --noise-out (default /tmp/bench-noise-TIER.tsv).
# --aa-pairs N sets the A/A pairs (default 3); each pair runs the tier twice, so a t3 pair runs the ramp twice.
#
#   t0  per landing, under 60 s, no model cost: binary size, --version wall and peak RSS, print-turn wall, CPU and peak
#       RSS on the scripted provider (tests/bench/measure.sh does the timing: wall and CPU are the minimum of the runs, peak RSS is the median),
#       first_request_tokens (tests/bench/prompt-tokens.py, no model call: the median of three runs), cargo check wall of --check-crate.
#   t1  hourly: bench-store.py layers in the earlier Frank checkout named by --old-frank (no new code).
#   t2  daily, real model, subscription login: the fast bench on the ten tasks of tests/bench/fb/t2tasks.txt, k 1, one run (tests/bench/fb/t2.sh); needs FB_AUTH_FROM.
#   t2-fast  the fast bench cells (tests/bench/fb/t2fast.sh): k 1 on the fast task bank, 10 in parallel; they need a real model (FB_MODEL_KEY or FB_AUTH_FROM in the environment), about $0.10 per run; not part of t2's daily cells.
#   t2-tbench  Terminal-Bench 4.1 tasks as ordinary Frank jobs: tests/bench/tbench41/run.py, which gets every argument but --record, --compare and --profile (docs/bench.md, Terminal-Bench 4.1 tasks). It runs the ten tasks of tests/bench/tbench41/tasks.tsv, or with T2_TBENCH_FULL=1 (exactly) the 66 of tests/bench/tbench41/tasks-4.1.txt. Without --record or --compare it is that runner and nothing else. With one of them run.sh reads the runner's six cells: tbench41_* under tier t2-tbench41, or tbench41_full_* under tier t2-tbench-full (t2-tbench rows are an older smoke, kept but never compared). The task list is then the tier's own, so --tasks, --first, --try and --cells are refused.
#   t3  on demand: the daemon ramp (tests/bench/ramp/agent-cost-ramp.sh --cells, a scratch daemon per step, steps 0,1,10,50) prints its five cells; with T3_RAMP_10K=1 (exactly) it adds the 10,000-lane step and daemon_ps_10k, PASS when daemon_ps_10k_s (worst of three `daemon ps` calls) is under 1 s, else REGRESS; that cell is never recorded. The Lean pilot and
#       the multi-language edit benchmark are PENDING until each subject exists.
#
# Baseline: tests/bench/baseline.tsv, 12 tab-separated columns: metric, value, unit, direction, tolerance_pct, spread_pct,
# runs, build_sha, machine, tier, date, profile. direction is lower (lower is better), higher (higher is better) or exact (must equal
# the baseline value, e.g. an exit status). Every read checks the header and each row; a bad file exits 2 naming its line.
#
# --record appends every measured cell to the agent data dir's bench.tsv (metric, value, unit, build sha, machine, date, tier):
# $FRANK_CODING_AGENT_DIR or ~/.frank/agent, then /data/bench.tsv, the file tools/regress.py reads
# and rewrites this tier's rows of tests/bench/baseline.tsv. Tolerance: spread = (max - min) / the reported value x 100 over the N runs,
# tolerance = max(5, ceil(2 x spread), ceil(2 x A/A noise)) for t0 and t3; a time metric (unit s) is also at least ceil(3 x tick / the reported value x 100), where tick
# is one unit of the last decimal the value is printed with (measure.sh: wall four decimals, CPU two; t3 ready two). A row is judged at its own value's precision; a row
# with more than two decimals whose tolerance is exactly the old 0.01 s floor has its tolerance derived again by --compare. Record with --runs 10 (the default 5 gives a rougher spread).
# --record exits 2 and writes nothing when a non-exact metric has median 0, or when this tier's baseline has a metric
# this run did not measure, or when no cell was measured.
#
# --record and --compare need --profile NAME, the build profile the cells were measured on; --record writes it as each row's
# profile column. --compare [FILE] (default tests/bench/baseline.tsv) gives each cell a verdict against the baseline row whose
# metric, tier and profile all match, using the direction in that row:
#   exact            PASS when the value equals the baseline, else regressed
#   lower, higher    baseline 0: ZEROBASE; unit s and tolerance_pct/100 x baseline < 3 x tick (from the baseline value's decimals): BADTOL; otherwise the percent
#                    change from baseline is regressed beyond the band on the worse side, improved beyond it on the
#                    better side, else within noise. The band is max(tolerance_pct, 2 x A/A noise) and prints in the band column
#   no baseline row for a measured cell: NOBASE; a baseline row of this tier with no cell in this run: MISSING
# A regressed verdict on a wall-clock cell (`*_wall_s`: print_wall_s, version_wall_s, cargo_check_wall_s, tbench_wall_s) prints as WARN and does not
# fail the run, unless the CPU or RSS cell of the same measurement regressed too (print_cpu_s and print_peak_rss_mib for
# print_wall_s, version_rss_mib for version_wall_s); each WARN prints as `WARN <metric>` after the table.
# Each failing verdict (regressed, ZEROBASE, BADTOL, NOBASE, MISSING) prints as `REGRESS <metric>` (for regressed) or `<VERDICT> <metric>` after the table, then
# `failed: <list>`, and the run exits 1; no failing verdict exits 0. Exit 2 means bad arguments, a bad baseline, a refused
# --record, or --check-crate without SLOT naming the build-slot script.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$here/../.." && pwd)
baseline="$here/baseline.tsv"
store="${FRANK_CODING_AGENT_DIR:-$HOME/.frank/agent}/data/bench.tsv"

die() { echo "run: $*" >&2; exit 2; }

# Every read of the baseline checks its shape; a bad line names the file and line number and exits 2.
validate_baseline() {
  local bad
  [ -f "$1" ] || return 0
  bad=$(awk -F'\t' '
    NR == 1 { if ($0 != "metric\tvalue\tunit\tdirection\ttolerance_pct\tspread_pct\truns\tbuild_sha\tmachine\ttier\tdate\tprofile") { print "line 1: header is not the 12-column header"; exit } ; next }
    NF != 12 { print "line " NR ": " NF " fields, want 12"; exit }
    $4 != "lower" && $4 != "higher" && $4 != "exact" { print "line " NR ": direction " $4 " is not lower, higher or exact"; exit }
    $2 !~ /^[0-9]+(\.[0-9]+)?$/ { print "line " NR ": value " $2 " is not a non-negative number"; exit }
    $5 !~ /^[0-9]+(\.[0-9]+)?$/ { print "line " NR ": tolerance_pct " $5 " is not numeric"; exit }
    $12 !~ /^[A-Za-z0-9._-]+$/ { print "line " NR ": profile " $12 " is not a name of letters, digits, dot, underscore or dash"; exit }
    END { if (NR == 0) print "line 1: file is empty, want the header" }' "$1")
  [ -z "$bad" ] || die "$1: $bad"
}

[ $# -ge 1 ] || die "usage: run.sh <t0|t1|t2|t3|t2-fast|t2-tbench> [--binary <frank>] [--profile NAME] [--record | --compare [FILE]] [--runs N] [--check-crate CRATE] [--old-frank DIR]; run.sh t2-tbench --help lists that tier's arguments"
tier=$1
shift
case $tier in t0|t1|t2|t3|t2-fast|t2-tbench) ;; *) die "unknown tier: $tier (want t0, t1, t2, t3, t2-fast or t2-tbench)" ;; esac

pair=
pair_arg=
pair_conflict=
base_bin= head_bin= base_seed= head_seed= seed=$repo/assets
bin=""
mode=show
cmp_file=$baseline
profile=""
runs=5
aapairs=3
noiseout=
outdir=""
tok_runs=3
crate=""
old=""
# t2-tbench: the arguments that go to tests/bench/tbench41/run.py. Its rows record --repeat, the tries per task, as their runs.
t2args=()
t2own=
if [ "$tier" = t2-tbench ]; then
  runs=1
  if [ "${T2_TBENCH_FULL:-}" = 1 ]; then
    t2args=(--tasks "$(awk '!/^#/ && NF { print $1 }' "$here/tbench41/tasks-4.1.txt" | paste -sd, -)")
  fi
fi
while [ $# -gt 0 ]; do
  if [ "$tier" = t2-tbench ]; then
    case $1 in
      --record|--compare|--profile|--binary) ;;
      *)
        case $1 in
          --tasks|--tasks=*|--first|--first=*|--try|--try=*|--cells|--cells=*) t2own=$1 ;;
          --repeat) runs=${2:-} ;;
          --repeat=*) runs=${1#*=} ;;
        esac
        t2args+=("$1")
        shift
        continue ;;
    esac
  fi
  case $1 in --binary|--out|--noise-out|--record|--compare|--noise-only|--check-crate|--old-frank) pair_conflict=$1 ;; esac
  case $1 in
    --compare-pair) pair=1; shift ;;
    --base|--head|--fixture|--base-fixture|--head-fixture)
      [ $# -ge 2 ] && [ -n "$2" ] && [ "${2#--}" = "$2" ] || die "$1 needs a path"
      pair_arg=$1
      case $1 in
        --base) base_bin=$2 ;;
        --head) head_bin=$2 ;;
        --fixture) seed=$2 ;;
        --base-fixture) base_seed=$2 ;;
        --head-fixture) head_seed=$2 ;;
      esac
      shift 2 ;;
    --binary) [ $# -ge 2 ] || die "--binary needs a path"; bin=$2; shift 2 ;;
    --record) [ "$mode" = show ] || die "--record and --compare cannot be combined"; mode=record; shift ;;
    --compare)
      [ "$mode" = show ] || die "--record and --compare cannot be combined"
      mode=compare
      if [ $# -ge 2 ] && [ "${2#--}" = "$2" ]; then cmp_file=$2; shift; fi
      shift ;;
    --noise-only) [ "$mode" = show ] || die "--noise-only cannot be combined with --record or --compare"; mode=noise; shift ;;
    --aa-pairs) [ $# -ge 2 ] || die "--aa-pairs needs a number"; aapairs=$2; shift 2 ;;
    --noise-out) [ $# -ge 2 ] || die "--noise-out needs a file"; noiseout=$2; shift 2 ;;
    --out) [ $# -ge 2 ] || die "--out needs a directory"; outdir=$2; shift 2 ;;
    --profile) [ $# -ge 2 ] && [ "${2#--}" = "$2" ] || die "--profile needs a name"; profile=$2; shift 2 ;;
    --runs) [ $# -ge 2 ] || die "--runs needs a number"; runs=$2; shift 2 ;;
    --check-crate) [ $# -ge 2 ] || die "--check-crate needs a crate name"; crate=$2; shift 2 ;;
    --old-frank) [ $# -ge 2 ] || die "--old-frank needs the earlier Frank checkout"; old=$2; shift 2 ;;
    *) die "unknown argument: $1" ;;
  esac
done
# Dispatch before binary defaults or baseline reads. Every sample is one fresh scripted print turn.
if [ -n "$pair" ]; then
  [ "$tier" = t0 ] || die "--compare-pair supports only t0"
  [ -z "$pair_conflict" ] || die "--compare-pair cannot be combined with $pair_conflict"
  [ -n "$base_bin" ] && [ -n "$head_bin" ] || die "--compare-pair needs --base BIN and --head BIN"
  [[ $runs =~ ^[0-9]+$ ]] && [ "$runs" -ge 1 ] || die "--runs needs a positive integer"
  [[ $aapairs =~ ^[0-9]+$ ]] && [ "$aapairs" -ge 1 ] || die "--aa-pairs needs a positive integer"
  exec python3 -u - "$repo" "$here" "$profile" "$runs" "$aapairs" "$base_bin" "$head_bin" "${base_seed:-$seed}" "${head_seed:-$seed}" <<'PY'
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import stat
import tempfile
from statistics import median
import subprocess
import sys
from decimal import Decimal

_, repo, here, profile, runs, aa_pairs, base, head, base_seed, head_seed = sys.argv
paths = {"base": base, "head": head}
profiles = ("release", "dist", "debug")
START_TIMEOUT = 30
RUN_TIMEOUT = 120


signals = (signal.SIGTERM, signal.SIGINT, signal.SIGALRM)


def verdict(text, status):
    # Once the result is final, cancellation must not interrupt cleanup or emit another verdict.
    for sig in signals:
        signal.signal(sig, signal.SIG_IGN)
    print(f"verdict: {text}")
    sys.exit(status)


def refuse(reason):
    verdict(f"NOT COMPARABLE {reason}", 2)


def load():
    return " ".join(f"{v:.2f}" for v in os.getloadavg())


def short(text):
    return " ".join(text.split())[-240:]


def child(args, timeout, **kwargs):
    proc = None
    try:
        proc = subprocess.Popen(args, start_new_session=True, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, text=True, errors="replace", **kwargs)
        out, err = proc.communicate(timeout=timeout)
    except BaseException:  # timeout or cancellation: stop the shell's descendants too
        if proc is not None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait()
        raise
    return subprocess.CompletedProcess(args, proc.returncode, out, err)


def fixture(side, source):
    if Path(source).resolve() in scratch.parents:
        refuse(f"other fixture: scratch inside seed: {source}")
    root = scratch / f"seed-{side}"

    def copy_regular(src, dst):
        if not stat.S_ISREG(os.stat(src).st_mode):
            refuse(f"other fixture: special file: {src}")
        shutil.copy2(src, dst)

    # Materialize symlinks as their targets so external files cannot change the pinned workload.
    shutil.copytree(source, root, symlinks=False, copy_function=copy_regular)
    digest = hashlib.sha256()

    def visit(directory):
        for path in sorted(directory.iterdir()):
            digest.update(os.fsencode(path.relative_to(root)) + b"\0")
            mode = path.lstat().st_mode
            if stat.S_ISLNK(mode):
                digest.update(b"link\0" + os.fsencode(os.readlink(path)) + b"\0")
            elif stat.S_ISDIR(mode):
                digest.update(b"dir\0")
                visit(path)
            elif stat.S_ISREG(mode):
                digest.update(b"file\0" + hashlib.sha256(path.read_bytes()).digest())
            else:
                refuse(f"other fixture: special file: {path}")

    visit(root)
    return digest.hexdigest()[:10]


def binary(side):
    return scratch / side / profile / "frank"


def infer(side):
    parent = Path(paths[side]).resolve().parent.name
    declared = parent if parent in profiles else "dist"
    darwin = sys.platform == "darwin"
    cmd = ["otool", "-l"] if darwin else ["file"]
    try:
        result = child([*cmd, binary(side)], START_TIMEOUT)
    except (OSError, subprocess.TimeoutExpired):
        return None
    if result.returncode or not result.stdout.strip():
        return None
    # otool includes the inspected path (possibly .../debug/frank) in its header.
    info = result.stdout.replace(str(binary(side)), "").lower()
    debug = ("__debug" in info or "__dwarf" in info) if darwin else "with debug_info" in info
    if debug:
        return "debug"
    # A macOS line-tables-only debug build links no __DWARF segment (checked on target/debug/frank), so a clean
    # inspection cannot refute the path's own label; only a failed inspection is unknown.
    return declared


def preflight():
    print(f"host: {socket.gethostname()} cores={os.cpu_count()} load={load()}")
    if profile not in profiles:
        print(f"profile: {profile}")
        refuse(f"other profile: unknown --profile {profile} (want release, dist or debug)")
    for seed in (base_seed, head_seed):
        if not Path(seed).is_dir():
            print(f"fixture: {seed}")
            refuse(f"other fixture: no fixture directory: {seed}")

    sources = {side: Path(path).resolve() for side, path in paths.items()}
    if sources["base"].samefile(sources["head"]):
        refuse(f"the same file on both sides: {sources['base']}")
    for side, source in sources.items():
        if not source.is_file():
            refuse(f"a run failed: {side} did not start (not a file: {source})")
        binary(side).parent.mkdir(parents=True)
        shutil.copy2(source, binary(side))
    left = fixture("base", base_seed)
    right = fixture("head", head_seed)
    errors = []
    for side, path in paths.items():
        try:
            result = child(["bash", f"{repo}/tools/verify-kit.sh", "build-id", binary(side)], START_TIMEOUT)
        except subprocess.TimeoutExpired:
            refuse(f"a run failed: {side} did not start (timed out after {START_TIMEOUT}s)")
        build = result.stdout.strip()
        if result.returncode or not build:
            reason = short(result.stderr or result.stdout) or "no build id"
            errors.append(f"{side} did not start ({reason})")
            build = "unavailable"
        print(f"{side}: {path} build={build}")
    pa, pb = infer("base"), infer("head")
    observed = pa if pa and pa == pb else f"base={pa or 'unknown'} head={pb or 'unknown'}"
    print(f"profile: {observed}" + (f" (requested {profile})" if observed != profile else ""))
    print(f"fixture: t0-print@{left} seed: {base_seed}")
    if errors:
        refuse(f"a run failed: {errors[0]}")
    if pa != pb or not (pa == profile or (profile == "release" and pa == "dist")):
        refuse(f"other profile: base={pa or 'unknown'} head={pb or 'unknown'} requested={profile}")
    if left != right:
        refuse(f"other fixture: base={left} head={right}")


def work(label, output):
    messages = []
    completed = False
    last_stop = None
    for line in output.read_bytes().splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if not isinstance(event, dict):
            continue
        update = event.get("event")
        if event.get("type") == "error" or (isinstance(update, dict) and update.get("type") == "error"):
            refuse(f"a run failed: {label}: error event")
        msg = event.get("message")
        batch = event.get("messages", [])
        if not isinstance(batch, list):
            refuse(f"a run failed: {label}: invalid messages")
        for item in (event, update, msg, *batch):
            if isinstance(item, dict):
                reason = item.get("stopReason")
                if reason in ("aborted", "error", "cancelled", "canceled", "length", "refusal"):
                    refuse(f"a run failed: {label}: stopReason={reason}")
                if reason is not None and reason != "pending":
                    last_stop = reason
        if not isinstance(msg, dict) or msg.get("role") not in ("user", "assistant"):
            continue
        text = msg.get("content")
        if isinstance(text, list):
            text = "".join(block["text"] for block in text if isinstance(block, dict)
                           and block.get("type") == "text" and isinstance(block.get("text"), str))
        if isinstance(text, str) and text.strip():
            if msg["role"] == "assistant" and msg.get("stopReason") == "stop":
                completed = True
            messages.append((msg["role"], text))
    if not completed or last_stop != "stop":
        refuse(f"a run failed: {label}: no completed assistant message with stopReason=stop")
    return hashlib.sha256(json.dumps(messages).encode()).hexdigest()[:8]


def measure(side, index=None, expected=None):
    label = f"{side} print turn" if index is None else f"{side}/{index}"
    output = scratch / f"{side}-{index or 'probe'}.out"
    env = os.environ.copy()
    env["FRANK_BENCH_SEED_DIR"] = str(scratch / ("seed-base" if side == "base" else "seed-head"))
    env["FRANK_BENCH_OUT"] = str(output)
    env["FRANK_BENCH_PRECISE"] = "1"
    try:
        result = child(["bash", f"{here}/measure.sh", binary(side), "--runs", "1"], RUN_TIMEOUT, env=env)
    except subprocess.TimeoutExpired:
        refuse(f"a run failed: {label} timed out after {RUN_TIMEOUT}s")
    samples = re.findall(r"^1\t(\d+\.\d+\t\d+\.\d+\t\d+\.\d+)$", result.stdout, re.M)
    if result.returncode or len(samples) != 1:
        reason = short(result.stderr)
        if result.returncode:
            refuse(f"a run failed: {label} exited {result.returncode}: {reason or 'no stderr'}")
        refuse(f"a run failed: {label}: {reason or 'missing or invalid sample'}")
    actual = work(label, output)
    if index is None:
        return actual
    if actual != expected:
        refuse(f"a run failed: {label}: output differs: probe={expected} run={actual}")
    return samples[0]


def collect():
    for side in ("aa-a", "aa-b"):
        binary(side).parent.mkdir(parents=True)
        shutil.copy2(binary("head"), binary(side))
    left, right = measure("base"), measure("head")
    if left != right:
        refuse(f"output differs: base={left} head={right}")
    print(f"work check: base ok head ok, output matches ({left})")
    with (scratch / "samples.tsv").open("w") as rows:
        for first, second, count in [("base", "head", runs), ("aa-a", "aa-b", aa_pairs)]:
            for i in range(1, int(count) + 1):
                for side in ((first, second) if i % 2 else (second, first)):
                    expected = left if side == "base" else right
                    print(i, side, measure(side, i, expected), sep="\t", file=rows)
    print(f"load after: {load()}")


def score():
    # Each side's rows are in increasing pair order even when the second side ran first.
    data = {name: [] for name in ("base", "head", "aa-a", "aa-b")}
    for row in (scratch / "samples.tsv").read_text().splitlines():
        _, side, *values = row.split()
        data[side].append(list(map(Decimal, values)))
    metrics = [("wall_s", "s"), ("cpu_s", "s"), ("rss_mib", "MiB")]
    print(f"{'metric':<9} side {'n':>4} {'median':>11} {'min':>11} {'max':>11} unit")
    improved, worse, differences = [], [], []
    for col, (metric, unit) in enumerate(metrics):
        values = {name: [row[col] for row in rows] for name, rows in data.items()}
        for side in paths:
            v = values[side]
            print(f"{metric:<9} {side} {len(v):4} {median(v):11.5f} {min(v):11.5f} {max(v):11.5f} {unit}")
        delta = median(h - b for b, h in zip(values["base"], values["head"]))
        center = median(values["base"])
        pct = delta * 100 / center if center else (Decimal('Infinity') if delta > 0 else Decimal(0))
        noise = median(abs(a-b) * 200 / (a+b) if a+b else Decimal(0)
                       for a, b in zip(values["aa-a"], values["aa-b"]))
        band = max(Decimal(5), 2 * noise)
        differences.append(f"{metric:<9} {delta:+11.5f} {pct:+8.1f}% {band:7.1f}% {noise:9.1f}%")
        if pct >= band:
            worse.append(f"{metric} {pct:+.1f}%")
        elif pct <= -band:
            improved.append(f"{metric} {pct:+.1f}%")
    print(f"paired difference (head - base), A/A pairs: {aa_pairs}")
    print(f"{'metric':<9} {'delta':>11} {'pct':>9} {'band':>8} {'A/A noise':>10}")
    print(*differences, sep="\n")
    if worse:
        verdict(f"WORSE ({', '.join(worse)})", 1)
    if improved:
        verdict(f"IMPROVED ({', '.join(improved)})", 0)
    verdict("WITHIN NOISE (all metrics within band)", 0)


def cancel(signum, frame):
    refuse(f"a run failed: interrupted by {signal.Signals(signum).name}")


for sig in signals:
    signal.signal(sig, cancel)
for name in list(os.environ):
    if name.startswith(("FRANK_SCRIPTED_", "FRANK_BENCH_")):
        os.environ.pop(name)

scratch = None
try:
    try:
        scratch = Path(tempfile.mkdtemp(prefix="frank-pair.")).resolve()
        os.environ["TMPDIR"] = str(scratch)  # include child scratch in cleanup
        preflight()
        collect()
        score()
    except OSError as error:
        refuse(f"a run failed: {short(str(error))}")
finally:
    if scratch is not None:
        for directory, dirs, _ in os.walk(scratch):
            for name in [directory, *(os.path.join(directory, d) for d in dirs)]:
                try:
                    os.chmod(name, 0o700)
                except OSError:
                    pass
        shutil.rmtree(scratch, ignore_errors=True)
PY
fi
[ -z "$pair_arg" ] || die "$pair_arg needs --compare-pair"
# Without --binary the run measures the repo's debug build, under CARGO_TARGET_DIR when it is set (a relative value is taken under the repo root).
if [ -z "$bin" ]; then
  target=${CARGO_TARGET_DIR:-target}
  case $target in /*) ;; *) target=$repo/$target ;; esac
  bin=$target/debug/frank
fi
# A t2-tbench run that is neither recorded nor compared is the runner itself, its --help and --list too.
if [ "$tier" = t2-tbench ]; then
  if [ "$mode" = show ]; then exec python3 "$here/tbench41/run.py" --binary "$bin" ${t2args[@]+"${t2args[@]}"}; fi
  [ -z "$t2own" ] || die "--$mode runs the tier's own task list and reads its cells itself: drop $t2own"
fi
[ -x "$bin" ] || die "not an executable: $bin"
bin=$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")
case $runs in ''|*[!0-9]*) die "--runs takes a whole number, got: $runs" ;; esac
[ "$runs" -ge 1 ] || die "--runs must be at least 1"
if [ "$mode" = noise ]; then
  case $tier in t0|t3) ;; *) die "--noise-only measures t0 and t3, the tiers the A/A control covers; $tier is not one" ;; esac
  noiseout=${noiseout:-${TMPDIR:-/tmp}/bench-noise-$tier.tsv}
fi
case $aapairs in ''|*[!0-9]*) die "--aa-pairs takes a whole number, got: $aapairs" ;; esac
[ "$aapairs" -ge 1 ] || die "--aa-pairs must be at least 1"
if [ "$mode" = record ] || [ "$mode" = compare ]; then
  [ -n "$profile" ] || die "--$mode needs --profile NAME, the build profile the cells are measured on"
  case $profile in *[!A-Za-z0-9._-]*) die "--profile takes letters, digits, dot, underscore or dash, got: $profile" ;; esac
fi
case $mode in
  compare) [ -f "$cmp_file" ] || die "no baseline file: $cmp_file"; validate_baseline "$cmp_file" ;;
  record) validate_baseline "$baseline" ;;
esac

# --record appends 7-column rows, so it refuses a store that already has another header (the 18-column bench-store rows)
# before it measures anything: bench-store.py append_rows refuses the same mismatch.
if [ "$mode" = record ] && [ -s "$store" ]; then
  if [ "$(head -1 "$store")" != "$(printf 'metric\tvalue\tunit\tbuild_sha\tmachine\tdate\ttier')" ]; then
    die "record refused: $store has another header ($(head -1 "$store" | awk -F'\t' '{ print NF }') columns), not run.sh's 7-column metric/value/unit/build_sha/machine/date/tier; nothing was appended"
  fi
fi

machine=$(hostname -s)
today=$(date -u +%Y-%m-%d)
build_sha=unknown
CELLS=""

# A cell is one line: metric, value, unit, spread in percent (0 when the metric has one value), direction (lower, higher
# or exact), note. A pending cell has no direction.
cell() { CELLS+="$1"$'\t'"$2"$'\t'"$3"$'\t'"$4"$'\t'"$5"$'\t'"-"$'\n'; }
pending() { CELLS+="$1"$'\t'"PENDING"$'\t'"$2"$'\t'"-"$'\t'"-"$'\t'"$3"$'\n'; }

# One measure.sh output in, one tab line out: size, sha, then the estimate's wall, CPU and RSS, then each one's spread in percent.
summarise() {
  printf '%s\n' "$1" | awk -F'\t' '
    function spread(a, m,   i, lo, hi) {
      lo = hi = a[1]
      for (i = 2; i <= n; i++) { if (a[i] < lo) lo = a[i]; if (a[i] > hi) hi = a[i] }
      return m > 0 ? (hi - lo) / m * 100 : 0
    }
    NR == 2 { size = $2; sha = $3 }
    /^[0-9]+\t/ { n++; w[n] = $2; c[n] = $3; r[n] = $4 }
    /^estimate\t/ { mw = $2; mc = $3; mr = $4 }
    END { printf "%s\t%s\t%s\t%s\t%s\t%.1f\t%.1f\t%.1f\n", size, sha, mw, mc, mr, spread(w, mw), spread(c, mc), spread(r, mr) }'
}

t0_cells() {
  local pout vout p v size pw pc pr pws pcs prs vw vr vws vrs t_start t_end
  if [ -n "$crate" ]; then
    SLOT=${SLOT:-"$repo/tools/build-slot.sh"}
    [ -x "$SLOT" ] || die "--check-crate needs SLOT set to an executable build-slot script, the queue every cargo build goes through (default tools/build-slot.sh in this repo); set SLOT or drop --check-crate (cargo_check_wall_s stays PENDING)"
    SLOT=$(cd "$(dirname "$SLOT")" && pwd)/$(basename "$SLOT")
  fi
  # --out forwards only to the print-turn measure (not --version, whose sha/date key would clobber it).
  extra=(); [ -n "$outdir" ] && extra=(--record-dir "$outdir")
  pout=$(bash "$here/measure.sh" "$bin" --runs "$runs" ${extra[@]+"${extra[@]}"} ) || die "measure.sh failed on the print turn: $pout"
  vout=$(FRANK_BENCH_CMD=--version bash "$here/measure.sh" "$bin" --runs "$runs") || die "measure.sh failed on --version: $vout"
  p=$(summarise "$pout")
  v=$(summarise "$vout")
  IFS=$'\t' read -r size build_sha pw pc pr pws pcs prs <<< "$p"
  IFS=$'\t' read -r _ _ vw _ vr vws _ vrs <<< "$v"
  cell binary_size_mb "$size" MB 0 lower
  cell version_wall_s "$vw" s "$vws" lower
  cell version_rss_mib "$vr" MiB "$vrs" lower
  cell print_wall_s "$pw" s "$pws" lower
  cell print_cpu_s "$pc" s "$pcs" lower
  cell print_peak_rss_mib "$pr" MiB "$prs" lower
  # The first request's input tokens: prompt-tokens.py captures one print turn's request from a local server (no model call) and
  # counts its four buckets. Its count moves a little between runs (a temp path sits in the prompt), so three runs: the median
  # is the value, and the spread over the three sets the tolerance like the other cells.
  ptoks=""
  for _ in $(seq "$tok_runs"); do
    ptok_out=$(python3 "$here/prompt-tokens.py" --binary "$bin" --json) || die "prompt-tokens.py failed: $ptok_out"
    ptoks+=$(printf '%s' "$ptok_out" | python3 -c 'import json, sys; r = json.load(sys.stdin); print(sum(r[k]["tokens"] for k in ("core_instructions", "tool_schemas", "tools_inventory", "runtime_context")))')$'\n'
  done
  IFS=$'\t' read -r ftok fspread <<< "$(printf '%s' "$ptoks" | sed '/^$/d' | sort -n | awk '{ a[++n] = $1 } END { m = a[int((n + 1) / 2)]; printf "%d\t%.1f\n", m, (a[n] - a[1]) / m * 100 }')"
  cell first_request_tokens "$ftok" tokens "$fspread" lower
  if [ -n "$crate" ]; then
    t_start=$(python3 -c 'import time; print(time.time())')
    (cd "$repo" && "$SLOT" "bench-$crate" cargo check -p "$crate" >/dev/null) || die "cargo check -p $crate failed"
    t_end=$(python3 -c 'import time; print(time.time())')
    cell cargo_check_wall_s "$(awk -v a="$t_start" -v b="$t_end" 'BEGIN { printf "%.2f", b - a }')" s 0 lower
  else
    pending cargo_check_wall_s s "no --check-crate given"
  fi
}

t1_cells() {
  local scr rc
  if [ -z "$old" ]; then pending layers_exit exit "no --old-frank DIR given"; return; fi
  if ! python3 "$old/tools/bench-store.py" layers --help >/dev/null 2>&1; then
    pending layers_exit exit "$old/tools/bench-store.py has no layers subcommand"
    return
  fi
  scr=$(mktemp -d "${TMPDIR:-/tmp}/bench-t1.XXXXXX")
  set +e
  python3 "$old/tools/bench-store.py" layers --agent-dir "$scr" >/dev/null 2>&1
  rc=$?
  set -e
  rm -rf "$scr"
  cell layers_exit "$rc" exit 0 exact
}

t2_cells() {
  . "$here/fb/t2.sh"
  t2fb_cells
}

# t2-tbench under --record or --compare: tests/bench/tbench41/run.py runs the tier's task list and writes the six cells.
t2tbench_cells() {
  local cells rc=0
  # The ten-task smoke takes tier t2-tbench41, not t2-tbench: those rows were measured on other tasks. The 66-task list takes
  # its own tier, because --compare reports MISSING for a baseline row of its tier that the run did not measure, and --record
  # replaces every row of its tier.
  if [ "${T2_TBENCH_FULL:-}" = 1 ]; then tier=t2-tbench-full; else tier=t2-tbench41; fi
  build_sha=$("$bin" --version | awk -F'[()]' 'NF > 1 && !s { s = $2 } END { print s }')
  build_sha=${build_sha:-unknown}
  cells=$(mktemp "${TMPDIR:-/tmp}/bench-t2-tbench.XXXXXX")
  python3 "$here/tbench41/run.py" --binary "$bin" ${t2args[@]+"${t2args[@]}"} --cells "$cells" || rc=$?
  # Exit 1 is a finished run with an infra error, which tbench41_infra_errors counts. A run that was refused or cut off
  # writes no cells.
  if [ "$rc" -gt 1 ] || [ ! -s "$cells" ]; then
    rm -f "$cells"
    die "tests/bench/tbench41/run.py exited $rc without a finished run: nothing is compared or recorded"
  fi
  CELLS+=$(cat "$cells")$'\n'
  rm -f "$cells"
}

t3_cells() {
  local out rc root line ps10k
  # The ramp accepts a root under its gettempdir on Linux (TMPDIR, TEMP, then TMP) and under the literal /tmp on macOS.
  if [ "$(uname -s)" = Linux ]; then tdir=$(python3 -c 'import tempfile; print(tempfile.gettempdir())'); else tdir=/tmp; fi
  root=$(mktemp -d "$tdir/bench-t3.XXXXXX")
  build_sha=$("$bin" --version 2>/dev/null | awk -F'[()]' 'NF > 1 && !s { s = $2 } END { print s }') || true
  build_sha=${build_sha:-unknown}
  set +e
  out=$(bash "$here/ramp/agent-cost-ramp.sh" --cells --binary "$bin" --runs "$runs" --root "$root" --steps 0,1,10,50)
  rc=$?
  set -e
  if [ "$rc" -ne 0 ]; then echo "run: agent-cost-ramp.sh exited $rc; its artifacts are in $root" >&2; exit 1; fi
  rm -rf "$root"
  while IFS= read -r line; do CELLS+="$line"$'\n'; done <<< "$out"
  # The 10,000-lane step is opt-in: T3_RAMP_10K=1 exactly. It runs with --hold provider, since the default tool
  # hold needs a process per lane, which exhausts a Mac's per-user process limit near 1,000 lanes. Its cell is a
  # forced PASS or REGRESS that --record never writes: a recorded baseline row would make later runs refuse.
  if [ "${T3_RAMP_10K:-}" = 1 ]; then
    set +e
    root=$(mktemp -d "$tdir/bench-t3.XXXXXX")
    out=$(bash "$here/ramp/agent-cost-ramp.sh" --cells --binary "$bin" --runs "$runs" --root "$root" --hold provider --hurt-status-s 30 --steps 0,10000)
    rc=$?
    set -e
    if [ "$rc" -ne 0 ]; then echo "run: agent-cost-ramp.sh 10000 step exited $rc; its artifacts are in $root" >&2; exit 1; fi
    rm -rf "$root"
    ps10k=$(awk -F'\t' '$1 == "daemon_ps_10k_s" { print $2 }' <<< "$out")
    if [ -n "$ps10k" ]; then
      CELLS+="daemon_ps_10k"$'\t'"$ps10k"$'\t'"s"$'\t'"-"$'\t'"lower"$'\t'"-"$'\t'"$(awk -v v="$ps10k" 'BEGIN { print (v < 1) ? "PASS" : "REGRESS" }')"$'\n'
    else
      pending daemon_ps_10k lanes "the 10,000-lane step gave no daemon_ps_10k_s (no ok repeat)"
    fi
  else
    pending daemon_ps_10k lanes "the 10,000-lane step is off: set T3_RAMP_10K=1"
  fi
  pending lean_pilot_pass lanes "the Lean pilot (LeanPilot lane-example) is not in this tree"
  pending multilang_edit_pass tasks "run.sh has no multi-language edit benchmark wiring yet (bench-store.py import takes a folder of trial TSVs)"
}

# A/A control, t0 and t3 only: the same binary timed against itself. Each pair runs this tier twice, the first run on the
# binary and the second on a hard link to it beside the binary (a symlink would hide the sibling frank-daemon from the
# child), the order alternating by pair so load drift lands on both sides. The children run with
# T3_RAMP_10K unset, so the 10,000-lane step never runs inside the control. A metric's noise is the median over the pairs of
# |A - A'| / mean(A, A') x 100, kept in AA as metric, aa_pct, pairs, mean value, unit, one value as printed. A metric the control does not time (no
# numeric value on both sides) has no row, so its noise reads 0.
aa_measure() {
  local dir i first second link
  dir=$(mktemp -d "${TMPDIR:-/tmp}/bench-aa.XXXXXX")
  link="$(dirname "$bin")/.frank-aa.$$"
  trap 'rm -f "$link"' EXIT
  ln "$bin" "$link"
  : > "$dir/diffs.tsv"
  for i in $(seq "$aapairs"); do
    if [ $((i % 2)) = 1 ]; then first=$bin; second=$link; else first=$link; second=$bin; fi
    T3_RAMP_10K= BENCH_CELLS_OUT="$dir/p$i.1" bash "$here/run.sh" "$tier" --binary "$first" --runs "$runs" >/dev/null 2>"$dir/p$i.1.err" || { cat "$dir/p$i.1.err" >&2; die "A/A pair $i failed on its first run"; }
    T3_RAMP_10K= BENCH_CELLS_OUT="$dir/p$i.2" bash "$here/run.sh" "$tier" --binary "$second" --runs "$runs" >/dev/null 2>"$dir/p$i.2.err" || { cat "$dir/p$i.2.err" >&2; die "A/A pair $i failed on its second run"; }
    awk -F'\t' '
      FNR == NR { if ($2 ~ /^[0-9]+(\.[0-9]+)?$/) a[$1] = $2; next }
      ($1 in a) && $2 ~ /^[0-9]+(\.[0-9]+)?$/ { m = (a[$1] + $2) / 2; d = a[$1] - $2; if (d < 0) d = -d; if (m > 0) printf "%s\t%.4f\t%.6f\t%s\t%s\n", $1, d / m * 100, m, $3, $2 }' "$dir/p$i.1" "$dir/p$i.2" >> "$dir/diffs.tsv"
  done
  AA=$(sort -t$'\t' -k1,1 -k2,2g "$dir/diffs.tsv" | awk -F'\t' '
    function flush(   med) { if (cur == "") return; med = (n % 2) ? v[(n + 1) / 2] : (v[n / 2] + v[n / 2 + 1]) / 2; printf "%s\t%.2f\t%d\t%.6f\t%s\t%s\n", cur, med, n, s / n, u, w }
    $1 != cur { flush(); cur = $1; n = 0; s = 0; u = $4; w = $5 }
    { v[++n] = $2 + 0; s += $3 }
    END { flush() }')
  rm -rf "$dir"
  rm -f "$link"
  trap - EXIT
}

# The A/A noise (percent) of a metric from AA, 0 when the control did not time it.
aa_of() { local v; v=$(awk -F'\t' -v m="$1" '$1 == m { print $2; exit }' <<< "$AA"); echo "${v:-0}"; }

# The tolerance a cell earns: max(5, ceil(2 x spread), ceil(2 x A/A noise)), and for a time unit at least the tick floor
# ceil(3 x tick / value x 100), tick from the decimals of the value as printed (argument 5 when the value itself is a mean).
# spread is 0 for --noise-only, which has no run spread.
tol_for() {
  awk -v s="$1" -v a="$2" -v v="$3" -v u="$4" -v p="${5:-$3}" 'BEGIN {
    n = int(2 * s); if (n < 2 * s) n++
    x = int(2 * a); if (x < 2 * a) x++
    if (x > n) n = x
    if (n < 5) n = 5
    if (u == "s" && v > 0) { d = index(p, "."); tick = d ? 10 ^ -(length(p) - d) : 1; q = 3 * tick / v * 100 - 1e-9; f = int(q); if (f < q) f++; if (n < f) n = f }
    print n }'
}

if [ "$mode" != noise ]; then
  case $tier in
    t0) t0_cells ;;
    t1) t1_cells ;;
    t2) t2_cells ;;
    t2-tbench) t2tbench_cells ;;
    t2-fast) . "$here/fb/t2fast.sh"; t2fast_cells ;;
    t3) t3_cells ;;
  esac
fi

# An A/A child (BENCH_CELLS_OUT set by aa_measure) hands its cells back and stops.
if [ -n "${BENCH_CELLS_OUT:-}" ]; then printf '%s' "$CELLS" > "$BENCH_CELLS_OUT"; exit 0; fi

# The control runs for every compare, record and noise run on the two tiers that cost no model call.
AA=""
if [ "$mode" != show ] && { [ "$tier" = t0 ] || [ "$tier" = t3 ]; }; then aa_measure; fi

if [ "$mode" = noise ]; then
  load=$(uptime | awk -F'averages?: ' '{ split($2, l, /[ ,]+/); print l[1] }')
  cores=$(sysctl -n hw.ncpu 2>/dev/null || nproc)
  printf 'A/A noise, %s, %s runs x %s pairs, load1 %s on %s cores (the noise is the median |A-A'"'"'| as a percent of the mean)\n' "$tier" "$runs" "$aapairs" "$load" "$cores"
  printf '%-28s %-8s %-10s %-6s %-12s %s\n' metric unit noise% pairs tol% suggested%
  printf 'metric\tunit\ttier\tmachine\tload1\tcores\taa_pct\tpairs\tmean_value\tcurrent_tol\tsuggested_tol\n' > "$noiseout"
  while IFS=$'\t' read -r metric pct n mean unit printed; do
    [ -n "$metric" ] || continue
    cur=$(awk -F'\t' -v m="$metric" -v t="$tier" -v p="$profile" 'NR > 1 && $1 == m && $10 == t && (p == "" || $12 == p) { print $5; exit }' "$baseline")
    sug=$(tol_for 0 "$pct" "$mean" "$unit" "$printed")
    cur=${cur:--}
    printf '%-28s %-8s %-10s %-6s %-12s %s\n' "$metric" "$unit" "$pct" "$n" "$cur" "$sug"
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$metric" "$unit" "$tier" "$machine" "$load" "$cores" "$pct" "$n" "$mean" "$cur" "$sug" >> "$noiseout"
  done <<< "$AA"
  echo "wrote $noiseout"
  exit 0
fi

# --record refuses before it writes anything: a non-exact metric with median 0, or a baseline row of this tier that this run
# did not measure (its cell is PENDING or absent).
record_checks() {
  local metric value unit spread dir note measured bm
  measured=" "
  while IFS=$'\t' read -r metric value unit spread dir note; do
    [ -n "$metric" ] || continue
    if [ "$value" = PENDING ]; then continue; fi
    measured="$measured$metric "
    if [ "$dir" != exact ] && [ "$(awk -v v="$value" 'BEGIN { print (v + 0 == 0) ? 1 : 0 }')" = 1 ]; then
      echo "record refused: $metric has median 0, so its tolerance cannot be set" >&2
      exit 2
    fi
  done <<< "$CELLS"
  [ "$measured" != " " ] || { echo "record refused: no cell was measured, so there is nothing to record" >&2; exit 2; }
  while IFS= read -r bm; do
    [ -n "$bm" ] || continue
    case $measured in
      *" $bm "*) ;;
      *) echo "record refused: $bm has a baseline row in $tier but this run did not measure it" >&2; exit 2 ;;
    esac
  done <<< "$(awk -F'\t' -v t="$tier" 'NR > 1 && $10 == t { print $1 }' "$baseline" 2>/dev/null)"
}

if [ "$mode" = record ]; then record_checks; fi

failed=""
warned=""
regs=" "
table=""
names=" "
brows=""
while IFS=$'\t' read -r metric value unit spread dir note forced; do
  [ -n "$metric" ] || continue
  [ "$value" = PENDING ] || names="$names$metric "
  base="-"; tol="-"; band="-"; verdict="-"
  if [ "$value" = PENDING ]; then
    verdict="PENDING ($note)"
  elif [ "$mode" = compare ]; then
    bl=$(awk -F'\t' -v m="$metric" -v t="$tier" -v p="$profile" 'NR > 1 && $1 == m && $10 == t && $12 == p { print $2 "\t" $4 "\t" $5 "\t" $6; exit }' "$cmp_file")
    if [ -z "$bl" ]; then
      verdict=NOBASE
    else
      IFS=$'\t' read -r base bdir tol bspread <<< "$bl"
      # A row with more than two decimals may carry the floor of the old fixed 0.01 s tick: derive its tolerance again.
      if [ "$unit" = s ]; then
        case $base in
          *.???*)
            if awk -v b="$base" -v t="$tol" 'BEGIN { if (b <= 0) exit 1; q = 3 * 0.01 / b * 100; f = int(q); if (f < q) f++; exit !(t == f) }'; then
              tol=$(tol_for "$bspread" "$(aa_of "$metric")" "$base" "$unit")
            fi ;;
        esac
      fi
      IFS=$'\t' read -r verdict band <<< "$(awk -v c="$value" -v b="$base" -v d="$bdir" -v t="$tol" -v a="$(aa_of "$metric")" -v u="$unit" 'BEGIN {
        if (d == "exact") { print ((c == b) ? "PASS" : "regressed") "\t-"; exit }
        if (b == 0) { print "ZEROBASE\t-"; exit }
        x = index(b, "."); tick = x ? 10 ^ -(length(b) - x) : 1
        if (u == "s" && t / 100 * b < 3 * tick - 1e-12) { print "BADTOL\t-"; exit }
        band = 2 * a; if (t + 0 > band) band = t + 0
        p = (c - b) / b * 100
        if (d == "lower") v = (p > band + 1e-9) ? "regressed" : (p < -band - 1e-9) ? "improved" : "within noise"
        else v = (p < -band - 1e-9) ? "regressed" : (p > band + 1e-9) ? "improved" : "within noise"
        printf "%s\t%.1f\n", v, band }')"
    fi
  fi
  if [ "$mode" = record ] && [ "$value" != PENDING ] && [ -z "$forced" ]; then
    tol_new=$(tol_for "$spread" "$(aa_of "$metric")" "$value" "$unit")
    cell_runs=$runs
    if [ "$metric" = first_request_tokens ]; then cell_runs=$tok_runs; fi
    brows+="$metric"$'\t'"$value"$'\t'"$unit"$'\t'"$dir"$'\t'"$tol_new"$'\t'"$spread"$'\t'"$cell_runs"$'\t'"$build_sha"$'\t'"$machine"$'\t'"$tier"$'\t'"$today"$'\t'"$profile"$'\n'
  fi
  if [ -n "$forced" ]; then
    case $forced in REGRESS) verdict=regressed ;; *) verdict=$forced ;; esac
  fi
  if [ "$verdict" = regressed ]; then regs="$regs$metric "; fi
  table+="$metric"$'\t'"$value"$'\t'"$unit"$'\t'"$base"$'\t'"$tol"$'\t'"$band"$'\t'"$verdict"$'\n'
done <<< "$CELLS"

if [ "$mode" = compare ]; then
  while IFS=$'\t' read -r bm bv bu; do
    [ -n "$bm" ] || continue
    case $names in
      *" $bm "*) ;;
      *) table+="$bm"$'\t'"-"$'\t'"$bu"$'\t'"$bv"$'\t'"-"$'\t'"-"$'\t'MISSING$'\n' ;;
    esac
  done <<< "$(awk -F'\t' -v t="$tier" -v p="$profile" 'NR > 1 && $10 == t && $12 == p { print $1 "\t" $2 "\t" $3 }' "$cmp_file")"
fi

# Every row prints here. A REGRESS on a wall-clock cell (`*_wall_s`) is WARN, not a failure, unless the CPU or RSS cell of the
# same measurement regressed too: wall time on a shared machine follows its load, CPU time and RSS do not.
failed=""
printf '%-28s %-12s %-6s %-12s %-10s %-10s %s\n' metric value unit baseline "tol%" "band%" verdict
while IFS=$'\t' read -r metric value unit base tol band verdict; do
  [ -n "$metric" ] || continue
  if [ "$verdict" = regressed ]; then
    case $metric in
      *_wall_s)
        same=""
        case $metric in
          print_wall_s) same="print_cpu_s print_peak_rss_mib" ;;
          version_wall_s) same="version_rss_mib" ;;
        esac
        held=0
        for m in $same; do case $regs in *" $m "*) held=1 ;; esac; done
        if [ "$held" = 0 ]; then verdict=WARN; warned="${warned}WARN $metric"$'\n'; fi
        ;;
    esac
  fi
  case $verdict in
    regressed) failed="${failed}REGRESS $metric"$'\n' ;;
    ZEROBASE|BADTOL|NOBASE|MISSING) failed="$failed$verdict $metric"$'\n' ;;
  esac
  printf '%-28s %-12s %-6s %-12s %-10s %-10s %s\n' "$metric" "$value" "$unit" "$base" "$tol" "$band" "$verdict"
done <<< "$table"
printf '%s' "$warned"

if [ "$mode" = record ]; then
  mkdir -p "$(dirname "$store")"
  [ -f "$store" ] || printf 'metric\tvalue\tunit\tbuild_sha\tmachine\tdate\ttier\n' > "$store"
  printf '%s' "$brows" | awk -F'\t' -v OFS='\t' '{ print $1, $2, $3, $8, $9, $11, $10 }' >> "$store"
  {
    printf 'metric\tvalue\tunit\tdirection\ttolerance_pct\tspread_pct\truns\tbuild_sha\tmachine\ttier\tdate\tprofile\n'
    if [ -f "$baseline" ]; then awk -F'\t' -v t="$tier" 'NR > 1 && $10 != t' "$baseline"; fi
    printf '%s' "$brows"
  } > "$baseline.new"
  mv "$baseline.new" "$baseline"
  echo "recorded: $store and $baseline ($tier, $build_sha, $machine, $today)"
fi

if [ -n "$failed" ]; then
  printf '%s' "$failed"
  printf '%s' "$failed" | awk 'NF { s = s (s == "" ? "" : ", ") $1 " " $2 } END { print "failed: " s }'
  exit 1
fi

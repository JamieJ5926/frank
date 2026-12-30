#!/usr/bin/env bash
# measure.sh: binary size, `frank --version` sha, and wall seconds, CPU seconds and peak RSS of a print-mode turn,
# over N runs: wall and CPU are the minimum over the runs, peak RSS is the median, and size is the file size. The minimum
# is the least load-sensitive estimate of the cost of the work on a shared machine; RSS and size are not load-sensitive.
# Needs bash, awk and python3 (stdlib only). It is the engine of tests/bench/run.sh, which
# records rows and compares them with the baseline; run it by hand only to see the raw runs.
#
#   bash tests/bench/measure.sh <frank-binary> [trunk-binary] [--runs N] [--record-dir DIR]  measure; N defaults to 5
#   bash tests/bench/measure.sh <head-binary> <trunk-binary> [--runs N] [--record-dir DIR]   paired: measure both in one interleaved pass
#
# Paired mode (the second binary given) is the perf-acceptance form (docs/bench.md, "Perf acceptances are relative to
# trunk"): the two binaries run interleaved in the same pass, the order alternating per pair (head, trunk, then trunk,
# head, ...) so load drift lands on both sides, with the same run count per side. Each run row is tagged with its side
# (head or trunk), each side gets its own estimate line (the same min/median as single mode), and a compare section
# ends the output: per metric (wall_s, cpu_s, rss_mib) the trunk estimate, the head estimate, delta_pct =
# (head - trunk) / trunk * 100 (printed `inf` when trunk is 0 and head is not), and a verdict (`improved`, `regressed`
# or `within noise`) against a fixed 5% band. The script exits 1 when cpu_s or rss_mib regress beyond the band; a
# wall_s regression prints a WARN line and still exits 0, because wall follows load even inside one pass (the same
# convention tests/bench/run.sh uses). A run that itself fails still stops the script. Single-binary mode is unchanged:
# same headers, rows and estimate line, exit 0 unless a run fails.
#
# --record-dir DIR also leaves the head binary's exact stdout shape (headers, identity, run rows, estimate) in
# DIR/<sha>-<date>.tsv, written to a tmp file in DIR and renamed over the final name; off by default, and no stdout change.
# In paired mode the head side's artifact is published too; the prescribed bare-name form covers the head binary only.
#
# The measured command is `<bin> -p --mode json --model <model> "reply with the single word ok"`. FRANK_BENCH_MODEL
# gives the model; unset, it is scripted/scripted-1 when the binary has the scripted provider, else the run refuses.
# FRANK_BENCH_CMD replaces the arguments (split on spaces), e.g. FRANK_BENCH_CMD=--version. Every run gets a scratch
# HOME and FRANK_CODING_AGENT_DIR, so no run touches the operator's agent dir. A print turn reads its prompt texts from a
# scratch copy of this checkout's assets/, named by init.seedDir in the scratch settings.toml; no seed is needed beside
# the binary. FRANK_BENCH_SEED_DIR overrides the assets/ source directory. FRANK_BENCH_OUT captures the child's
# stdout in a file (overwritten each run) instead of /dev/null.
#
# Time and memory come from python3's os.wait4 on the run's child, so no host needs GNU time: wall is a perf_counter
# around the run, CPU is the child's user plus system seconds, RSS is its ru_maxrss (bytes on macOS, kbytes on Linux).
# Size is in MB (10^6 bytes); RSS is in MiB (2^20 bytes). wall_s is printed with four decimals, cpu_s with two, rss_mib
# and size_mb with one. Nonempty FRANK_BENCH_PRECISE prints cpu_s with four decimals instead.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

die() { echo "measure: $*" >&2; exit 2; }

[ $# -ge 1 ] || die "usage: measure.sh <frank-binary> [trunk-binary] [--runs N] [--record-dir DIR]"
bin=$1
shift
trunk_bin=""
runs=5
record_dir=""
while [ $# -gt 0 ]; do
  case $1 in
    --runs) [ $# -ge 2 ] || die "--runs needs a number"; runs=$2; shift 2 ;;
    --record-dir) [ $# -ge 2 ] || die "--record-dir needs a directory"; record_dir=$2; shift 2 ;;
    --*) die "unknown argument: $1" ;;
    *)
      [ -z "$trunk_bin" ] || die "unknown argument: $1"
      trunk_bin=$1; shift ;;
  esac
done
case $runs in ''|*[!0-9]*) die "--runs takes a whole number, got: $runs" ;; esac
[ "$runs" -ge 1 ] || die "--runs must be at least 1"
[ -x "$bin" ] || die "not an executable: $bin"
bin=$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")
if [ -n "$trunk_bin" ]; then
  [ -x "$trunk_bin" ] || die "not an executable: $trunk_bin"
  trunk_bin=$(cd "$(dirname "$trunk_bin")" && pwd)/$(basename "$trunk_bin")
fi
case $record_dir in ''|/*) ;; *) record_dir=$PWD/$record_dir ;; esac

case $(uname -s) in
  Darwin|Linux) ;;
  *) die "no ru_maxrss unit known for $(uname -s)" ;;
esac
command -v python3 >/dev/null 2>&1 || die "python3 is missing: the run timer reads the child's rusage with it"

scratch=$(mktemp -d "${TMPDIR:-/tmp}/frank-bench.XXXXXX")
trap 'cd /; find "$scratch" -mindepth 1 -delete 2>/dev/null; rmdir "$scratch" 2>/dev/null || true' EXIT
mkdir "$scratch/home" "$scratch/agent" "$scratch/work"
# The binary reads its prompt texts from this scratch copy of the checkout's seed, so a plain cargo build runs and the
# binary's folder is never written; both sides of a paired run read the same seed.
cp -R "${FRANK_BENCH_SEED_DIR:-$here/../../assets}" "$scratch/seed"
case ${FRANK_BENCH_OUT:-} in ''|/*) ;; *) export FRANK_BENCH_OUT=$PWD/$FRANK_BENCH_OUT ;; esac
printf '[init]\nseedDir = "%s"\n' "$scratch/seed" > "$scratch/agent/settings.toml"
# FRANK_BENCH_AGENT_SEED names an agent dir whose models.toml is copied into the run's scratch agent dir, for a model row
# the run needs (e.g. one whose key a credentialCommand reads). The operator's dir is only read, never written.
if [ -n "${FRANK_BENCH_AGENT_SEED:-}" ]; then cp "$FRANK_BENCH_AGENT_SEED/models.toml" "$scratch/agent/"; fi
# Every run starts in an empty working directory: a project's .frank/ in the caller's cwd would add its todo reminder
# and a second model request to a scripted turn. The binary paths above are already absolute.
cd "$scratch/work"

# Every frank run gets the scratch dirs, never the operator's.
frank_run() { env -u FRANK_CODING_AGENT_SESSION_DIR HOME="$scratch/home" FRANK_CODING_AGENT_DIR="$scratch/agent" "$@"; }

version=$(frank_run "$bin" --version 2>&1 </dev/null) || die "$bin --version exited non-zero: $version"
version=$(printf '%s\n' "$version" | head -n 1)
# The sha is the last parenthesised word: a dirty build prints abc1234-dirty, a build outside git prints unknown.
sha=$(printf '%s\n' "$version" | sed -n 's/.*(\([^()]*\)).*/\1/p')
[ -n "$sha" ] || die "no sha in --version output: $version"
size=$(awk -v b="$(wc -c < "$bin" | tr -d ' ')" 'BEGIN { printf "%.1f", b / 1000000 }')
# The trunk binary's sha and size, read the same way, for its binary row in paired mode.
trunk_size=""
trunk_sha=""
if [ -n "$trunk_bin" ]; then
  trunk_version=$(frank_run "$trunk_bin" --version 2>&1 </dev/null) || die "$trunk_bin --version exited non-zero: $trunk_version"
  trunk_version=$(printf '%s\n' "$trunk_version" | head -n 1)
  trunk_sha=$(printf '%s\n' "$trunk_version" | sed -n 's/.*(\([^()]*\)).*/\1/p')
  [ -n "$trunk_sha" ] || die "no sha in --version output: $trunk_version"
  trunk_size=$(awk -v b="$(wc -c < "$trunk_bin" | tr -d ' ')" 'BEGIN { printf "%.1f", b / 1000000 }')
fi

if [ -n "${FRANK_BENCH_CMD:-}" ]; then
  read -r -a args <<< "$FRANK_BENCH_CMD"
  [ "${#args[@]}" -gt 0 ] || die "FRANK_BENCH_CMD has no arguments"
else
  model=${FRANK_BENCH_MODEL:-}
  if [ -z "$model" ]; then
    # The listing goes to a variable: grep -q closing the pipe early made frank die of SIGPIPE, which pipefail reads as no scripted provider.
    listing=$(frank_run "$bin" --list-models scripted 2>/dev/null </dev/null) || true
    if printf '%s\n' "$listing" | grep -q 'scripted-1'; then
      model=scripted/scripted-1
    else
      die "FRANK_BENCH_MODEL is unset and $bin has no scripted provider: set FRANK_BENCH_MODEL to the model for the print-mode turn"
    fi
  fi
  args=(-p --mode json --model "$model" "reply with the single word ok")
  if [ -z "${FRANK_SCRIPTED_REPLIES:-}${FRANK_SCRIPTED_REPLIES_FILE:-}" ]; then
    # A scripted build answers from this reply file, request n taking reply n. Each run is its own process. One print
    # turn can make more than one request (the main request and a dropped-ask advisor retry), so four replies are written.
    reply='{"content":[{"type":"text","text":"ok"}],"api":"scripted","provider":"scripted","model":"scripted-1","usage":{"input":1,"output":1},"stopReason":"stop","timestamp":1}'
    printf '[%s,%s,%s,%s]\n' "$reply" "$reply" "$reply" "$reply" > "$scratch/replies.json"
    export FRANK_SCRIPTED_REPLIES_FILE="$scratch/replies.json"
  fi
fi

raw="$scratch/runs.tsv"
head_raw="$scratch/runs-head.tsv"
trunk_raw="$scratch/runs-trunk.tsv"
: > "$raw"; : > "$head_raw"; : > "$trunk_raw"
echo "binary	size_mb	version_sha	command"
printf '%s\t%s\t%s\t%s\n' "$bin" "$size" "$sha" "${args[*]}"
if [ -n "$trunk_bin" ]; then
  printf '%s\t%s\t%s\t%s\n' "$trunk_bin" "$trunk_size" "$trunk_sha" "${args[*]}"
  echo "run	wall_s	cpu_s	rss_mib	side"
else
  echo "run	wall_s	cpu_s	rss_mib"
fi
# The child's stderr goes to $err and its stdout is dropped unless captured; the python3 timer prints one line: wall, cpu, rss_mib.
rusage='
import contextlib, os, platform, subprocess, sys, time
err, argv = sys.argv[1], sys.argv[2:]
out = os.environ.get("FRANK_BENCH_OUT")
with open(err, "w") as stderr, (open(out, "wb") if out else contextlib.nullcontext(subprocess.DEVNULL)) as stdout:
    start = time.perf_counter()
    proc = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr)
    _, status, usage = os.wait4(proc.pid, 0)
    wall = time.perf_counter() - start
proc.returncode = os.waitstatus_to_exitcode(status)
if proc.returncode:
    sys.exit(proc.returncode)
rss_div = 2 ** 20 if platform.system() == "Darwin" else 1024
digits = 4 if os.getenv("FRANK_BENCH_PRECISE") else 2
print(f"{wall:.4f}\t{usage.ru_utime + usage.ru_stime:.{digits}f}\t{usage.ru_maxrss / rss_div:.1f}")
'
# run_one SIDE BINARY INDEX: one timed run of BINARY, appended to SIDE's run file (and, in paired mode, tagged
# with SIDE as the row's last column). The untagged $raw is the single-mode file; either way the row is printed
# as it lands so a long pass shows progress.
run_one() {
  local side=$1 one_bin=$2 i=$3 err parsed
  err="$scratch/time.$side.$i"
  if ! parsed=$(frank_run python3 -c "$rusage" "$err" "$one_bin" "${args[@]}" </dev/null); then
    cat "$err" >&2
    die "run $i exited non-zero"
  fi
  printf '%s\t%s\n' "$i" "$parsed" >> "$scratch/runs-$side.tsv"
  if [ -n "$trunk_bin" ]; then
    printf '%s\t%s\t%s\n' "$i" "$parsed" "$side" | tee -a "$raw"
  else
    printf '%s\t%s\n' "$i" "$parsed" | tee -a "$raw"
  fi
}

if [ -n "$trunk_bin" ]; then
  # Interleaved in one pass, the order alternating per pair so load drift lands on both sides.
  for i in $(seq 1 "$runs"); do
    if [ $((i % 2)) = 1 ]; then run_one head "$bin" "$i"; run_one trunk "$trunk_bin" "$i";
    else run_one trunk "$trunk_bin" "$i"; run_one head "$bin" "$i"; fi
  done
else
  for i in $(seq 1 "$runs"); do run_one head "$bin" "$i"; done
fi

# The minimum of column $2 of file $1, printed with format $3.
min() {
  awk -F'\t' -v c="$2" '{ print $c }' "$1" | sort -g | awk -v f="$3" 'NR == 1 { printf f, $1 }'
}
# The median of column $2 of file $1, printed with format $3 (an even count averages its two middle values).
median() {
  awk -F'\t' -v c="$2" '{ print $c }' "$1" | sort -g | awk -v f="$3" '
    { v[NR] = $1 }
    END {
      if (NR % 2) printf "%s", v[(NR + 1) / 2]
      else printf f, (v[NR / 2] + v[NR / 2 + 1]) / 2
    }'
}
# estimate_of FILE: echoes "wall cpu rss" for one side's runs (min wall, min cpu, median rss).
estimate_of() {
  local cpu_format=%.2f
  [ -z "${FRANK_BENCH_PRECISE:-}" ] || cpu_format=%.4f
  printf '%s %s %s' "$(min "$1" 2 "%.4f")" "$(min "$1" 3 "$cpu_format")" "$(median "$1" 4 "%.1f")"
}

# publish_record WALL CPU RSS: publish the head binary's raw artifact (the EXIT trap only deletes scratch):
# the exact single-mode stdout shape (headers, identity, head run rows, estimate), so the estimate can be
# re-derived from the saved run rows. Off by default: no dir, no file, no stdout change.
publish_record() {
  [ -n "$record_dir" ] || return 0
  local record_date record_sha record_name record_tmp
  record_date=$(date -u +%Y-%m-%d)
  record_sha=$(printf '%s' "$sha" | tr '/' '-')
  record_name="$record_sha-$record_date.tsv"
  record_tmp="$record_dir/.$record_name.tmp.$$"
  mkdir -p "$record_dir" || die "cannot create record dir: $record_dir"
  {
    printf 'binary\tsize_mb\tversion_sha\tcommand\n'
    printf '%s\t%s\t%s\t%s\n' "$bin" "$size" "$sha" "${args[*]}"
    printf 'run\twall_s\tcpu_s\trss_mib\n'
    cat "$head_raw"
    printf 'estimate\t%s\t%s\t%s\n' "$1" "$2" "$3"
  } > "$record_tmp" || die "cannot write record: $record_tmp"
  mv -f "$record_tmp" "$record_dir/$record_name" || die "cannot publish record: $record_dir/$record_name"
}

if [ -z "$trunk_bin" ]; then
  read -r min_wall min_cpu med_rss <<EOF
$(estimate_of "$head_raw")
EOF
  printf 'estimate\t%s\t%s\t%s\n' "$min_wall" "$min_cpu" "$med_rss"
  publish_record "$min_wall" "$min_cpu" "$med_rss"
  exit 0
fi

read -r head_wall head_cpu head_rss <<EOF
$(estimate_of "$head_raw")
EOF
read -r trunk_wall trunk_cpu trunk_rss <<EOF
$(estimate_of "$trunk_raw")
EOF
printf 'estimate_head\t%s\t%s\t%s\n' "$head_wall" "$head_cpu" "$head_rss"
printf 'estimate_trunk\t%s\t%s\t%s\n' "$trunk_wall" "$trunk_cpu" "$trunk_rss"
publish_record "$head_wall" "$head_cpu" "$head_rss"

# compare METRIC TRUNK HEAD: one paired line, delta_pct = (head-trunk)/trunk*100 against the fixed 5% band
# (`inf` when trunk is 0 and head is not).
compare() {
  awk -v m="$1" -v t="$2" -v h="$3" 'BEGIN {
    if (t > 0) { d = (h - t) / t * 100; ds = sprintf("%.2f", d) }
    else if (h > 0) { d = 1e9; ds = "inf" }
    else { d = 0; ds = "0.00" }
    v = (d > 5) ? "regressed" : (d < -5) ? "improved" : "within noise"
    printf "%s\t%s\t%s\t%s\t%s\n", m, t, h, ds, v }'
}

echo "metric	trunk	head	delta_pct	verdict"
failed=0
for spec in "wall_s $trunk_wall $head_wall" "cpu_s $trunk_cpu $head_cpu" "rss_mib $trunk_rss $head_rss"; do
  # shellcheck disable=SC2086 # the three fields of $spec are the metric and the two estimates
  row=$(compare $spec)
  printf '%s\n' "$row"
  verdict=${row##*$'\t'}
  [ "$verdict" = regressed ] || continue
  metric=${row%%$'\t'*}
  if [ "$metric" = wall_s ]; then
    printf 'WARN %s\n' "$metric"
  else
    printf 'REGRESS %s\n' "$metric"
    failed=1
  fi
done
exit "$failed"

#!/usr/bin/env bash
# verify-cli: drive the installed frank binary and a private scratch daemon as a user does.
# Usage: check.sh [BINARY] [MODEL]
set -uo pipefail

BIN=${1:-$HOME/.local/share/frank-v3/bin/frank}
DEFAULT_MODEL=scripted/scripted-1
MODEL=${2:-$DEFAULT_MODEL}
PAYLOAD='[{"content":[{"type":"text","text":"PONG"}],"api":"scripted","provider":"scripted","model":"scripted-1","usage":{"input":1,"output":1,"totalTokens":2},"stopReason":"stop","timestamp":1}]'

N=0
NAME=""
PASSED=0
SKIPPED=0
ROOT=""
DAEMON_STARTED=0
VERSION_LINE=""

cleanup() {
  if [ -n "$ROOT" ]; then
    if [ "$DAEMON_STARTED" = 1 ]; then
      "$BIN" daemon stop >/dev/null 2>&1 || true
    fi
    rm -rf "$ROOT"
  fi
}
trap cleanup EXIT

# next NAME: advance the check number and remember its name.
next() {
  N=$((N + 1))
  NAME=$1
}

pass() {
  PASSED=$((PASSED + 1))
  printf 'PASS %s %s: %s\n' "$N" "$NAME" "$1"
}

skip() {
  SKIPPED=$((SKIPPED + 1))
  printf 'SKIP %s %s: %s\n' "$N" "$NAME" "$1"
}

# fail EXPECTED ACTUAL: report the first failure only, then exit 1.
fail() {
  local seen
  seen=$(printf '%s\n' "$2" | head -n 5 | cut -c1-200)
  printf 'FAIL %s %s\n' "$N" "$NAME" >&2
  printf '  expected: %s\n' "$1" >&2
  printf '  saw:\n%s\n' "$(printf '%s\n' "$seen" | sed 's/^/    /')" >&2
  exit 1
}

if [ ! -e "$BIN" ] || [ -d "$BIN" ] || [ ! -x "$BIN" ]; then
  printf 'FAIL 0 binary: %s is not an executable file\n' "$BIN" >&2
  exit 1
fi

TMP_PARENT=${TMPDIR:-/tmp}
ROOT=$(mktemp -d "$TMP_PARENT/verify-cli.XXXXXX") || {
  printf 'FAIL 0 setup: mktemp -d failed\n' >&2
  exit 1
}
unset FRANK_LANE_DAEMON_SOCKET
export HOME="$ROOT/home"
export FRANK_CODING_AGENT_DIR="$ROOT/agent"
mkdir -p "$HOME"

init_out=$("$BIN" init 2>&1)
if [ $? -ne 0 ]; then
  printf 'FAIL 0 setup: frank init in scratch dir failed\n' >&2
  printf '%s\n' "$init_out" | head -n 5 | sed 's/^/    /' >&2
  exit 1
fi

# a. version
next version
out=$("$BIN" --version 2>&1); rc=$?
if [ "$rc" -ne 0 ] || ! grep -Eq '^frank [0-9]+\.[0-9]+\.[0-9]+ \([0-9a-f]{7,40}\)$' <<<"$out"; then
  fail 'frank <semver> (<7-40 hex sha>), exit 0' "exit $rc
$out"
fi
VERSION_LINE=$(printf '%s\n' "$out" | grep -E '^frank ' | head -n 1)
pass "$VERSION_LINE"

# b. doctor
next doctor
out=$("$BIN" doctor 2>&1)
rows=$(printf '%s\n' "$out" | grep -Ec '^[a-zA-Z][a-zA-Z0-9._-]* +(ok|fail|warn|off) ')
if [ "$rows" -lt 10 ]; then
  fail 'at least 10 doctor rows of the form <name> <state> <detail>' "$rows rows
$out"
fi
pass "$rows doctor rows"

# c. daemon
next daemon
export FRANK_SCRIPTED_REPLIES="$PAYLOAD"
out=$("$BIN" daemon start 2>&1); rc=$?
DAEMON_STARTED=1
if [ "$rc" -ne 0 ]; then
  fail 'daemon start exits 0' "exit $rc
$out"
fi
status_json=""
for _ in $(seq 1 60); do
  if status_json=$("$BIN" daemon status --json 2>/dev/null); then
    break
  fi
  sleep 0.25
done
pid=$(printf '%s\n' "$status_json" | grep -Eo '"pid":[0-9]+' | head -n 1 | cut -d: -f2)
socket=$(printf '%s\n' "$status_json" | grep -Eo '"socket":"[^"]*"' | head -n 1 | cut -d'"' -f4)
if [ -z "$pid" ] || [ "$pid" -le 0 ]; then
  fail 'daemon status --json names a positive pid' "$status_json"
fi
case "$socket" in
  "$ROOT"/*) ;;
  *) fail "daemon socket under $ROOT" "socket=$socket" ;;
esac
pass "scratch daemon pid $pid, socket under scratch dir"

# d. prompt
next prompt
out=$("$BIN" --model "$MODEL" -p 'Reply with exactly PONG' 2>"$ROOT/prompt.err"); rc=$?
err=$(cat "$ROOT/prompt.err")
if [ "$rc" -eq 0 ] && [ "$out" = PONG ]; then
  pass "$MODEL replied PONG"
elif [ "$MODEL" = "$DEFAULT_MODEL" ] && printf '%s\n%s\n' "$out" "$err" | grep -Eiq "environment variable not found|unknown model '$DEFAULT_MODEL'"; then
  # Only the default model proves the binary lacks the scripted provider; any other model is a real failure.
  skip "NOT VERIFIED: this binary has no scripted provider (build with --features scripted) or a MODEL credential"
else
  fail 'PONG on stdout, exit 0' "exit $rc
$out
$err"
fi

# e. status
next status
out=$("$BIN" status 2>&1); rc=$?
if [ "$rc" -ne 0 ] || ! grep -Fq "daemon pid $pid" <<<"$out"; then
  fail "exit 0 and a line containing 'daemon pid $pid'" "exit $rc
$out"
fi
pass "status reports daemon pid $pid"

# f. config
next config
out=$("$BIN" config show 2>&1); rc=$?
if [ "$rc" -ne 0 ] || ! grep -Eq '^defaultModel = .+ \((global|builtin|app|project|model)\)$' <<<"$out"; then
  fail 'a line matching defaultModel = <value> (<source>)' "exit $rc
$out"
fi
pass "defaultModel line present"

# g. sessions
next sessions
out=$("$BIN" sessions query --readonly 'select count(*) as n from session_messages' --json 2>"$ROOT/sessions.err"); rc=$?
compact=$(printf '%s' "$out" | tr -d '[:space:]')
if [ "$rc" -ne 0 ] || ! printf '%s' "$compact" | grep -Eq '^\[\{"n":-?[0-9]+\}\]$'; then
  fail 'exit 0 and a JSON array holding one object with an integer n' "exit $rc
$out
$(cat "$ROOT/sessions.err")"
fi
pass "session query returned one row with integer n"

printf 'verify-cli summary: %s passed, %s skipped (skipped checks are NOT verified), binary %s\n' "$PASSED" "$SKIPPED" "$VERSION_LINE"
exit 0

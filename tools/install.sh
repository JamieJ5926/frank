#!/usr/bin/env bash
# Builds Frank with the dist profile from this clone and installs the binaries into one bin dir.
# The list is the BINARIES line of crates/frank-update/src/update.rs, the same list frank update installs.
# It also copies the files update.installedScripts names into <prefix>/tools.
# The repo must be a clone: the repo root is derived from this script's own location.
# frank-daemon.prev is the rollback target, so it only rotates to the build the daemon last ran.
# Every binary whose --version prints a build sha must print frank's sha; a mismatch refuses the install before any copy.
set -euo pipefail

prefix="$HOME/.local/bin"
prefix_given=0
launcher_arg=""
force=0
seed_only=0
prebuilt=0
prebuilt_dir=""

usage() {
  cat <<'EOF'
usage: tools/install.sh [--prefix DIR] [--launcher FILE] [--force] [--seed-only] [--prebuilt [DIR]]

Builds frank, frank-print, frank-daemon, frank-panel, frank-chan, frank-factory, frank-remind, frank-omfg, frank-extract and frank-github with the dist profile from this clone and
installs them into DIR. The list is read from BINARIES in crates/frank-update/src/update.rs.
It also installs the files update.installedScripts names into DIR/tools, read from the agent dir's settings.toml
(the same file frank update reads).
A previous binary is kept as NAME.prev, one generation.
frank-daemon.prev is the build the daemon last published in activation.json; an install of a build the daemon has not run leaves it.

  --prefix DIR  install directory (default $HOME/.local/bin); a --prefix install seeds no agent directory unless --seed-only
  --launcher FILE  explicit frank launcher destination, written pointing at DIR/frank; FRANK_LAUNCHER wins over it, and with --prefix given and neither, no new launcher is published (an existing marked $HOME/.local/bin/frank already naming DIR/frank is refreshed, an absent, unmarked or other-prefix one is left alone)
  --force       overwrite a frank binary this script did not install
  --prebuilt [DIR]  install prebuilt binaries with no C compiler check, no toolchain and no cargo build; CARGO_TARGET_DIR is ignored and the marker gets no source line.
                without DIR: install the release pack (tools/release-pack.sh) from $root/target/dist, all ten BINARIES required (refuses a partial pack).
                with DIR: install the pair form from DIR, the BINARIES names present there, requiring frank and frank-daemon (a pair has frank, frank-daemon and frank-panel)
  --seed-only   replace DIR's assets/ (on a generation layout, the live generation's) with this clone's assets/ and vendored old-frank tree, then run DIR/frank init --seed-from ASSETS --installed-seed (ASSETS is the assets/ of this clone; also refreshes the seed beside DIR) and exit: no build, no binary or script copy, no plist; DIR must hold a frank
  -h, --help    print this usage
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --prefix)
      [ $# -ge 2 ] || { usage >&2; exit 2; }
      prefix="$2"
      prefix_given=1
      # Strip trailing slashes (keeping a lone /) so $prefix/frank string-compares equal to a
      # --launcher naming that same path without them.
      while [ -n "${prefix%/}" ] && [ "${prefix%/}" != "$prefix" ]; do
        prefix=${prefix%/}
      done
      shift 2
      ;;
    --launcher)
      [ $# -ge 2 ] || { usage >&2; exit 2; }
      launcher_arg="$2"
      shift 2
      ;;
    --force)
      force=1
      shift
      ;;
    --seed-only) seed_only=1; shift ;;
    --prebuilt)
      prebuilt=1
      prebuilt_dir=""
      if [ $# -ge 2 ] && [ "${2#-}" = "$2" ]; then
        prebuilt_dir=$2
        shift
      fi
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      usage >&2
      exit 2
      ;;
  esac
done

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
# The agent dir: FRANK_CODING_AGENT_DIR when set, else the agent dir FRANK_LANE_DAEMON_SOCKET names
# (<agent dir>/<daemon dir>/daemon.sock; its grandparent), else `$HOME/.local/bin/frank daemon status`'s socket, else $HOME/.frank/agent.
# The probe is this home's own launcher, never a frank found on PATH: a PATH launcher can pin another home's agent dir.
frank_agent_dir() {
  if [ -n "${FRANK_CODING_AGENT_DIR:-}" ]; then printf '%s\n' "$FRANK_CODING_AGENT_DIR"; return 0; fi
  local sock=${FRANK_LANE_DAEMON_SOCKET:-}
  if [ -z "$sock" ] || [ "${sock##*/}" != "daemon.sock" ]; then
    sock=$("$HOME/.local/bin/frank" daemon status 2>/dev/null | sed -n 's/^socket //p' | head -1 || true)
  fi
  if [ -n "$sock" ] && [ "${sock##*/}" = "daemon.sock" ]; then
    local parent=${sock%/*}
    printf '%s\n' "${parent%/*}"
    return 0
  fi
  printf '%s\n' "$HOME/.frank/agent"
}
if [ ! -f "$root/Cargo.toml" ]; then
  echo "install.sh: no Cargo.toml in $root; run this from a clone of the frank repo" >&2
  exit 1
fi

if [ -n "$prebuilt_dir" ]; then
  if [ ! -d "$prebuilt_dir" ]; then
    echo "install.sh: prebuilt directory $prebuilt_dir is not a directory" >&2
    exit 1
  fi
  prebuilt_dir=$(cd "$prebuilt_dir" && pwd)
fi
# A finished pair from tools/verify-kit.sh carries its own assets/ (the shipped texts and assets/old-frank of the pair's revision).
# --prebuilt DIR stages and seeds those when DIR has an assets/ directory, so the texts match the binaries; every other install uses this clone's assets.
assets_src="$root/assets"
if [ "$prebuilt" -eq 1 ] && [ -n "$prebuilt_dir" ] && [ -d "$prebuilt_dir/assets" ]; then
  assets_src="$prebuilt_dir/assets"
fi

label=$(sed -n 's/^pub const LAUNCH_AGENT_LABEL: &str = "\(.*\)";$/\1/p' "$root/crates/frank-settings/src/capacity.rs")
if [ -z "$label" ]; then
  echo "install.sh: no LAUNCH_AGENT_LABEL in crates/frank-settings/src/capacity.rs" >&2
  exit 1
fi
# The same layer frank doctor reads: settings.toml, else settings.yaml, else settings.yml.
# Absent, the const is the default. Quoted strings only; an inline table is not this file's form.
agent_dir=$(frank_agent_dir)
layer=""
for candidate in "$agent_dir/settings.toml" "$agent_dir/settings.yaml" "$agent_dir/settings.yml"; do
  if [ -f "$candidate" ]; then
    layer=$candidate
    break
  fi
done
if [ -n "$layer" ]; then
  override=$(awk '
    FNR==1 { yaml = (FILENAME ~ /\.ya?ml$/) }
    /^\[[^]]+\]/ && !yaml {
      section=$0; sub(/[[:space:]]*#.*$/, "", section); sub(/[[:space:]]+$/, "", section); next
    }
    !yaml && section=="[capacity]" && $0 ~ /^launchAgentLabel[[:space:]]*=/ {
      line=$0
      sub(/^launchAgentLabel[[:space:]]*=[[:space:]]*/, "", line)
      if (line ~ /^"[^"]*"[[:space:]]*(#.*)?$/) {
        sub(/^"/, "", line); sub(/"[[:space:]]*(#.*)?$/, "", line); print line; exit
      }
      if (line ~ /^\047[^\047]*\047[[:space:]]*(#.*)?$/) {
        sub(/^\047/, "", line); sub(/\047[[:space:]]*(#.*)?$/, "", line); print line; exit
      }
    }
    yaml && /^capacity:[[:space:]]*$/ { incap=1; next }
    yaml && incap && /^[^[:space:]#]/ { incap=0 }
    yaml && incap && $0 ~ /^[[:space:]]+launchAgentLabel:[[:space:]]*/ {
      line=$0
      sub(/^[[:space:]]+launchAgentLabel:[[:space:]]*/, "", line)
      sub(/[[:space:]]+#.*$/, "", line)
      if (line ~ /^".*"$/) { sub(/^"/, "", line); sub(/"$/, "", line) }
      else if (line ~ /^\047.*\047$/) { sub(/^\047/, "", line); sub(/\047$/, "", line) }
      print line; exit
    }
  ' "$layer")
  if [ -n "$override" ]; then
    label=$override
  fi
fi
case $label in
  "" | *[!A-Za-z0-9._-]*)
    echo "install.sh: capacity.launchAgentLabel must be [A-Za-z0-9._-]" >&2
    exit 1
    ;;
esac

# --- durable install row: begin (extractable block) ---
# record_install_row OUTCOME: append ONE row to $agent_dir/data/installs.tsv naming this install:
# time<TAB>sha8<TAB>rss<TAB>spread<TAB>checkout<TAB>outcome. Cols 1-4 keep the shape land-branch.sh
# writes (time, short-8 sha, numeric rss, spread); tools/regress.py (install.rss_mb) reads only
# rows whose $3 is numeric, so an unmeasured rss here is `-` (skipped by it, never counted). Col5 is $root, col6 the outcome
# (ok, or failed:<rc> from the EXIT trap). Always appends: a repeat install of one sha is a new attempt.
install_row_recorded=0
record_install_row() {
  local outcome="$1" sha time data_dir file row
  outcome=$(printf '%s' "$outcome" | tr -d ' \t\r\n')
  [ -n "$outcome" ] || outcome=failed
  sha=-
  if [ -x "$prefix/frank" ]; then
    sha=$("$prefix/frank" --version </dev/null 2>/dev/null | head -n 1 | sed -n 's/.*(\([^()]*\))[[:space:]]*$/\1/p' || true)
    [ -n "$sha" ] || sha=-
  fi
  case "$sha" in
    ????????) ;;
    *)
      case "$sha" in
        *[!0-9a-f]* | -) ;;
        *) [ "${#sha}" -gt 8 ] && sha=${sha:0:8} ;;
      esac
      ;;
  esac
  time=$(date '+%Y-%m-%dT%H:%M:%S')
  data_dir="$agent_dir/data"
  file="$data_dir/installs.tsv"
  mkdir -p "$data_dir" 2>/dev/null || return 0
  row=$(printf '%s\t%s\t-\t-\t%s\t%s' "$time" "$sha" "$root" "$outcome")
  if command -v python3 >/dev/null 2>&1; then
    if INSTALLS_TSV="$file" INSTALL_ROW="$row" python3 - <<'PY'
import os
path = os.environ["INSTALLS_TSV"]
with open(path, "a", encoding="utf-8") as f:
    f.write(os.environ["INSTALL_ROW"] + "\n")
    f.flush()
    os.fsync(f.fileno())
dirfd = os.open(os.path.dirname(path) or ".", os.O_RDONLY)
try:
    os.fsync(dirfd)
finally:
    os.close(dirfd)
PY
    then
      install_row_recorded=1
      return 0
    fi
  fi
  if printf '%s\n' "$row" >>"$file" 2>/dev/null; then
    install_row_recorded=1
  fi
  return 0
}
# install_row_on_exit: if this recording invocation recorded no row, leave a failed:<rc> row.
# Captures rc first, clears the trap before writing (no re-entry), and always re-exits with rc.
install_row_on_exit() {
  local rc=${1:-$?}
  trap - EXIT TERM
  if [ "${install_row_recorded:-0}" -eq 0 ] && [ "${seed_only:-0}" -eq 0 ] && [ "${prefix_given:-0}" -eq 0 ]; then
    if [ "$rc" -eq 0 ]; then
      record_install_row failed:0 || true
    else
      record_install_row "failed:$rc" || true
    fi
  fi
  exit "$rc"
}
# install_row_chain_cleanup TMP: EXIT-trap helper chained ahead of install_row_on_exit for a
# staging file. Captures rc=$? as its FIRST action (a following rm would reset $? to 0 and mask
# the failure as failed:0), clears EXIT/TERM traps, removes the staging file, then delegates.
install_row_chain_cleanup() {
  local rc=$?
  trap - EXIT TERM
  rm -f -- "$1" || true
  install_row_on_exit "$rc"
}
# --- durable install row: end (extractable block) ---
# Installed early (after arg parse and root/agent_dir setup; --help exits during parse, --seed-only
# execs away and is excluded) so a failed recording install stays visible in installs.tsv.
if [ "$seed_only" -eq 0 ] && [ "$prefix_given" -eq 0 ]; then
  trap install_row_on_exit EXIT
fi

# A single-line `key = value` of the agent dir's settings layer, empty when the layer or the key is absent.
global_value() {
  [ -n "$layer" ] || return 0
  awk -v key="$1" 'index($0, key " = ") == 1 { print substr($0, length(key) + 4); exit }' "$layer"
}
# capacity.jobScript names the capacity job's script in the update worktree; update.installedScripts names the
# files copied into <prefix>/tools. Both are global settings, so this repository's own values stay out of this file.
# global_value reads the first line that starts with `<key> = ` in the global file, whatever table holds it. The two
# keys must each sit on one line at column 0 as `key = value`, with no trailing comment: a dotted key, an indented
# line, `key=value` or a multi-line array reads as empty, and a trailing comment becomes extra entries.
# The layer is TOML only: a settings.yaml or settings.yml that the layer pick above chooses when no settings.toml
# exists reads as empty here, so no script is copied.
job_name=$(global_value jobScript | tr -d '"' | sed -e 's|.*/||')
SCRIPTS=$(global_value installedScripts | tr -d '[]"' | tr ',' ' ')
# The Frank unit launcher symlink and the install rss measure are the operator's own extras: they run only when the agent dir
# names a script to install or a capacity job. A clone installed by a stranger has neither, so neither happens.
extra_tools=0
if [ -n "$(echo $SCRIPTS)" ] || [ -n "$job_name" ]; then extra_tools=1; fi

# The frank launcher: the sh script on PATH that gives a caller the one Frank home and agent dir, and passes a caller's
# own FRANK_CODING_AGENT_DIR through untouched. That pass-through is the point: a scratch run of the installed frank
# must never fall back to the live agent dir (2026-12-10, lane-example: a verifier's scratch `frank sessions archive`
# wrote the live sessions.sqlite, 56 lane rows and 936 messages, because the installed launcher replaced the variable
# before the binary ran). It is written here, from this build's own tools/launcher/frank.sh, because `frank update` runs
# the install of the build it fetched: the updater already running is the older build, so only a step that ships with
# the new build can replace the launcher the first time that build is installed.
# Destination: an explicit FRANK_LAUNCHER wins over an explicit --launcher, and either is pointed at
# $prefix/frank. Without either, the default $HOME/.local/bin/frank is published only when --prefix was
# not given (the no-prefix install). With --prefix given and neither explicit
# destination, write_launcher may still refresh that implicit path, but only when its resolved file
# already exists, carries the generated marker on line 2, and its B_FRANK already names this
# $prefix/frank: that is the first-upgrade bootstrap, where an older updater passes no launcher and
# the marked launcher naming this prefix would otherwise never be refreshed. An absent, unmarked, or
# other-prefix implicit file is never created or overwritten by a --prefix run, so a --prefix scratch
# run under a live HOME cannot repoint the live launcher at the scratch prefix. The caller sets
# FRANK_LAUNCHER (env, not a --launcher argv), never derived from env HOME, so a scratch update cannot touch the live
# HOME launcher either.
launcher=${FRANK_LAUNCHER:-$launcher_arg}
if [ -z "$launcher" ] && [ "$prefix_given" -eq 0 ]; then
  launcher=$HOME/.local/bin/frank
fi
# render VALUE: the value as one single-quoted shell literal, so a space, $, " , \ , } or a placeholder word in it stays
# text. The only character a single-quoted string cannot hold is a single quote, which becomes '\''.
render() {
  local v
  v=$(printf '%s' "$1" | sed -e "s/'/'\\\\''/g"; printf x)
  printf "'%s'" "${v%x}"
}
# unquote_rendered VALUE: VALUE with render's quoting undone, without evaluating it: strip the outer
# single quotes and turn each '\'' escape back into one single quote. A value that does not start and
# end with a single quote is returned unchanged, so a hand-written B_FRANK still compares as written.
unquote_rendered() {
  local v="$1"
  case "$v" in
    \'*)
      case "$v" in
        *\') ;;
        *) printf '%s' "$v"; return 0 ;;
      esac
      v=${v#\'}
      v=${v%\'}
      v=${v//\'\\\'\'/\'}
      printf '%s' "$v"
      ;;
    *)
      printf '%s' "$v"
      ;;
  esac
}
# normalize_path VALUE: VALUE with runs of / collapsed to one / and any trailing / stripped (a lone /
# kept), so a string comparison does not depend on how a path was spelled: --launcher <p>//frank
# against --prefix <p>/ is still the installed binary's own path. Trailing newlines are bytes like any
# other here: the x sentinel inside and at every caller keeps $(...) from stripping them, so a path
# ending in a newline-named component never compares equal to the path without that component.
normalize_path() {
  local p
  p=$(printf '%s' "$1" | sed -e 's|//*|/|g'; printf x)
  p=${p%x}
  while [ -n "${p%/}" ] && [ "${p%/}" != "$p" ]; do
    p=${p%/}
  done
  printf '%s' "$p"
}
write_launcher() {
  local tmp real link hops marker owned implicit_refresh launcher_norm real_norm target existing_bin existing_norm
  implicit_refresh=0
  if [ -z "$launcher" ]; then
    # --prefix given with no explicit destination: only a refresh of the implicit candidate is
    # allowed, and only when it already carries the generated marker and its B_FRANK already names
    # this $prefix/frank (both checked below, once the symlink chain is resolved). Adopting the
    # candidate here lets the resolution, self-wrap, and ownership checks below run unchanged;
    # implicit_refresh blocks creating it when absent/unowned or naming another prefix.
    implicit_refresh=1
    launcher=$HOME/.local/bin/frank
  fi
  [ -f "$root/tools/launcher/frank.sh" ] || return 0
  [ "$implicit_refresh" -eq 1 ] || mkdir -p "$(dirname "$launcher")" || exit 1
  # Resolve the symlink chain to the real file (no readlink -f: macOS lacks it). The Frank home's ~/.local/bin/frank is
  # a symlink to the real one, and the caller on PATH must reach the same script.
  real=$launcher
  hops=0
  while [ -L "$real" ]; do
    hops=$((hops + 1))
    if [ "$hops" -gt 16 ]; then
      echo "install.sh: $launcher is a symlink cycle; left it alone" >&2
      return 0
    fi
    # readlink -n: no trailing newline for $() to strip around the target. The x sentinel is appended only
    # on success (printf runs only when readlink did, via &&), so a failed readlink is caught here and leaves
    # $real untouched instead of resolving onward from a bogus or empty link value.
    if ! link=$(readlink -n "$real" 2>/dev/null && printf x); then
      echo "install.sh: cannot readlink $real; left it alone" >&2
      return 0
    fi
    link=${link%x}
    case "$link" in
      /*) real=$link ;;
      *) real=$(dirname "$real")/$link ;;
    esac
  done
  # The launcher cannot wrap itself: a launcher path that, after normalize_path on both operands,
  # string-equals $prefix/frank is the installed binary's own path even when that file does not exist
  # yet, so there is nothing to write there. Where the installed binary exists, the -ef identity
  # (same device and inode, hard links included) says the resolved launcher is that binary, so there
  # is nothing to write either.
  launcher_norm=$(normalize_path "$launcher"; printf x); launcher_norm=${launcher_norm%x}
  real_norm=$(normalize_path "$real"; printf x); real_norm=${real_norm%x}
  target=$(normalize_path "$prefix/frank"; printf x); target=${target%x}
  if { [ "$implicit_refresh" -eq 0 ] && [ "$launcher_norm" = "$target" ]; } || [ "$real_norm" = "$target" ]; then
    echo "install.sh: $launcher is the installed binary path; no launcher written" >&2
    return 0
  fi
  if [ -e "$prefix/frank" ] && [ "$real" -ef "$prefix/frank" ]; then
    echo "install.sh: $real is the installed binary; no launcher written" >&2
    return 0
  fi
  # Own it or refuse: only the generated marker, exactly on line 2 — the same check tools/install-verify.sh
  # makes before it runs a launcher. An unmarked file (hand-written, the older script's shape included, a
  # compiled binary, a directory) is left alone, and --force does not bypass this refusal.
  marker='# frank launcher: written and rewritten by tools/install.sh, never edited by hand.'
  owned=0
  if [ -f "$real" ] && [ "$(sed -n 2p "$real" 2>/dev/null)" = "$marker" ]; then
    owned=1
  fi
  if [ -e "$real" ] && [ "$owned" -eq 0 ]; then
    echo "install.sh: $real is not a frank launcher; left it alone" >&2
    return 0
  fi
  if [ "$implicit_refresh" -eq 1 ] && [ "$owned" -eq 0 ]; then
    echo "install.sh: --prefix given without --launcher or FRANK_LAUNCHER; the implicit launcher was left alone" >&2
    return 0
  fi
  if [ "$implicit_refresh" -eq 1 ]; then
    # A marked implicit launcher naming another prefix is the live launcher: a --prefix scratch run
    # under a live HOME must refresh a launcher only when its B_FRANK already is this prefix's frank.
    # Compare the values, not the literals: unquote render's quoting on the stored side, normalize
    # both sides, so an existing '/a/b/frank' refreshes under a prefix spelled /a//b (and the reverse).
    # Anything else is left byte-identical.
    existing_bin=$(sed -n 's/^B_FRANK=//p' "$real" 2>/dev/null | head -n 1 || true)
    existing_bin=$(unquote_rendered "$existing_bin"; printf x); existing_bin=${existing_bin%x}
    existing_norm=$(normalize_path "$existing_bin"; printf x); existing_norm=${existing_norm%x}
    if [ "$existing_norm" != "$target" ]; then
      echo "install.sh: --prefix given without --launcher or FRANK_LAUNCHER; the implicit launcher names a different frank, so it was left alone" >&2
      return 0
    fi
  fi
  mkdir -p "$(dirname "$real")" || exit 1
  tmp="$real.$$.new"
  # Save the prior EXIT trap (install_row_on_exit) and chain it via install_row_chain_cleanup:
  # this staging cleanup runs first, then the saved handler runs with the original exit code.
  # The EXIT trap carries the staging path as a shell-quoted literal snapshot (render), not "$tmp"
  # expanded at exit time, when the local may already be gone. TERM exits 143, which runs the
  # EXIT trap, so it chains the same way.
  local prev_exit
  prev_exit=$(trap -p EXIT || true)
  case "$prev_exit" in
    *"install_row_on_exit"*) trap "install_row_chain_cleanup $(render "$tmp")" EXIT ;;
    *) trap "rm -f -- $(render "$tmp")" EXIT ;;
  esac
  trap 'exit 143' TERM
  # The values reach awk through the environment: awk -v would read the backslash in '\'' as an escape.
  LAUNCHER_BIN=$(render "$prefix/frank") LAUNCHER_HOME=$(render "$HOME") LAUNCHER_AGENT=$(render "$agent_dir") awk '
    {
      line = $0; out = ""
      while (match(line, /@BIN@|@HOME@|@AGENT_DIR@/)) {
        out = out substr(line, 1, RSTART - 1)
        hit = substr(line, RSTART, RLENGTH)
        if (hit == "@BIN@") out = out ENVIRON["LAUNCHER_BIN"]
        else if (hit == "@HOME@") out = out ENVIRON["LAUNCHER_HOME"]
        else out = out ENVIRON["LAUNCHER_AGENT"]
        line = substr(line, RSTART + RLENGTH)
      }
      print out line
    }' "$root/tools/launcher/frank.sh" > "$tmp" || { rm -f "$tmp"; exit 1; }
  chmod 755 "$tmp" || { rm -f "$tmp"; exit 1; }
  # A rename is atomic: a reader sees the old file or the new one, and a symlinked launcher stays a symlink to it.
  mv -f "$tmp" "$real" || { rm -f "$tmp"; exit 1; }
  # The staging file was renamed away; restore the traps saved on entry so neither the staging
  # cleanup nor a lost install-row handler outlives this function.
  trap - EXIT TERM
  case "$prev_exit" in *"install_row_on_exit"*) trap install_row_on_exit EXIT ;; esac
  echo "installed launcher $real"
}

# The install's rss: land-branch.sh --install-rss measures the installed binary once and writes its row to installs.tsv.
# A measure that does not finish leaves no row and does not fail the install. A full install with --prefix is a build for another
# place, so it records nothing here.
record_install_rss() {
  [ -x "$prefix/frank" ] || return 0
  # Our durable row first (outcome ok, rss unmeasured here so `-`/`-` in cols 3-4); the land-branch
  # delegation below keeps its shape and failure-swallowing: it may add its own rss row, or none.
  record_install_row ok
  [ "$extra_tools" -eq 1 ] || return 0
  [ -x "$root/tools/land-branch.sh" ] || return 0
  env FRANK_CODING_AGENT_DIR="$agent_dir" "$root/tools/land-branch.sh" --install-rss "$prefix/frank" || echo "install.sh: the install rss measure did not finish; the installs.tsv ok row for this install stands" >&2
}

if [ "$seed_only" -eq 1 ]; then
  [ -x "$prefix/frank" ] || { echo "install.sh: $prefix/frank is missing or not executable; --seed-only needs a frank installed in $prefix" >&2; exit 1; }
  # frank host update runs this step on a peer after its own install step, which already put this build's assets/
  # (with old-frank) beside the programs, in the flat bin dir or the new generation. Frank reads the built-in themes,
  # the web panel page and the bundled extensions from <binary dir>/assets, so the build's tree goes there whole.
  assets=$prefix/assets
  [ ! -e "$prefix/.frank-install/current" ] || assets=$prefix/.frank-install/current/assets
  # A run cut off between the two renames below left the tree under $assets.old only: put it back first.
  if [ ! -e "$assets" ] && [ -d "$assets.old" ]; then mv "$assets.old" "$assets"; fi
  rm -rf "$assets.new"
  cp -a "$assets_src" "$assets.new"
  if [ "$assets_src" = "$root/assets" ] || [ ! -d "$assets_src/old-frank" ]; then
    rm -rf "$assets.new/old-frank"
    cp -a "$root/crates/frank-sidebar/assets" "$assets.new/old-frank"
  fi
  # $assets.old is deleted only here, once $assets.new is complete, and again after the new tree is in place.
  rm -rf "$assets.old"
  if [ -e "$assets" ]; then mv "$assets" "$assets.old"; fi
  mv "$assets.new" "$assets"
  rm -rf "$assets.old"
  exec "$prefix/frank" init --seed-from "$assets_src" --installed-seed
fi

BINS=$(awk '/^(pub )?const BINARIES: /{f=1} f{print} f && /\];/{exit}' "$root/crates/frank-update/src/update.rs" | tr ',' '\n' | sed -n 's/.*"\([^"]*\)".*/\1/p' | tr '\n' ' ')
if [ -z "$(echo $BINS)" ]; then
  echo "install.sh: no BINARIES list in crates/frank-update/src/update.rs" >&2
  exit 1
fi

cd "$root"
if [ "$prebuilt" -eq 0 ]; then
  if ! command -v cc >/dev/null 2>&1; then
    if [ "$(uname -s)" = Darwin ]; then
      echo "install.sh: no C compiler (cc); run xcode-select --install, then run this script again" >&2
    else
      echo "install.sh: no C compiler (cc); install the build-essential (Debian, Ubuntu) or base-devel (Arch) package, then run this script again" >&2
    fi
    exit 1
  fi
  # A cargo on PATH is used when it is at least the workspace rust-version in Cargo.toml (1.90: the highest rust-version of a package the
  # build resolves, tree-sitter-language). An older cargo, such as apt's 1.75, is treated as no cargo. Without a usable one, ~/.cargo/bin/cargo
  # is used if it is that new too; otherwise a private toolchain goes into $root/target/toolchain, so nothing outside the checkout changes.
  cargo_new_enough() {
    local have floor
    have=$("$1" --version 2>/dev/null | sed -n 's/^cargo \([0-9][0-9]*\)\.\([0-9][0-9]*\).*/\1 \2/p')
    floor=$(sed -n 's/^rust-version = "\([0-9][0-9]*\)\.\([0-9][0-9]*\)".*/\1 \2/p' "$root/Cargo.toml" | head -1)
    [ -n "$have" ] && [ -n "$floor" ] && [ $(( ${have% *} * 1000 + ${have#* } )) -ge $(( ${floor% *} * 1000 + ${floor#* } )) ]
  }
  if ! command -v cargo >/dev/null 2>&1 || ! cargo_new_enough cargo; then
    if [ -x "$HOME/.cargo/bin/cargo" ] && cargo_new_enough "$HOME/.cargo/bin/cargo"; then
      PATH="$HOME/.cargo/bin:$PATH"
    else
      toolchain="$root/target/toolchain"
      export RUSTUP_HOME="$toolchain/rustup" CARGO_HOME="$toolchain/cargo"
      if [ -x "$CARGO_HOME/bin/cargo" ]; then
        echo "install.sh: using the private Rust toolchain in $toolchain"
      else
        echo "install.sh: no cargo found; installing a private Rust toolchain into $toolchain"
        curl --proto '=https' --tlsv1.2 -sSf "${FRANK_RUSTUP_URL:-https://sh.rustup.rs}" | sh -s -- -y --no-modify-path --profile minimal
      fi
      PATH="$CARGO_HOME/bin:$PATH"
    fi
    export PATH
  fi
  # omp 2026-12-21: ~/.cargo/config.toml caps direct cargo at jobs=4. A build through tools/build-slot.sh takes its own claim and
  # job count (only in a git worktree and not already inside a claim); a direct build (outside a git worktree, nested claim or no build-slot.sh) uses all cores unless the caller set a job count.
  target_dir=""
  if ! wtroot=$(git -C "$root" rev-parse --show-toplevel 2>/dev/null); then
    if [ -z "${FRANK_BUILD_SHA:-}" ]; then
      refusal=$(git -C "$root" rev-parse --show-toplevel 2>&1 >/dev/null || true)
      reason=${refusal%%$'\n'*}
      echo "install.sh: git cannot read $root: $reason" >&2
      case "$refusal" in
        *"dubious ownership"*) echo "install.sh: mend it with: git config --global --add safe.directory $(render "$root")" >&2 ;;
        *) echo "install.sh: build from a git clone, or set FRANK_BUILD_SHA=<sha>" >&2 ;;
      esac
      exit 1
    fi
    wtroot=""
  fi
  if [ -x "$root/tools/build-slot.sh" ] && [ -z "${BUILD_SLOT_HOLDER:-}" ] && [ -n "$wtroot" ]; then
    # build-slot rekeys an unset or shared-warm CARGO_TARGET_DIR to the worktree's target for a holder other than update (tools/build-slot.sh:1063-1075);
    # as a child it cannot change this script's environment, so read the binaries from the directory it writes.
    warm=${BUILD_WARM_TARGET:-${LAND_STATE:-/tmp/frank-land}/target}
    if [ -z "${CARGO_TARGET_DIR:-}" ] || [ "${CARGO_TARGET_DIR:-}" = "$warm" ]; then
      target_dir="$wtroot/target"
    else
      target_dir="$CARGO_TARGET_DIR"
    fi
    # The install needs all ten BINARIES, so pin the copy-back set the way frank update does (crates/frank-update/src/update.rs:427-428); build.remote.copyBackBins would otherwise trim what a remote build returns.
    BUILD_SLOT_COPY_BACK="$BINS" "$root/tools/build-slot.sh" "install-$$" cargo build --profile dist -p frank-cli -p frank-daemon-bin -p frank-panel-bin -p frank-chan -p frank-factory -p frank-ext
  else
    export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 8)}"
    cargo build --profile dist -p frank-cli -p frank-daemon-bin -p frank-panel-bin -p frank-chan -p frank-factory -p frank-ext
  fi
fi

inst=$BINS
if [ "$prebuilt" -eq 1 ]; then
  if [ -n "$prebuilt_dir" ]; then
    bindir="$prebuilt_dir"
    inst=""
    for name in $BINS; do
      if [ -f "$bindir/$name" ]; then inst="$inst $name"; fi
    done
    missing=""
    for name in frank frank-daemon; do
      [ -f "$bindir/$name" ] || missing="$missing $name"
    done
    if [ -n "$missing" ]; then
      echo "install.sh: missing required binaries in $bindir:$missing" >&2
      exit 1
    fi
  else
    bindir="$root/target/dist"
  fi
else
  bindir="${target_dir:-${CARGO_TARGET_DIR:-$root/target}}/dist"
fi

missing=""
for name in $inst; do
  [ -f "$bindir/$name" ] || missing="$missing $name"
done
if [ -n "$missing" ]; then
  echo "install.sh: not built:$missing (looked in $bindir)" >&2
  exit 1
fi

# The build sha is the one frank prints. frank-build-stamp stamps frank, frank-daemon and frank-panel from one build script,
# and frank-chan keeps its own copy, so a binary that prints another sha is a stale or foreign build, and copying it would mix builds on the prefix.
# A binary that prints no sha is not stamped and is not compared. Checked here, before the first copy below.
# crates/frank-panel/build.rs stamps like frank-chan, so a binary stamped `unknown` is a failed build sha, not a missing one:
# the frank sha must not be `unknown` or empty, and every other binary's `unknown` is compared like any other sha.
# A second argument goes to the binary after --version.
build_sha_of() {
  local got
  got=$("$1" --version ${2+"$2"} </dev/null 2>/dev/null | head -n 1 | sed -n 's/.*(\([^()]*\))[[:space:]]*$/\1/p' || true)
  printf '%s\n' "$got"
}
# --verbose: a lone `frank --version` reads no settings, so only this form fails on a build that refuses them.
expect_sha=$(build_sha_of "$bindir/frank" --verbose)
if [ -z "$expect_sha" ] || [ "$expect_sha" = unknown ]; then
  echo "install.sh: $bindir/frank --version --verbose printed no build sha; nothing was copied" >&2
  exit 1
fi
mixed=""
for name in $inst; do
  got=$(build_sha_of "$bindir/$name")
  if [ -n "$got" ] && [ "$got" != "$expect_sha" ]; then
    mixed="$mixed $name $got"
  fi
done
if [ -n "$mixed" ]; then
  echo "install.sh: the build is mixed: frank is $expect_sha but these differ (name sha):$mixed; nothing was copied" >&2
  exit 1
fi

# The daemon dir is the daemon.dir key of the agent dir's settings.toml, read the way frank update reads it:
# empty means daemon/ under the agent dir, ~ expands, a relative value resolves against the agent dir.
agent_dir=$(frank_agent_dir)
daemon_setting=$(awk -F"[\"']" '/^\[daemon\]/{s=1;next} /^\[/{s=0} s && /^[[:space:]]*dir[[:space:]]*=/{print $2; exit}' "$agent_dir/settings.toml" 2>/dev/null || true)
case "$daemon_setting" in
  "") daemon_dir="$agent_dir/daemon" ;;
  "~") daemon_dir="$HOME" ;;
  "~/"*) daemon_dir="$HOME/${daemon_setting#\~/}" ;;
  /*) daemon_dir="$daemon_setting" ;;
  *) daemon_dir="$agent_dir/$daemon_setting" ;;
esac
ran_build=$(sed -n 's/.*"build": *"\([^"]*\)".*/\1/p' "$daemon_dir/activation.json" 2>/dev/null | head -1 || true)

# keeps_prev NAME: 1 keeps the existing NAME.prev. That is a frank-daemon whose --version sha is not
# the build activation.json names (or cannot be read): the daemon never ran it. 0 rotates the live binary.
keeps_prev() {
  local name="$1" live_sha
  [ "$name" = frank-daemon ] && [ -n "$ran_build" ] || return 0
  live_sha=$("$prefix/$name" --version 2>/dev/null | head -1 | sed -n 's/.*(\([^()]*\))[[:space:]]*$/\1/p' || true)
  [ "$live_sha" = "$ran_build" ] && return 0
  return 1
}

# Every guard runs before the first copy, so a refusal leaves the prefix as it was. A marker the
# previous run of this script wrote is what tells our old install apart from another frank; without
# it a refusal is the only safe answer.
marker="$prefix/.frank-installed"
# owned NAME: true when prefix/NAME belongs to this script's install, by the rule frank uninstall uses
# (crates/frank-update/src/uninstall.rs:161-176): the marker makes every existing BINARIES name ours; without it, only a symlink into .frank-install is ours.
owned() {
  local dest="$prefix/$1" target
  if [ -f "$marker" ]; then return 0; fi
  [ -L "$dest" ] || return 1
  target=$(readlink "$dest" 2>/dev/null || true)
  case "/$target/" in *"/.frank-install/"*) return 0 ;; esac
  return 1
}
for name in $inst; do
  dest="$prefix/$name"
  if [ -e "$dest" ] && [ ! -f "$marker" ] && [ "$force" -eq 0 ]; then
    echo "install.sh: $dest exists and this script did not install it; pass --force to overwrite it" >&2
    exit 1
  fi
done
# BINARIES this install does not place (a pair --prebuilt DIR omits the other seven) that the prefix holds as files not ours.
# The marker written below makes frank uninstall claim every BINARIES name in the prefix, so when one of these is present the marker is left unwritten;
# the installed links into .frank-install still belong to this install without it.
stray=""
for name in $BINS; do
  case " $inst " in *" $name "*) continue ;; esac
  for f in "$name" "$name.prev"; do
    if { [ -e "$prefix/$f" ] || [ -L "$prefix/$f" ]; } && ! owned "$f"; then
      stray="$stray $f"
    fi
  done
done

mkdir -p "$prefix"
# An install is a generation. Every binary, assets/ and tools/ of one build are staged together under
# .frank-install/generations/<stamp>-<pid>, then one symlink flip publishes the set: .frank-install/current names the
# selected generation, and each NAME, assets and tools in the prefix is a symlink into current. A failure before the
# flip leaves the old generation selected; a staged directory that is never published is selected by nothing.
fi_dir="$prefix/.frank-install"
gens="$fi_dir/generations"
mkdir -p "$gens"
stamp=$(date +%Y%m%d%H%M%S)
# mv replaces a symlink to a directory in place only with -h (BSD, macOS) or -T (GNU); without it mv moves the source inside the directory.
if [ "$(uname -s)" = Darwin ]; then mv_flat=-h; else mv_flat=-T; fi

# publish GEN: point current at generations/GEN. A temp link is renamed over current, so a reader sees the old generation or the new one.
publish() {
  ln -s "generations/$1" "$fi_dir/.current.$$"
  mv -f "$mv_flat" "$fi_dir/.current.$$" "$fi_dir/current"
}
# link_current NAME: point prefix/NAME at current's NAME; the rename replaces a flat file or an older link.
link_current() {
  ln -s ".frank-install/current/$1" "$prefix/.$1.link.$$"
  mv -f "$prefix/.$1.link.$$" "$prefix/$1"
}
# set_prev NAME TARGET: point prefix/NAME.prev at TARGET (relative to prefix), replacing a flat file or an older link.
set_prev() {
  ln -s "$2" "$prefix/.$1.prev.$$"
  mv -f "$prefix/.$1.prev.$$" "$prefix/$1.prev"
}

# A flat install (the layout before generations) has real files at the prefix names. The candidate below is
# staged first, so a staging failure leaves the flat prefix untouched and serving. Conversion then snapshots
# the flat set into generations/legacy-<stamp> by copying (the prefix names keep resolving throughout),
# publishes that snapshot, and only then replaces the flat names with symlinks through current; current flips
# directly from the snapshot to the candidate at the end. A current already naming a legacy snapshot is a
# conversion a previous run began and did not finish: the snapshot is rebuilt from the prefix names as they
# now resolve (flat files, or symlinks through that snapshot) and the same steps resume.
legacy=0
for name in $inst; do
  if [ -f "$prefix/$name" ] && [ ! -L "$prefix/$name" ]; then legacy=1; fi
done
case "$(readlink "$fi_dir/current" 2>/dev/null || true)" in
  generations/legacy-*) legacy=1 ;;
esac

# Stage the new generation. Nothing it holds is live until publish.
stage="$gens/$stamp-$$"
mkdir "$stage"
# On Darwin each staged binary is an APFS clone (cp -c): its own inode over shared blocks, so staging costs no bytes until one changes. Any other filesystem, or a volume that refuses the clone, gets a plain copy.
stage_clone=0
if [ "$(uname -s)" = Darwin ]; then stage_clone=1; fi
for name in $inst; do
  # One ordinary copy unless the clone succeeded: a failed clone is retried once as a copy, and a failed copy reports its own error.
  if [ "$stage_clone" = 1 ] && cp -c "$bindir/$name" "$stage/$name" 2>/dev/null; then :; else cp "$bindir/$name" "$stage/$name"; fi
  chmod 755 "$stage/$name"
done
cp -a "$assets_src" "$stage/assets"
# The panel reads <dir of the executable>/assets/old-frank, filled here as frank update fills it.
if [ "$assets_src" = "$root/assets" ] || [ ! -d "$assets_src/old-frank" ]; then
  rm -rf "$stage/assets/old-frank"
  cp -a "$root/crates/frank-sidebar/assets" "$stage/assets/old-frank"
fi
mkdir "$stage/tools"
for rel in $SCRIPTS; do
  file=${rel##*/}
  cp "$root/$rel" "$stage/tools/$file"
  chmod 755 "$stage/tools/$file"
done

if [ "$legacy" -eq 1 ]; then
  snap="$gens/legacy-$stamp"
  mkdir "$snap"
  for name in $inst; do
    for f in "$name" "$name.prev"; do
      if [ -f "$prefix/$f" ]; then
        if [ -L "$prefix/$f" ]; then
          cp "$prefix/$f" "$snap/$f"
        else
          cp -l "$prefix/$f" "$snap/$f" 2>/dev/null || cp "$prefix/$f" "$snap/$f"
        fi
      fi
    done
  done
  for d in assets tools; do
    # A run interrupted between moving a real tree aside and renaming its symlink in left the tree at
    # .<tree>.old.<pid>: put it back under its name before snapshotting, so the name resolves again.
    if [ ! -e "$prefix/$d" ] && [ ! -L "$prefix/$d" ]; then
      for aside in "$prefix/.${d}.old."*; do
        if [ -e "$aside" ]; then mv "$aside" "$prefix/$d"; break; fi
      done
    fi
    if [ -d "$prefix/$d" ]; then
      mkdir "$snap/$d"
      cp -R "$prefix/$d/." "$snap/$d/"
    fi
  done
  # Publish the complete snapshot first. The flat names still resolve on their own, so nothing is missing
  # while the symlinks below are prepared; each replacement is a rename over the old name.
  publish "legacy-$stamp"
  for name in $inst; do
    if [ -f "$snap/$name" ]; then link_current "$name"; fi
    if [ -f "$snap/$name.prev" ]; then
      set_prev "$name" ".frank-install/generations/legacy-$stamp/$name.prev"
    fi
  done
  for d in assets tools; do
    if [ -d "$snap/$d" ] && [ -d "$prefix/$d" ] && [ ! -L "$prefix/$d" ]; then
      ln -s ".frank-install/current/$d" "$prefix/.$d.link.$$"
      mv "$prefix/$d" "$prefix/.${d}.old.$$"
      if ! mv -f "$prefix/.$d.link.$$" "$prefix/$d"; then
        mv "$prefix/.${d}.old.$$" "$prefix/$d"
        rm -f "$prefix/.$d.link.$$"
        echo "install.sh: could not replace $prefix/$d with a symlink; the flat tree is restored" >&2
        exit 1
      fi
      rm -rf "$prefix/.${d}.old.$$"
    fi
  done
fi

# NAME.prev is the generation the live binary came from, and only when the daemon last ran it (keeps_prev).
# Otherwise the existing NAME.prev link is left as it is.
old_gen=$(readlink "$fi_dir/current" 2>/dev/null || true)
for name in $inst; do
  if [ -n "$old_gen" ] && [ -e "$prefix/$name" ] && keeps_prev "$name"; then
    set_prev "$name" ".frank-install/$old_gen/$name"
  fi
done

publish "$stamp-$$"
for name in $inst; do
  link_current "$name"
  echo "installed $prefix/$name"
done
for d in assets tools; do
  [ -e "$prefix/$d" ] || [ -L "$prefix/$d" ] || ln -s ".frank-install/current/$d" "$prefix/$d"
done
if [ -z "$stray" ]; then
  printf 'installed by tools/install.sh\n' > "$marker"
  # Line 2 names the checkout, so frank uninstall can tell the person where it is. A prebuilt install has no checkout to name.
  if [ "$prebuilt" -eq 0 ]; then
    printf 'source %s\n' "$root" >> "$marker"
  fi
else
  echo "install.sh: $prefix holds files this install did not install and does not include:$stray; left $marker unwritten so frank uninstall does not claim them" >&2
fi
for rel in $SCRIPTS; do
  echo "installed $prefix/tools/${rel##*/}"
done

# The Frank unit launcher runs from this checkout: a symlink, so the repo copy is the only copy (no second file to drift).
if [ "$extra_tools" -eq 1 ]; then
  ln -sfn "$root/tools/launch-unit.sh" "$prefix/launch-unit" || exit 1
  echo "linked $prefix/launch-unit -> $root/tools/launch-unit.sh"
fi

# An explicit --launcher/FRANK_LAUNCHER is written pointing at this $prefix/frank. With --prefix and
# neither, write_launcher refreshes only an already-marked implicit launcher already naming this
# prefix (first-upgrade bootstrap) and otherwise publishes nothing. $launcher already holds the
# env/--launcher/no-prefix resolution.
write_launcher

case ":$PATH:" in
  *":$prefix:"*) ;;
  *)
    # A default-prefix install puts its line in the startup file of $SHELL (bash sets an unset SHELL to the login shell); fish, --prefix and the operator's own
    # install keep the message only.
    rc=""
    case "$prefix_given$extra_tools:$(basename "${SHELL:-}")" in
      00:zsh) rc=$HOME/.zshrc ;;
      00:bash) if [ "$(uname -s)" = Darwin ]; then rc=$HOME/.bash_profile; else rc=$HOME/.bashrc; fi ;;
      00:fish) ;;
      00:*) rc=$HOME/.profile ;;
    esac
    if [ -z "$rc" ]; then
      echo "$prefix is not on PATH: add it to your shell's startup file, then open a new shell"
    elif grep -q -F '# added by frank tools/install.sh' "$rc" 2>/dev/null; then
      echo "$rc already adds $prefix to PATH; a new shell picks it up"
    else
      printf 'export PATH="%s:$PATH" # added by frank tools/install.sh\n' "$prefix" >> "$rc"
      echo "added $prefix to PATH in $rc; a new shell picks it up"
    fi
    ;;
esac

# Seeds the shipped seats, skills and playbooks from this clone's assets/ into the agent directory this user's frank reads.
# A --prefix install is a build for another place, so it seeds nothing here (--seed-only seeds it alone and exits above);
# a seed failure is a warning, the install is complete.
if [ "$prefix_given" -eq 0 ]; then
  "$prefix/frank" init --seed-from "$assets_src" --installed-seed || echo "install.sh: seeding the agent directory failed; run $prefix/frank init --seed-from $assets_src --installed-seed" >&2
fi
"$prefix/frank" --version
if [ -x "$prefix/frank-print" ]; then "$prefix/frank-print" --version; fi
if [ "$prefix_given" -eq 0 ]; then
  record_install_rss
fi

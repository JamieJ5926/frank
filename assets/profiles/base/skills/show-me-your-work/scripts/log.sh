#!/usr/bin/env bash
# Append a well-formed row to a show-me-your-work decision log (TSV).
# Usage: log.sh <logfile> <phase> <decision> <why> <evidence> <result>
set -euo pipefail

if [ "$#" -ne 6 ]; then
	printf 'usage: log.sh <logfile> <phase> <decision> <why> <evidence> <result>\n' >&2
	exit 1
fi

logfile_arg="$1"
shift

logdir="$(dirname "$logfile_arg")"
if [ -n "$logdir" ] && [ "$logdir" != "." ] && [ ! -d "$logdir" ]; then
	mkdir -p "$logdir"
fi

# Canonicalize the log path BEFORE locking and appending: resolve the
# parent directory physically and follow the final component's symlink
# chain, so a writer via a symlink and a writer via the real path derive
# the same lockdir and append to the same file. Without this they take
# different locks and can both pass the emptiness check (two headers).
# `readlink` is used only when present (guarded so a PATH without it
# reaches the unresolved-symlink refusal below instead of dying here
# under `set -e`); a not-yet-existing final component is fine, the
# append creates it. Both parent lookups use `cd -P --`: a logical cd
# collapses `..` textually before following a symlinked directory
# and would resolve `jump/../log.tsv` (jump -> other/child) to
# outer/log.tsv instead of the true other/log.tsv.
base="${logfile_arg##*/}"
canon_dir="$(cd -P -- "$logdir" 2>/dev/null && pwd -P)" || canon_dir="$logdir"
canon="$canon_dir/$base"
hops=0
while [ -L "$canon" ] && [ "$hops" -lt 40 ]; do
	target="$(readlink "$canon" 2>/dev/null)" || break
	case "$target" in
		/*) canon="$target" ;;
		*) canon="${canon%/*}/$target" ;;
	esac
	# Re-resolve the parent physically in case the target held `..`.
	parent_dir="$(cd -P -- "${canon%/*}" 2>/dev/null && pwd -P)" || break
	canon="$parent_dir/${canon##*/}"
	hops=$((hops + 1))
done
# If $canon is still a symlink, resolution failed above (readlink
# missing or failing, the 40-hop bound exceeded, or a dangling oddity
# whose parent did not resolve). Locking/appending under the alias
# spelling would take alias.lockdir while a direct writer takes
# real.lockdir, and both could append a header. Refuse BEFORE any
# locking: nothing appended, no lockdir taken or left.
if [ -L "$canon" ]; then
	printf 'log.sh: error: unresolved symlink %s (could not resolve to a physical target; readlink missing/failing or hop bound exceeded); refusing to append
' "$canon" >&2
	exit 1
fi
logfile="$canon"

# Two writers can both find the log empty, so the header must not go in by
# check-then-write alone: the header decision, the header append and the
# row append all happen under one exclusive lock. There is exactly ONE
# lock mechanism for every writer: an atomic `mkdir "$logfile.lockdir"`
# spin-lock on the canonical log path, bounded at ~5s. (An earlier
# flock/perl/mkdir cascade let writers taking different lock types miss
# contention with each other and append two headers; there is no second
# lock type left to miss.) A writer killed while holding the lockdir
# (e.g. kill -9, which no trap can catch) leaves a stale lockdir; later
# writers then refuse after the bound rather than risk a duplicate
# header -- accepted trade-off, the one-header invariant wins. On
# refusal log.sh exits nonzero WITHOUT appending: never an unlocked
# append. There is no mktemp/ln path: a refused mktemp previously
# exited under `set -e` before the row append and dropped the row, and
# the mkdir lock needs only the same writable logdir the append itself
# needs.
HEADER='ts	phase	decision	why	evidence	result'

ts="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
# Strip tabs/newlines/CR so cells stay on one line, and prefix any cell
# whose first char a spreadsheet would parse as a formula (=, +, -, @)
# with a single quote. The skill expects this log to be read in
# spreadsheets, so attacker-controlled evidence (PR titles, filenames,
# generated text) must not become formula execution when a reviewer
# opens the file.
clean() {
	local v
	v=$(printf '%s' "$1" | tr '\t\n\r' '   ')
	case "$v" in
		=*|+*|-*|@*) printf "'%s" "$v" ;;
		*) printf '%s' "$v" ;;
	esac
}
row="$(printf '%s\t%s\t%s\t%s\t%s\t%s\n' \
	"$ts" "$(clean "$1")" "$(clean "$2")" "$(clean "$3")" "$(clean "$4")" "$(clean "$5")")"

append_header_and_row() {
	local created=0
	[ -e "$logfile" ] || created=1
	if [ ! -s "$logfile" ]; then
		printf '%s\n' "$HEADER" >>"$logfile"
	fi
	if [ "$created" = 1 ]; then
		chmod 0644 "$logfile" 2>/dev/null || printf 'log.sh: could not chmod 0644 %s
' "$logfile" >&2
	fi
	printf '%s\n' "$row" >>"$logfile"
}

# Serialize header+row under the single mkdir lockdir on the canonical
# path. Released on every exit path (EXIT trap + explicit release).
LOCKDIR="${logfile}.lockdir"
have_lock=0
release_lock() {
	if [ "$have_lock" = 1 ]; then
		rmdir "$LOCKDIR" 2>/dev/null || true
		have_lock=0
	fi
}
trap release_lock EXIT

if ! command -v mkdir >/dev/null 2>&1; then
	printf 'log.sh: error: no usable lock (mkdir) for %s; refusing to append without a lock\n' "$logfile" >&2
	exit 1
fi
# Atomic mkdir spin-lock, bounded at ~5s (50 tries x 0.1s). mkdir is
# atomic on every filesystem log.sh targets. Sleep failures are
# non-fatal: in a PATH without sleep the loop must fall through to the
# refusal below, not die under `set -e` before the warning prints.
tries=0
while [ "$tries" -lt 50 ]; do
	if mkdir "$LOCKDIR" 2>/dev/null; then
		have_lock=1
		break
	fi
	tries=$((tries + 1))
	sleep 0.1 2>/dev/null || sleep 1 2>/dev/null || true
done

if [ "$have_lock" = 0 ]; then
	printf 'log.sh: error: no usable lock (mkdir lockdir %s held past the ~5s bound) for %s; refusing to append without a lock\n' "$LOCKDIR" "$logfile" >&2
	exit 1
fi

append_header_and_row
release_lock

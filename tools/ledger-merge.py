#!/usr/bin/env python3
import csv, io, os, re, shlex, subprocess, sys

def driver_string():
    # Resolve the script from the repo git runs the driver in, never from the path that ran --install:
    # a scratch/trunk worktree path baked into shared config silently breaks every ledger merge once
    # that worktree is removed. %A/%O/%B sit in the working tree of the repo being merged.
    return (
        'python3 "$(git rev-parse --show-toplevel)/tools/ledger-merge.py" %A %O %B %A merge-driver'
        " || { git merge-file --marker-size=%L -L ours -L base -L theirs %A %O %B; exit 1; }"
    )


if sys.argv[1:2] == ["--install"]:
    repo = sys.argv[2] if len(sys.argv) > 2 else "."
    driver = driver_string()
    got = subprocess.run(
        ["git", "-C", repo, "config", "--get", "merge.fix-ledger.driver"],
        capture_output=True,
        text=True,
    )
    if got.returncode == 0 and got.stdout.strip() == driver:
        print("ledger-merge: merge.fix-ledger.driver already set")
        sys.exit(0)
    if got.returncode not in (0, 1):
        if got.stderr:
            sys.stderr.write(got.stderr)
        sys.exit(got.returncode or 1)
    setres = subprocess.run(
        ["git", "-C", repo, "config", "merge.fix-ledger.driver", driver],
        capture_output=True,
        text=True,
    )
    if setres.returncode != 0:
        if setres.stderr:
            sys.stderr.write(setres.stderr)
        sys.exit(setres.returncode or 1)
    print(f"ledger-merge: set merge.fix-ledger.driver in {repo}")
    sys.exit(0)

# Self-heal a stale driver config (best effort): only a real tools/ copy in a git repo qualifies,
# so the gate's embedded temp-dir copy is a no-op; a failed config write never fails the merge.
try:
    _here = os.path.dirname(os.path.abspath(__file__))
    if os.path.basename(_here) == "tools":
        _repo = os.path.dirname(_here)
        if subprocess.run(["git", "-C", _repo, "rev-parse", "--git-dir"], capture_output=True).returncode == 0:
            _want = driver_string()
            _got = subprocess.run(["git", "-C", _repo, "config", "--get", "merge.fix-ledger.driver"], capture_output=True, text=True)
            if _got.returncode != 0 or _got.stdout.strip() != _want:
                subprocess.run(["git", "-C", _repo, "config", "merge.fix-ledger.driver", _want], capture_output=True)
except Exception:
    pass

ours_p, base_p, theirs_p, out_p, unit = sys.argv[1:6]


def refuse(msg):
    print(f"root-land: REFUSED {unit}: {msg}", file=sys.stderr)
    sys.exit(1)


def table(path):
    with open(path, encoding="utf-8", newline="") as fh:
        text = fh.read()
    # A quote opened in one physical row and closed in the next still parses under strict=True, swallowing a row whole; every
    # record must consume exactly one physical line (reader.line_num after each record), so a blank line cannot cancel a
    # swallowed row in an aggregate count.
    rows = []
    # csv.reader ends a record at a bare CR as well as at LF or CRLF, so raw lines must split on the same three terminators.
    # Each piece keeps its own terminator, so a winning row is written back exactly as it was read.
    physical = re.findall(r"[^\r\n]*(?:\r\n|\r|\n)|[^\r\n]+\Z", text)
    try:
        reader = csv.reader(io.StringIO(text, newline=""), delimiter="\t", strict=True)
        prev_line = 0
        for fields in reader:
            if reader.line_num != prev_line + 1:
                refuse(f"ledger merge: {path}: record ending at physical line {reader.line_num} spans more than one line; a quoted field swallows a row")
            prev_line = reader.line_num
            rows.append((fields, physical[reader.line_num - 1]))
    except csv.Error as e:
        refuse(f"ledger merge: {path} is not well-formed TSV: {e}")
    if not rows:
        refuse(f"ledger merge: {path} is empty, no header row")
    header, header_raw = rows[0]
    if "fix" not in header or "done_when" not in header:
        refuse(f"ledger merge: {path} header has no fix/done_when column: {header!r}")
    fi, di = header.index("fix"), header.index("done_when")
    out = {}
    for lineno, (fields, raw) in enumerate(rows[1:], start=2):
        if not fields or all(not c.strip() for c in fields):
            continue
        if len(fields) > len(header):
            refuse(f"ledger merge: {path} line {lineno}: {len(fields)} fields, header has {len(header)}")
        padded = tuple(fields) + ("",) * (len(header) - len(fields))
        key = (padded[fi].strip(), padded[di].strip())
        if not key[0]:
            refuse(f"ledger merge: {path} line {lineno}: blank fix")
        if key in out and out[key][0] != padded:
            refuse(f'ledger merge: {path} carries two different rows for key {key[0]!r} | {key[1]!r}')
        out.setdefault(key, (padded, fields, raw))
    return header, out, header_raw


header, ours, header_raw = table(ours_p)
base_header, base, _ = table(base_p)
if base_header != header:
    refuse(f"ledger merge: header of {base_p} differs from {ours_p}: {base_header!r} vs {header!r}")
theirs_header, theirs, _ = table(theirs_p)
if theirs_header != header:
    refuse(f"ledger merge: header of {theirs_p} differs from {ours_p}: {theirs_header!r} vs {header!r}")
conflicts = []


def is_pure_move(side, key):
    # A row on `side` whose non-done_when fields equal base `key`'s row under a different done_when:
    # that side edited `key` by moving it, it did not delete `key` and add an unrelated row.
    # A side moved `key` only if it no longer has `key` itself: a twin row (same fix, another
    # done_when, identical other fields) still present must not make an unchanged side look moved.
    if key not in base or key in side:
        return False
    di = header.index("done_when")
    fix, done_when = key
    base_row = base[key][0]
    return any(
        k[0] == fix and k[1] != done_when and all(
            row[i] == base_row[i] for i in range(len(base_row)) if i != di
        )
        for k, (row, _fields, _raw) in side.items()
    )


def merged(key):
    in_base, in_ours, in_theirs = key in base, key in ours, key in theirs
    if in_base and not in_ours and not in_theirs:
        return None
    if in_base and not in_ours:
        if theirs[key][0] == base[key][0] and not is_pure_move(theirs, key):
            return None
        conflicts.append(key)
        return None
    if in_base and not in_theirs:
        if ours[key][0] == base[key][0] and not is_pure_move(ours, key):
            return None
        conflicts.append(key)
        return None
    if in_ours and in_theirs:
        o, t = ours[key][0], theirs[key][0]
        if o == t:
            return ours[key]
        if in_base and o == base[key][0]:
            return theirs[key]
        if in_base and t == base[key][0]:
            return ours[key]
        conflicts.append(key)
        return None
    if not in_base:
        # A moved row lands here under its new key. Move-vs-delete is a conflict whether the move
        # is pure or also edited other fields: accepting either side silently drops the other's change.
        # `fix` names the row; every other cell may be edited by the move or be blank. So this add is a
        # move when its side dropped a base row of the same fix, and a conflict when the other side
        # dropped that row too. A base row either side still carries at its old key was not moved away.
        for base_key in base:
            if base_key[0] == key[0] and base_key not in ours and base_key not in theirs:
                conflicts.append(base_key)
                return None
    return ours[key] if in_ours else theirs[key]


rows = []
for key in list(ours) + [k for k in theirs if k not in ours]:
    row = merged(key)
    if row is not None:
        rows.append(row[2])
if conflicts:
    for fix, done_when in conflicts:
        refuse(f'ledger row "{fix}" ({done_when}) was edited differently on both sides of the squash')
# Each winning line is written with its own terminator. Only a line that lacks one (EOF) and is followed by more rows gets a \n.
lines = [header_raw, *rows]
with open(out_p, "w", encoding="utf-8", newline="") as fh:
    for i, line in enumerate(lines):
        fh.write(line)
        if i < len(lines) - 1 and not line.endswith(("\r\n", "\r", "\n")):
            fh.write("\n")

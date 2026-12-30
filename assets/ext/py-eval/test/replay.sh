#!/usr/bin/env bash
# Replays the extension side of ext-wire-1 fixture B against the Python kernel.
# Usage: bash assets/ext/py-eval/test/replay.sh [fixture.ndjson]
# Fixture resolution, first hit wins: the argument, $FRANK_EXT_FIXTURE,
# <repo>/crates/frank-types/tests/fixtures/ext-wire-1-b.ndjson (the types lane's
# canonical copy), then <script dir>/fixtures/ext-wire-1-b.ndjson.
# fixtures/ext-wire-1-b.ndjson is regenerated from the wire contract page by
# extract_fixture.py --heading "### Fixture B"; that command also proves it.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../../../.." && pwd)"
canonical="$repo/crates/frank-types/tests/fixtures/ext-wire-1-b.ndjson"
bundled="$here/fixtures/ext-wire-1-b.ndjson"

if [ $# -ge 1 ]; then
  fixture="$1"
elif [ -n "${FRANK_EXT_FIXTURE:-}" ]; then
  fixture="$FRANK_EXT_FIXTURE"
elif [ -f "$canonical" ]; then
  fixture="$canonical"
elif [ -f "$bundled" ]; then
  fixture="$bundled"
else
  echo "replay.sh: no fixture; tried: \$1, \$FRANK_EXT_FIXTURE, $canonical, $bundled" >&2
  exit 2
fi

python3 "$here/replay_fixture_b.py" --fixture "$fixture"

#!/usr/bin/env python3
"""Print the interior of the first fenced block after a heading in the wire contract.

Usage: extract_fixture.py --contract <path> --heading "### Fixture B"

Writes the block's lines, each followed by a newline, to stdout and nothing else.
Exits 2 with a message on stderr when the heading or its fence is missing.
"""

import argparse
import sys


def extract(text, heading):
    lines = text.split("\n")
    start = next((i for i, line in enumerate(lines) if line.rstrip("\r") == heading), None)
    if start is None:
        raise LookupError(f"heading not found: {heading!r}")
    opener = next((i for i in range(start + 1, len(lines)) if lines[i].startswith("```")), None)
    if opener is None:
        raise LookupError(f"no fenced block after heading {heading!r}")
    closer = next((i for i in range(opener + 1, len(lines)) if lines[i].rstrip("\r") == "```"), None)
    if closer is None:
        raise LookupError(f"fenced block after heading {heading!r} is not closed")
    return lines[opener + 1 : closer]


def main(argv=None):
    parser = argparse.ArgumentParser(description="Extract a fenced block from the wire contract.")
    parser.add_argument("--contract", required=True)
    parser.add_argument("--heading", required=True)
    args = parser.parse_args(argv)

    try:
        with open(args.contract, "rb") as handle:
            text = handle.read().decode("utf-8")
    except OSError as exc:
        print(f"extract_fixture: cannot read contract: {exc}", file=sys.stderr)
        return 2

    try:
        lines = extract(text, args.heading)
    except LookupError as exc:
        print(f"extract_fixture: {exc}", file=sys.stderr)
        return 2

    sys.stdout.buffer.write("".join(line + "\n" for line in lines).encode("utf-8"))
    return 0


if __name__ == "__main__":
    sys.exit(main())

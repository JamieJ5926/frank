#!/usr/bin/env python3
"""prompt-tokens.py: count one Frank binary's system-prompt and tool-schema tokens, o200k_base method.

    python3 tests/bench/prompt-tokens.py [--binary <frank>] [--tokenizer o200k_base] [--tools-inventory full|compact|omit] [--json]

--binary defaults to the repo's target/debug/frank (build it with tools/build-slot.sh; it is copied back there).

What it does: runs one print turn (`<frank> -p --mode json --model capacct/claude-haiku-5-5 "reply with the single
word ok"`) against a scratch agent dir and a scratch cwd, with a local capture server on 127.0.0.1 standing in for the
provider. The server records the request body the adapter sends. The body's `system` text and its `tools` array are then
split into four buckets and each bucket is counted with the tokenizer:

  core instructions  the system text without the tools inventory and the runtime-context sections
  tool schemas       the `tools` array, one object per tool (name, description, input_schema), compact JSON, sorted keys
  tools inventory    the `<tools>` prose list inside the system text (a second copy of the tool names, kept apart)
  runtime context    the `<cwd>` and `<project_context>` sections (a request with a `<project_context>` section is refused, so this is the cwd line)

The tokenizer is tiktoken's encoding of that name; o200k_base is the encoding the comparison page states it used. Install tiktoken in a
scratch venv (`python3 -m venv /tmp/tok && /tmp/tok/bin/pip install tiktoken`) and run this with that python.
The run seeds its own agent dir first: `<binary> init --seed-from <seed>` (`--seed`, default the repo's `assets/`),
with `init.seedDir` pinned in the scratch settings to a seed folder under the same temp dir. The binary then never reads
or writes a seed beside itself, and a cargo build (which makes no `../share/frank/seed`) measures the same as an install.
No network except the first o200k_base vocabulary download by tiktoken. The operator's ~/.frank is never read or written:
every run gets a fresh HOME and FRANK_CODING_AGENT_DIR under a temp dir, removed at exit.

Exit status: 0 on a counted request, 2 on a usage or environment error, 3 when the binary sent no request.
"""
import argparse
import http.server
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time

MODEL_ROW = "claude-haiku-5-5"
PROVIDER = "capacct"
PROMPT = "reply with the single word ok"
SECTION = re.compile(r"^<([a-z_]+)>\n(.*?)\n</\1>\n?", re.S | re.M)
RUNTIME_SECTIONS = ("cwd", "project_context")
TOOLS_SECTION = "tools"
CONTEXT_FILE_NAMES = ("AGENTS.override.md", "AGENTS.md", "AGENTS.MD", "CLAUDE.md", "CLAUDE.MD")
PROJECT_INSTRUCTIONS_PATH = re.compile(r'<project_instructions path="([^"]+)">')
REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".."))
DEFAULT_BINARY = os.path.join(REPO_ROOT, "target", "debug", "frank")
# The scratch dirs go under /tmp, not $TMPDIR: a lane's TMPDIR can sit inside a checkout whose AGENTS.md
# would then load into the captured request.
SCRATCH_PARENT = "/tmp"


def parse_args(argv):
    p = argparse.ArgumentParser(
        description="Count a Frank binary's core-instruction and tool-schema tokens in one print-turn request "
        "(o200k_base, core instructions only, tool schemas counted apart).")
    p.add_argument("--binary", default=DEFAULT_BINARY, metavar="PATH",
                   help="the frank binary to measure (default the repo's target/debug/frank, which build-slot.sh copies back)")
    p.add_argument("--tokenizer", default="o200k_base", metavar="NAME",
                   help="tiktoken encoding name (default o200k_base, the encoding the comparison page states)")
    p.add_argument("--tools-inventory", default="compact", choices=["full", "compact", "omit"],
                   help="prompt.toolsInventory in the scratch settings (default compact, the shipped value)")
    p.add_argument("--seed", default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "assets"),
                   metavar="DIR", help="the seed folder `frank init --seed-from` copies into the scratch agent dir "
                   "(default the repo's assets/)")
    p.add_argument("--json", action="store_true", help="print the counts as one JSON object")
    p.add_argument("--timeout", type=int, default=180, metavar="SECS", help="wall limit for the print turn (default 180)")
    return p.parse_args(argv)


def write(path, text):
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


def start_capture(bodies):
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            n = int(self.headers.get("content-length", 0))
            bodies.append(self.rfile.read(n))
            reply = json.dumps({"id": "msg_capture", "type": "message", "role": "assistant",
                                "model": MODEL_ROW, "content": [{"type": "text", "text": "ok"}],
                                "stop_reason": "end_turn", "stop_sequence": None,
                                "usage": {"input_tokens": 1, "output_tokens": 1}}).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(reply)))
            self.end_headers()
            self.wfile.write(reply)

        def log_message(self, *_):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


class BenchEnvError(Exception):
    pass


def context_above(cwd):
    """The project context files frank would load for `cwd`: in os.path.realpath(cwd) and each of its ancestors up to
    the root, the first of AGENTS.override.md, AGENTS.md, AGENTS.MD, CLAUDE.md, CLAUDE.MD that is a file."""
    found = []
    d = os.path.realpath(cwd)
    while True:
        for name in CONTEXT_FILE_NAMES:
            p = os.path.join(d, name)
            if os.path.isfile(p):
                found.append(p)
                break
        parent = os.path.dirname(d)
        if parent == d:
            return found
        d = parent


def capture_request(binary, timeout, tools_inventory="compact", seed=None):
    """Seed a scratch agent dir, run one print turn; return (request body bytes, scratch dir used, the run's stderr).

    Raises BenchEnvError when a project context file sits above the scratch cwd (the run would not have an empty
    project context) or when `frank init --seed-from` fails; the scratch dir is removed first.
    """
    scratch = tempfile.mkdtemp(prefix="prompt-tokens.", dir=SCRATCH_PARENT)
    home, agent, cwd = (os.path.join(scratch, d) for d in ("home", "agent", "cwd"))
    for d in (home, agent, cwd):
        os.mkdir(d)
    above = context_above(cwd)
    if above:
        shutil.rmtree(scratch, ignore_errors=True)
        raise BenchEnvError("project context file above the scratch cwd: " + ", ".join(above))
    bodies = []
    server = start_capture(bodies)
    port = server.server_address[1]
    write(os.path.join(agent, "models.toml"),
          f'[[models]]\nid = "{MODEL_ROW}"\nname = "capture"\napi = "anthropic-messages"\n'
          f'provider = "{PROVIDER}"\nbaseUrl = "http://127.0.0.1:{port}"\nanthropicVersion = "2023-06-01"\n'
          'reasoning = false\ninput = ["text"]\ncontextWindow = 200000\nmaxTokens = 8000\n'
          'apiKeyHeader = "x-api-key"\naccounts = ["capacct"]\n\n'
          '[models.cost]\ninput = 0.1\noutput = 0.5\ncacheRead = 0.01\ncacheWrite = 0.1\n')
    write(os.path.join(agent, "accounts.toml"),
          f'[accounts.{PROVIDER}]\nprovider = "{PROVIDER}"\ncredentialCommand = ["echo", "capture-only"]\n')
    seed_dir = os.path.join(scratch, "share", "frank", "seed")
    settings = f'[init]\nseedDir = "{seed_dir}"\n'
    if tools_inventory != "full":
        settings += f'\n[prompt]\ntoolsInventory = "{tools_inventory}"\n'
    write(os.path.join(agent, "settings.toml"), settings)
    env = {k: v for k, v in os.environ.items() if k != "FRANK_CODING_AGENT_SESSION_DIR"}
    env.update(HOME=home, FRANK_CODING_AGENT_DIR=agent)
    try:
        seeded = subprocess.run([binary, "init", "--seed-from", seed], env=env, cwd=cwd,
                                stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout)
        seed_error = None if seeded.returncode == 0 else (
            f"exit {seeded.returncode}: {seeded.stderr.decode(errors='replace').strip()[-2000:]}")
    except (OSError, subprocess.TimeoutExpired) as e:
        seed_error = str(e)
    if seed_error is not None:
        server.shutdown()
        shutil.rmtree(scratch, ignore_errors=True)
        raise BenchEnvError(f"frank init --seed-from {seed} failed: {seed_error}")
    cmd = [binary, "-p", "--mode", "json", "--model", f"{PROVIDER}/{MODEL_ROW}", PROMPT]
    err = ""
    try:
        run = subprocess.run(cmd, cwd=cwd, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout)
        err = run.stderr.decode(errors="replace")
    except subprocess.TimeoutExpired:
        err = "the print turn timed out"
    except OSError as e:
        err = f"cannot start the binary: {e}"
    finally:
        server.shutdown()
        stop_scratch_daemons(agent)
    body = bodies[0] if bodies else None
    return body, scratch, err


def stop_scratch_daemons(agent):
    """Stop only the daemon this run auto-started: a process whose command line names this run's agent dir.

    Waits until each one has exited (at most 5 s), so the scratch dir is not removed under a daemon still writing it.
    """
    out = subprocess.run(["ps", "-axo", "pid=,args="], capture_output=True, text=True).stdout
    pids = []
    for line in out.splitlines():
        pid, _, args = line.strip().partition(" ")
        if agent in args and "daemon" in args:
            try:
                os.kill(int(pid), 15)
                pids.append(int(pid))
            except (OSError, ValueError):
                pass
    for pid in pids:
        for _ in range(100):
            try:
                os.kill(pid, 0)
            except OSError:
                break
            time.sleep(0.05)


def split_system(text):
    """Return (sections dict name->text, text with every tagged section removed)."""
    sections = {}
    for m in SECTION.finditer(text):
        sections[m.group(1)] = m.group(2)
    rest = SECTION.sub("", text)
    return sections, rest


def tool_schema_json(tools):
    rows = [{"name": t.get("name"), "description": t.get("description"), "input_schema": t.get("input_schema")}
            for t in tools]
    return json.dumps(rows, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def count(enc, text):
    return len(enc.encode(text, disallowed_special=()))


def main(argv):
    args = parse_args(argv)
    try:
        import tiktoken
    except ImportError:
        print("prompt-tokens: tiktoken is not installed; use a venv: python3 -m venv /tmp/tok && "
              "/tmp/tok/bin/pip install tiktoken", file=sys.stderr)
        return 2
    try:
        enc = tiktoken.get_encoding(args.tokenizer)
    except Exception as e:
        print(f"prompt-tokens: cannot load tokenizer {args.tokenizer!r}: {e}", file=sys.stderr)
        return 2
    if not (os.path.isfile(args.binary) and os.access(args.binary, os.X_OK)):
        print(f"prompt-tokens: not an executable file: {args.binary}", file=sys.stderr)
        return 2

    seed = os.path.abspath(args.seed)
    if not os.path.isdir(seed):
        print(f"prompt-tokens: the seed folder is not there: {seed}", file=sys.stderr)
        return 2
    try:
        body, scratch, err = capture_request(os.path.abspath(args.binary), args.timeout, args.tools_inventory, seed)
    except BenchEnvError as e:
        print(f"prompt-tokens: {e}", file=sys.stderr)
        return 2
    try:
        if body is None:
            print("prompt-tokens: the binary sent no request to the capture server; its stderr:", file=sys.stderr)
            print(err.strip()[-2000:], file=sys.stderr)
            return 3
        req = json.loads(body)
        system = req.get("system")
        if isinstance(system, list):
            system = "\n\n".join(b.get("text", "") for b in system)
        tools = req.get("tools") or []
        sections, core_rest = split_system(system or "")
        if "project_context" in sections:
            loaded = PROJECT_INSTRUCTIONS_PATH.findall(sections["project_context"])
            if loaded:
                print("prompt-tokens: captured request includes a project_context section (loaded: " +
                      ", ".join(loaded) + "); run with TMPDIR set to a directory with no context file above it",
                      file=sys.stderr)
            else:
                print("prompt-tokens: captured request includes a project_context section; run with TMPDIR set to "
                      "a directory with no context file above it", file=sys.stderr)
            return 2
        runtime = "\n\n".join(f"<{n}>\n{sections[n]}\n</{n}>" for n in RUNTIME_SECTIONS if n in sections)
        inventory = f"<tools>\n{sections[TOOLS_SECTION]}\n</tools>" if TOOLS_SECTION in sections else ""
        core = core_rest
        for n, t in sections.items():
            if n not in (TOOLS_SECTION,) + RUNTIME_SECTIONS:
                core += f"<{n}>\n{t}\n</{n}>\n"
        schema = tool_schema_json(tools)
        result = {
            "binary": args.binary,
            "seed": seed,
            "agent_dir": os.path.join(scratch, "agent") + " (seeded, removed at exit)",
            "cwd": os.path.join(scratch, "cwd") + " (empty, removed at exit; no project_context section in request)",
            "tokenizer": args.tokenizer,
            "toolsInventory": args.tools_inventory,
            "tools": [t.get("name") for t in tools],
            "core_instructions": {"bytes": len(core.encode()), "tokens": count(enc, core)},
            "tool_schemas": {"bytes": len(schema.encode()), "tokens": count(enc, schema)},
            "tools_inventory": {"bytes": len(inventory.encode()), "tokens": count(enc, inventory)},
            "runtime_context": {"bytes": len(runtime.encode()), "tokens": count(enc, runtime)},
            "sections": {n: {"bytes": len(t.encode()), "tokens": count(enc, t)} for n, t in sorted(sections.items())},
            "preamble": {"bytes": len(core_rest.encode()), "tokens": count(enc, core_rest)},
        }
    finally:
        shutil.rmtree(scratch, ignore_errors=True)

    if args.json:
        print(json.dumps(result, indent=2))
    else:
        print(f"binary      {args.binary}")
        print(f"seed        {result['seed']}")
        print(f"agent dir   {result['agent_dir']}")
        print(f"cwd         {result['cwd']}")
        print("project ctx    none: captured request has no project_context section")
        print(f"tokenizer   {args.tokenizer}   toolsInventory={args.tools_inventory}")
        print(f"tools ({len(result['tools'])})  {', '.join(str(t) for t in result['tools'])}")
        for key in ("core_instructions", "tool_schemas", "tools_inventory", "runtime_context"):
            r = result[key]
            print(f"{key:<19} {r['tokens']:>7} tokens  {r['bytes']:>7} bytes")
        for n, r in result["sections"].items():
            print(f"  section {n:<16} {r['tokens']:>7} tokens  {r['bytes']:>7} bytes")
        print(f"  preamble{'':<16} {result['preamble']['tokens']:>7} tokens  {result['preamble']['bytes']:>7} bytes")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

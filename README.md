# Frank

Frank orchestrates large numbers of AI agents with the resources you already have: your computers, your model accounts and your keys. You give it work, and it splits the work between agents, runs them side by side and checks the results. It's written in Rust and runs on your own machines.

- One background program runs every chat and agent.
- Agents can run on this computer and on others you connect ([docs/machines.md](docs/machines.md)).
- Each type of agent can use its own model, from the accounts and keys you have.
- Before Frank calls a job done, a second agent checks the result the way you would: it opens pages in Chrome or Chromium when they are installed, and otherwise reads the files and runs what it can.
- How Frank works is written in plain text files that you can read and change.

Frank runs one cycle: it sends the conversation to a model, runs the tools (actions) the model asks for, and repeats until the model stops asking. You can use it from a terminal chat, from the command line in print mode (`frank -p`), or through the one background program.

![Terminal chat and the side panel's Home](docs/images/frank-preview.png)
*Terminal chat on the left and the side panel's Home on the right, with 4 leads, 35 units and 10 workers running, and account names and commands are made up.*

![Terminal chat after one request to the scripted model](docs/images/frank-chat.png)
*Terminal chat after one request to the scripted model, which needs no account.*

![The Frank web page at desktop width](docs/images/frank-web-page.png)
*The Frank web page, Home, with 3 agents working.*

## What it can do

- **Terminal chat.** `frank` opens a chat in your terminal; its keys are in [docs/tui.md](docs/tui.md).
- **Many agents at once.** One background program, `frank-daemon`, runs many sessions and agents ([docs/daemon.md](docs/daemon.md)). `frank factory on` switches on the extra agent roles and the shared task board for running many agents in a git project; each agent's run is a lane ([docs/lanes.md](docs/lanes.md)). Outside a git project it exits 2 and changes nothing.
- **Side panel.** `frank-panel` serves a side panel page ([docs/panel.md](docs/panel.md)).
- **Web page.** The portal ([docs/portal.md](docs/portal.md)) is a web page for projects, questions, chats, agents and settings; from a phone it opens once you turn on `panel.phone` and sign in. For [contributions](docs/contributions.md), it shows who has the next step on each open pull request and why.
- **Playbooks.** Playbooks are written steps that tell an agent role how to do its job ([docs/playbooks.md](docs/playbooks.md)).
- **Any model you can reach.** Sign in to a provider you already have, or use a key ([docs/first-start.md](docs/first-start.md), [docs/cli-subcommands.md](docs/cli-subcommands.md)).

## Install

### Download

The [latest release](https://github.com/JamieJ5926/frank/releases/latest) has ready-made programs for macOS on Apple silicon and for Linux x86_64 with glibc 2.39 or newer (Ubuntu 24.04 or newer, for example). On any other system, [build from source](#build-from-source). You need `curl` and `tar`; you do not need Rust or a C compiler. A stock Ubuntu 24.04 has no `curl`: `sudo apt-get update && sudo apt-get install -y curl ca-certificates` (as root in a container, leave out `sudo`) adds it.

macOS on Apple silicon:

```sh
curl -fsSLO https://github.com/JamieJ5926/frank/releases/latest/download/frank-darwin-arm64.tar.gz &&
curl -fsSLO https://github.com/JamieJ5926/frank/releases/latest/download/frank-darwin-arm64.tar.gz.sha256 &&
shasum -a 256 -c frank-darwin-arm64.tar.gz.sha256 &&
tar -xzf frank-darwin-arm64.tar.gz &&
frank-darwin-arm64/tools/install.sh --prebuilt &&
~/.local/bin/frank
```

Linux x86_64:

```sh
curl -fsSLO https://github.com/JamieJ5926/frank/releases/latest/download/frank-linux-x86_64.tar.gz &&
curl -fsSLO https://github.com/JamieJ5926/frank/releases/latest/download/frank-linux-x86_64.tar.gz.sha256 &&
sha256sum -c frank-linux-x86_64.tar.gz.sha256 &&
tar -xzf frank-linux-x86_64.tar.gz &&
frank-linux-x86_64/tools/install.sh --prebuilt &&
~/.local/bin/frank
```

The macOS programs are not signed with an Apple developer certificate. `curl` downloads them without the quarantine mark a browser adds.

The installer puts the programs in `~/.local/bin`. The last line starts Frank by its full path; if plain `frank` is not found later, open a new terminal (see [First five minutes](#first-five-minutes)). To update, run the same commands again, then `frank daemon reload` if the daemon is running ([details](docs/install.md#updating-a---prebuilt-install)).

### Build from source

Clone the repository (`tools/install.sh` refuses a downloaded source ZIP, which has no `.git`, so clone), then run the installer from the folder that holds this README:

```sh
git clone https://github.com/JamieJ5926/frank && cd frank
tools/install.sh
```

You need `git`, `curl` and a C compiler. On macOS, `xcode-select --install` provides the compiler. On Debian or Ubuntu: `sudo apt-get install git curl build-essential`. Chrome or Chromium is optional: with it, the second agent that checks finished work can open pages in a browser; without it, that agent reads the files and runs what it can.

The install builds Frank from source with cargo. You do not need Rust first: when no cargo is found, `tools/install.sh` installs Rust itself, inside the clone. The first build takes a while, because it compiles every package from source.

The install builds the ten binaries with `cargo build --profile dist` and puts them in `~/.local/bin`. The list and the package names are in [docs/install.md](docs/install.md).

To update a source install: `git pull && tools/install.sh` in your clone.

## Safety and network

By default Frank runs tools without asking inside the folder where you start it: the model can run shell commands, write and edit files, and fetch web pages (`tools.approvalMode = "project"`). On macOS the shell sandbox (`sandbox.mode = "workspace-write"`) limits shell writes to that folder and stops shell network access; on Linux the sandbox stays `off` unless `bwrap` works at first start, and with `off` Frank asks before every shell command. Either way Frank asks before writing outside the project folder, deleting many files, publishing, or a shell command that uses the network. When you allow a shell command that uses the network or leaves the project folder, the same command, in the same folder and environment, is not asked about again for those two reasons in that chat. Any other reason asks every time: a second `git push` asks again. On macOS a command that only talks to this computer is not asked about for network use. To make Frank ask before its tool calls and writes (its own bookkeeping tools, such as the to-do list, still run), run:

```sh
frank config set tools.approvalMode always-ask
```

`write` asks only before shell and other acting tools; `yolo` never asks. The rules are in [docs/tools.md](docs/tools.md#when-frank-asks).

The daemon opens no TCP port by default, only the Unix socket `~/.frank/agent/daemon/daemon.sock` (mode 0600); set `daemon.listen` to listen over TCP too, where a client must present the token in `~/.frank/agent/daemon/token`. The side panel and web page are served by `frank-panel` on `127.0.0.1:7717` (`panel.listen`) by default. From this Mac the page needs no password; requests with another `Host` and cross-site `POST`s get 403, and other machines are refused until you set `panel.phone` on and sign one in. See [docs/panel.md](docs/panel.md) and [docs/portal.md](docs/portal.md#sign-in).

Frank sends no telemetry and checks for no updates unless you run `frank update`. During a turn it sends the conversation to your model provider; `webfetch` can fetch a URL the model chooses without an approval question, and with an account signed in the daemon polls that provider's usage and balance. [docs/privacy.md](docs/privacy.md) lists every network use. Chat transcripts are stored under `~/.frank/agent/sessions` (files mode 0600, folders 0700), and API keys in the system key store, not in a Frank file; [docs/configuration.md](docs/configuration.md#where-keys-and-chat-text-are-stored) has the paths and modes.

## First five minutes

If `frank` is not found, open a new terminal first: the installer adds `~/.local/bin` to your shell's startup file, and a shell that was already open does not read it.

1. **Chat.** Run `frank`. The first screen says *Pick who answers you*: sign in to a provider, or pick the row marked `key found` to use a key already on this machine. `frank login` lists the providers.
   To sign in with a key from your shell, first `export ANTHROPIC_API_KEY=<your key>`, then run `frank login anthropic --key-env ANTHROPIC_API_KEY`.
2. **Print mode.** `frank -p "your message"` prints the reply and exits. With no account there is no reply: it exits 1 and prints this line, which goes on to name every provider you can sign in to.

   ```text
   frank: no credential: run `frank login anthropic` or set ANTHROPIC_API_KEY; other providers: chatgpt, openai, google, openrouter, xai, deepseek, vercel-ai-gateway, zai, mistral, groq, together, cerebras, wafer (`frank login` lists them)
   ```

   For a reply with no account, go to step 3.

   `frank doctor` also exits 1 until you have signed in or set up a key: its `credentials` row says `fail`, with `fix: frank login`.
3. **A first reply with no account.** The scripted model answers from a file you write, with no network. Write the file, then run the model:

   ```sh
   reply=$(mktemp)
   printf '%s' '[{"content":[{"type":"text","text":"Hello from a scripted reply."}],"api":"scripted","provider":"scripted","model":"scripted-1","usage":{"input":1,"output":1,"totalTokens":2},"stopReason":"stop","timestamp":1}]' > "$reply"
   FRANK_SCRIPTED_REPLIES_FILE="$reply" frank -p --model scripted/scripted-1 "hello"
   ```

   It prints `Hello from a scripted reply.` It needs both `--model scripted/scripted-1` and `FRANK_SCRIPTED_REPLIES_FILE`. Without the model, Frank ignores the file and uses your own account, so with no account it stops with the line in step 2. Without the file, the scripted model has nothing to answer with and the run fails. The format of the file is in [docs/first-start.md](docs/first-start.md#a-first-reply-with-no-account-scripted-model).
4. **Second chat.** Run `frank` in another terminal from a different folder (in the same folder it reopens your last chat; with no account and no key set up, it shows the sign-in screen first), or type `/new` in the chat for a fresh session in the same window.
5. **Helper agent.** In an interactive chat, ask in plain words, for example: hand the search for X to another agent. The model starts the helper with its task tool when it decides to; `frank -p` cannot.

Next, read [docs/first-start.md](docs/first-start.md), [docs/usage.md](docs/usage.md) and [docs/how-frank-works.md](docs/how-frank-works.md). What Frank sends, and where, is in [docs/privacy.md](docs/privacy.md). The full index is [docs/index.md](docs/index.md).

To remove Frank, see [uninstall](docs/install.md#uninstall). It keeps your settings, sign-ins and sessions in `~/.frank`. To remove that folder too, run `frank uninstall --purge` instead; after a plain uninstall the `frank` command is usually gone (it stays only when it is kept, as uninstall prints), so delete `~/.frank` yourself.

## Measured

Each row gives its goal, the command that produced each reading, the build and the date. A row can hold several readings: each keeps its own build and date, and none is averaged into another. Each reading was measured on the machine named in the Conditions below and is not a claim about other machines. Goals are from the 14 goals in the repository history: a value above an `at most` goal, or below an `at least` goal, is unmet. Older rows are in [docs/measured.md](docs/measured.md). Rows marked *private repository* come from `tests/bench/run.sh` tiers run with inputs this copy does not ship (a login, a private record or a second machine): they are evidence of what was measured, not instructions for a public clone.

| Measure | Result | Goal | Command | Version | Date |
| --- | --- | --- | --- | --- | --- |
| **Speed** | | | | | |
| `frank --version` wall time, fastest of 50 runs | 0.0064 s (median 0.0073 s) | at most 0.008 s (Goal 5) | `FRANK_BENCH_CMD=--version bash tests/bench/measure.sh ./target/release/frank --runs 5`, 10 times | 0.1.228 (e31a4be1), release | 2026-12-30 |
| Time to a new chat you can type in | 290 ms | no number set yet (Goal 5; replaced `--version` on 28 Dec) | no runnable command recorded; the figure has no recorded command | not recorded | 2026-12-28 |
| Time to type in a 24 MB chat | 1,308 ms | no number set yet (Goal 5) | same as the row above | not recorded | 2026-12-28 |
| One scripted `frank -p` turn, wall time | 0.077 s (`print_wall_s` 0.0773 s, 5 runs) | at most 0.096 s (Goal 6) | private repository: `bash tests/bench/run.sh t0 --binary ./target/release/frank --compare --profile release-scripted` | 9d51cf8d224, release | 2026-12-24 |
| **Memory** | | | | | |
| One scripted `frank -p` turn, peak resident memory | 36.4 MiB median of 15 runs (range 36.2 to 37.1; 31 Dec, installed 0.1.447, build 9367806d, load 28 to 30); 36.1 MiB median of 15 runs (range 35.7 to 36.8); 36.0 MiB (30 Dec, build 4d0ca87b); 37.0 MiB (30 Dec, one `run.sh t0` run, build 041de9c9, 0.1.333) | at most 37 MiB (Goal 8), met | `bash tests/bench/measure.sh "$(command -v frank)" --runs 15` | 0.1.447 (9367806d), installed; 0.1.315 (4d0ca87b), installed | 2026-12-31; 2026-12-30 |
| Daemon idle resident memory, median of 5 runs | 31.00 MiB | at most 33.3 MiB (Goal 7) | private repository: `bash tests/bench/run.sh t3 --binary ./target/release/frank --compare --profile unrecorded` | 9d51cf8d224, release | 2026-12-24 |
| Resident memory per running idle agent | 0.85 MiB (24 Dec, build 9d51cf8d224, footprint 0.29 MiB, private repository); 0.76 MiB, 3 runs (30 Dec, build e31a4be1); 0.77 MiB, 3 runs (30 Dec, build 4d0ca87b) | at most 1.44 MB (Goal 1) | `python3 tests/bench/lane-rss.py --bin-dir head:./target/release --daemon-cwd "$PWD" --lanes 1,10,50 --runs 3 --summary` (needs a release build of `frank` and `frank-daemon`, `cargo build --release -p frank-cli -p frank-daemon-bin`, which `tools/install.sh` does not create; macOS only, it calls `/usr/bin/footprint`; not the installed build) | 9d51cf8d224 (24 Dec); e31a4be1 (30 Dec); 4d0ca87b (30 Dec) | 24 Dec; 30 Dec; 30 Dec |
| Resident memory per settled idle agent, 50 agents | 1.52 MB, above the 1.44 MB target | at most 1.44 MB (Goal 1), unmet | private repository: `bash tests/bench/run.sh t3 --binary ./target/release/frank --compare --profile unrecorded` | 9d51cf8d224, release | 2026-12-24 |
| **Processor** | | | | | |
| Daemon CPU with 50 running idle agents, total | 0.40% of one core (24 Dec, build 9d51cf8d224; 0.80% in a 5 s ps window); 0.60% (30 Dec, build 4d0ca87b). The 0.40% and 0.60% are different runs; a 24 Dec run of build 872daf05f36 also read 0.60% | at most 50% of one core in total (Goal 1) | `python3 tests/bench/lane-rss.py --bin-dir head:./target/release --daemon-cwd "$PWD" --lanes 1,10,50 --runs 3 --summary` (needs a release build of `frank` and `frank-daemon`, `cargo build --release -p frank-cli -p frank-daemon-bin`, which `tools/install.sh` does not create; macOS only, it calls `/usr/bin/footprint`) | 9d51cf8d224 (24 Dec); 4d0ca87b (30 Dec) | 24 Dec; 30 Dec |
| **Tokens** | | | | | |
| Tokens in the first request of a turn | 4881 tokens (30 Dec, 0.1.315); 4882 tokens (30 Dec, one `run.sh t0` run, 0.1.333); 5865 tokens (24 Dec, request body only, o200k count, private repository) | about 4,880 tokens (Goal 9; set 30 Dec; was 4,687), met at 4,881 on 0.1.315 | `PATH=/tmp/tok/bin:$PATH bash tests/bench/run.sh t0 --binary target/dist/frank --runs 10` (public; it prints `first_request_tokens`; it needs Python `tiktoken`, so first run `python3 -m venv /tmp/tok && /tmp/tok/bin/pip install tiktoken`, and the venv's `bin` goes first on PATH as shown, or the run aborts) | 4d0ca87b (30 Dec); 041de9c9 (30 Dec); 9d51cf8d224 (24 Dec) | 30 Dec; 30 Dec; 24 Dec |
| Tokens per real turn, average of 6 runs | 111,237 (range 90,607 to 121,714) | none; goal dropped 28 Dec | private repository: `FB_AUTH_FROM=<login dir> bash tests/bench/run.sh t2 --binary ./target/release/frank --compare --profile unrecorded` (needs a login) | b94763ad | 2026-12-24 |
| Cache read share of input tokens, average of 6 runs | 89.55% (range 88.06 to 90.97; 2 of 6 runs under 89.00) | at least 89.00% (Goal 11), met on average | same as the row above | b94763ad | 2026-12-24 |
| Terminal-Bench 4.1 pass rate | no score; 1 of 6 trial tries on three tasks (date not recorded) | at least 40.00% (27 of 66 tasks) (Goal 2) | private repository: `T2_TBENCH_FULL=1 bash tests/bench/run.sh t2-tbench --binary ./target/release/frank --compare --profile unrecorded` (66 tasks; needs a login; the floor is not published here) | none | not measured yet |
| Terminal-Bench 4.1 cost per solved task | not measured yet | below 0.0166 USD (Goal 4); the ceiling is 7.22 USD | same as the row above | none | not measured yet |
| **Many agents** | | | | | |
| Lane start rate, median of 5 runs | 77.69 lanes per second (control runs on a busy Mac: 26 to 51) | at least 26.05 lanes per second (Goal 12) | private repository: `bash tests/bench/run.sh t3 --binary ./target/release/frank --compare --profile unrecorded` | 9d51cf8d224, release | 2026-12-24 |
| Daemon ready time, median of 5 runs | 0.17 s | at most 0.272 s (Goal 13) | private repository: `bash tests/bench/run.sh t3 --binary ./target/release/frank --compare --profile unrecorded` | 9d51cf8d224, release | 2026-12-24 |
| 10,000 running lanes held at once, scripted replies: `daemon ps` while held | 0.201 s; all 10,000 completed, held 656 s | `daemon ps` under 1 s (Goal 3); met while held | recorded by a scripted-replies run with `kit/run.py` (private repository). Alternative, not the run that produced these values: private repository, `T3_RAMP_10K=1 bash tests/bench/run.sh t3 --binary ./target/release/frank --profile unrecorded --compare` (heavy, 24-core Linux; private repository) | 4783165fd52, release | 2026-12-24 |
| `daemon ps` while the 10,000 lanes start | 1.3 s | `daemon ps` under 1 s (Goal 3); unmet while starting | same as the row above | 4783165fd52, release | 2026-12-24 |
| `daemon ps` while the 10,000 lanes end | 17.9 s median | `daemon ps` under 1 s (Goal 3); unmet while ending | same as the row above | 4783165fd52, release | 2026-12-24 |
| **Size** | | | | | |
| Installed `frank` program size | 115.5 MB (115,454,416 bytes, 0.1.315); 115.4 MB (30 Dec, build 4d0ca87b); 115.6 MB (30 Dec, `run.sh t0` binary size, build 041de9c9, 0.1.333), all met | at most 200 MB (goal set 25 Dec) (Goal 14) | `wc -c < "$(command -v frank)"` (divide by 1000000; works on macOS and Linux), or `wc -c < target/dist/frank` for the t0 binary (no Python or model needed) | 0.1.315 (4d0ca87b), installed; 0.1.333 (041de9c9), installed | 2026-12-30 |

**Conditions.** The rows marked installed are the build that `tools/install.sh` installs; the other rows are release builds (`./target/release/frank`), which can read lower than the installed build, so they are not claims about installed speed or memory. Most figures are from one Mac, measured on a busy Mac; the 10,000-lane row is from a 24-core Linux machine. `tests/bench/run.sh` defaults to `target/debug/frank`, which a plain build does not make, so the `t0` commands pass `--binary target/dist/frank` (the directory `tools/install.sh` writes its binaries to, built with `cargo build --profile dist`) and the `t3` rows pass `--binary ./target/release/frank`, which needs a release build. The memory and lane rows use scripted model replies, not a real model. The first-request token rows are counts from a scripted run and need no model call; the two per-turn token rows used a real model and need a login. Terminal-Bench 4.1 has no score yet: one of six trial tries passed on three tasks.

## How it is built

- Rust, edition 2024. The workspace is in `Cargo.toml`. `crates/` holds one library per job; each binary is a thin `main.rs` over a library.
- `tools/install.sh` builds ten binaries from six packages with `cargo build --profile dist`.

## Licence

MIT. See [LICENSE](LICENSE). Code taken from other projects keeps its own notice in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md), and the credits are on [docs/credits.md](docs/credits.md).

## Contributing and security

Contribution rules are in [CONTRIBUTING.md](CONTRIBUTING.md). To report a security problem, use [SECURITY.md](SECURITY.md). Expected conduct is in [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

# Install

Status: exists (`tools/install.sh`, `frank uninstall`).
Owner: `tools/install.sh`, `crates/frank-update/src/uninstall.rs`, `crates/frank-loader/src/seed.rs`

## Ready-made downloads

The quickest install downloads the [latest release](https://github.com/JamieJ5926/frank/releases/latest) and builds nothing. It has archives for two systems, each with a `.sha256` file:

- `frank-darwin-arm64.tar.gz`: macOS on Apple silicon only.
- `frank-linux-x86_64.tar.gz`: Linux x86_64 with glibc 2.39 or newer (it is built on Ubuntu 24.04).

On any other system (an Intel Mac, arm64 Linux, an older glibc), [build from source](#build-from-source). The download needs `curl` and `tar`, and no Rust or C compiler. A stock Ubuntu 24.04 has no `curl`: `sudo apt-get update && sudo apt-get install -y curl ca-certificates` (as root in a container, leave out `sudo`) adds it.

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

The macOS programs are not signed with an Apple developer certificate; `curl` downloads them without the quarantine mark a browser adds.

The installer puts the programs in `~/.local/bin`, and the last line starts Frank by its full path. If plain `frank` is not found later, open a new terminal (see [PATH](#path)). What a terminal-less run and `frank doctor` do on a new install is under [Build from source](#build-from-source) and holds for a download too.

### Updating a --prebuilt install

A `--prebuilt` install builds nothing and records no checkout, so `git pull && tools/install.sh` and `frank update` are not how you update it. For a download, run the commands above again. Otherwise get the newer binaries (a newer release pack, or a new pair built elsewhere) and run the same command again: `tools/install.sh --prebuilt` in the unpacked newer pack, or `tools/install.sh --prebuilt <newer-pair-dir>`, with the same `--prefix` if you used one. Then run `frank daemon reload` if a daemon is running.

### The --prebuilt option

`tools/install.sh --prebuilt [DIR]` installs already-built binaries. Plain `--prebuilt` installs all ten `BINARIES` from `target/dist` of an unpacked release pack. A release pack's `target/dist` binaries come from a dist build (`cargo build --profile dist`). `--prebuilt DIR` installs a finished pair directory, such as a scripted pair that holds `frank`, `frank-daemon` and `frank-panel`: it requires `frank` and `frank-daemon` in `DIR` and installs the `BINARIES` present there. When `DIR` contains an `assets/` directory, `--prebuilt DIR` stages and seeds the pair's own `assets/` (its panel files included), so the shipped texts match the pair's revision; otherwise it uses the installer clone's assets as before. If the prefix already holds an unowned `BINARIES` name (or `NAME.prev`) that the pair does not include, `--prebuilt DIR` leaves the `.frank-installed` marker unwritten so `frank uninstall` leaves that file alone; the installed links into `.frank-install` still belong to the install. Neither form needs a C compiler, a Rust toolchain or a cargo build, `CARGO_TARGET_DIR` is ignored, and its marker has no `source` line, so `frank uninstall` names no checkout.

To install binaries you already built, on the same machine or a copy of it, run `tools/install.sh --prebuilt <pair-dir>` with a directory that holds `frank` and `frank-daemon` (built with `cargo build --profile dist`, or from a release pack's `target/dist`). The install then compiles nothing.

## Build from source

One line installs Frank from a clone on a Mac or Linux user account. Run it from the folder that holds the README:

```sh
tools/install.sh && ~/.local/bin/frank
```

The last command opens Frank in a terminal. With no terminal (ssh without `-t`, a CI job, `docker run` without `-t`) the installer still finishes, then `~/.local/bin/frank` stops with `the chat needs a terminal; for a run without one, use frank -p "..."`. Use the scripted first answer in [A first reply with no account](first-start.md#a-first-reply-with-no-account-scripted-model) instead, and run it as `~/.local/bin/frank` (the fresh shell has no `PATH` entry for `frank` yet).

On a new install, `frank doctor` exits 1 until you sign in or set up a key: its `credentials` row reads `fail  0 accounts: ...` with `fix: frank login`.

## What Frank ships

A source checkout contains the source code and the shipped texts: `assets/` (themes, the web panel page, bundled extensions and the seats, skills and playbooks) and the installer's `tools/` scripts (see [What install.sh puts where](#what-installsh-puts-where)). It does not contain built binaries: `tools/install.sh` builds them (see [The binaries](#the-binaries)) and installs them.

- Plain mode is the default: the first start offers the always-on agent types, and agents can already start read-only task subagents to delegate work. The factory workflow tools are opt-in with `frank factory on`: the factory agent types and runbooks, the board, the inbox, landing finished work with `frank land`, and task subagents that write and check ([lanes.md](lanes.md#many-agents-in-any-project)).
- Bun, Chrome or Chromium, and Python are optional programs; Frank starts without them. See [Optional programs](#optional-programs).
- The public source leaves out your own settings, sign-ins and session data. Each release also carries [ready-made downloads](#ready-made-downloads) that skip the build.

## What you need

These are for a build from source; a [download](#ready-made-downloads) needs only `curl` and `tar`.

- `git`, `curl` and a C compiler (`cc`). Chrome or Chromium is optional: it is what lets the second agent open a page in a browser; without it the second agent reads the files and runs what it can, and still says what it could not try. On macOS, `xcode-select --install` provides it. On Debian or Ubuntu, `sudo apt-get install git curl build-essential` (a stock Ubuntu 24.04 or Debian 12 image has none of `git`, `curl` or `cc`: `command -v` printed nothing for them); on Arch, `base-devel`. `tools/install.sh` stops with that message when `cc` is missing. The installer asks git for the checkout's top-level folder before it builds; if git refuses (dubious ownership, or no `.git`), it exits before the build with git's reason and how to mend it: the `git config --global --add safe.directory` command, or a git clone or `FRANK_BUILD_SHA=<sha>`.
- `bubblewrap` on Linux is optional (`sudo apt-get install bubblewrap` on Debian or Ubuntu). `frank init` turns the shell box on (`sandbox.mode = "bubblewrap"`) when `bwrap` works there. Without it `sandbox.mode` stays `off` and the default `project` approval mode asks before every `bash` and `eval` call; a run with nobody to answer a question (`frank -p`, a lane) refuses the call, so install bubblewrap or allow the tool in settings before unattended runs.
- Rust is optional up front. `tools/install.sh` uses `cargo` from the `PATH` when it is 1.90 or newer, the `rust-version` in the workspace `Cargo.toml` (an older one, such as Ubuntu's apt 1.75, is skipped), else `~/.cargo/bin/cargo` under the same check. Without either, it fetches rustup from `https://sh.rustup.rs` (override with `FRANK_RUSTUP_URL`) and installs a minimal toolchain into `target/toolchain` inside the checkout. Your shell startup files are not changed for that.
- Time for the first build. It compiles the six packages that hold the ten binaries with `cargo build --profile dist`. When the installer runs cargo itself, the build uses every core unless `CARGO_BUILD_JOBS` is set; with no git worktree and no `FRANK_BUILD_SHA`, the installer stops before the build.

## The binaries

`tools/install.sh` builds the ten binaries named in `BINARIES` in `crates/frank-update/src/update.rs` with `cargo build --profile dist`: `frank`, `frank-print`, `frank-daemon`, `frank-panel`, `frank-chan`, `frank-factory`, `frank-remind`, `frank-omfg`, `frank-extract` and `frank-github`. They come from the six packages in `BUILD_PACKAGES` in the same file: `frank-cli`, `frank-daemon-bin`, `frank-panel-bin`, `frank-chan`, `frank-factory` and `frank-ext`. The binaries are installed into `~/.local/bin`. A `--prebuilt` or `--prebuilt DIR` install builds nothing and installs from binaries already built (see [The --prebuilt option](#the---prebuilt-option)).

## What install.sh puts where

The default prefix is `~/.local/bin`. `tools/install.sh --prefix DIR` installs somewhere else. A `--prefix` install does not [seed](#seeding) the agent folder, so run a second time with `--seed-only` before the first chat (add `--prebuilt <pair-dir>` if you installed from a pair directory):

```sh
tools/install.sh --prefix DIR --seed-only
DIR/frank
```

- Each binary named in `BINARIES` in `crates/frank-update/src/update.rs` is a symlink in `~/.local/bin`, so `~/.local/bin/frank` runs the installed `frank`.
- Each install is a generation under `~/.local/bin/.frank-install/generations/`. `~/.local/bin/.frank-install/current` names the one in use. A failed install leaves the old generation selected. `frank-daemon.prev` is the build the daemon last ran, kept for rollback.
- The shipped texts come with the generation: `assets/` (themes, the web panel page, bundled extensions and the seats, skills and playbooks) and `tools/` (the scripts named by `update.installedScripts`). `assets` and `tools` in `~/.local/bin` are symlinks into `current`.
- `~/.local/bin/.frank-installed` marks the install. For a build from source its second line names the checkout (`source <path>`), which `frank uninstall` prints; a `--prebuilt` install writes no `source` line.
- The agent folder is `FRANK_CODING_AGENT_DIR` when that is set; else the agent folder the `FRANK_LANE_DAEMON_SOCKET` socket names (its grandparent); else the folder that `~/.local/bin/frank daemon status` names, when that launcher exists; else `~/.frank/agent`. A frank found elsewhere on `PATH` is never asked, so a `HOME` with no install of its own cannot land in another home's agent folder. A `~/.local/bin` install seeds it with the shipped seats, skills and playbooks (see Seeding below).

## PATH

install.sh adds one line to a shell startup file when `~/.local/bin` is not on `PATH`, and says so:

```sh
export PATH="$HOME/.local/bin:$PATH" # added by frank tools/install.sh
```

The file is `~/.zshrc` for zsh, `~/.bash_profile` on macOS or `~/.bashrc` on Linux for bash, and `~/.profile` for any other shell except fish. The shell is the one `SHELL` names; when `SHELL` is not set, bash (which runs the installer) fills in your account's login shell, so on a Mac whose login shell is zsh the line goes into `~/.zshrc`. For fish, and for an install with `--prefix`, it writes nothing and prints the line for you to add. If the line is already in the file, it is not added again. Open a new shell after the install.

The one-line install runs `~/.local/bin/frank` by its full path, so it works before you open a new shell.

## Seeding

When install.sh finishes a `~/.local/bin` install, it runs `frank init --seed-from assets --installed-seed`. That copies the shipped seats, skills and playbooks into the agent folder: each unit the agent folder lacks is copied, and a shipped file you have not changed is refreshed. Nothing you changed is overwritten (`crates/frank-update/src/init.rs`). If seeding fails, install.sh prints a warning and the command to run again; the install itself is complete. An install with `--prefix` seeds nothing unless you also pass `--seed-only`.

Frank also seeds itself. When it starts on an agent folder that has never been seeded (it has neither a `.shipped/` folder nor a roles folder) it copies the seed into the agent folder before the run, the same way. A run that was cut off while seeding leaves a `.seeding` marker, and the next start finishes the seed. A seed folder that does not exist makes this step do nothing (`seed_if_unseeded` in `crates/frank-loader/src/seed.rs`, called from `crates/frank-runtime/src/runtime/setup.rs`).

## Optional programs

Frank starts without these. Each one only switches off its own part.

| program | what it is for | without it |
|---|---|---|
| bun (`extensions.bun`, `eval.jsRuntime`) | runs TypeScript extensions, `.ts` and `.js` hook files, and the JavaScript `eval` kernel | those stay off |
| Chrome or Chromium (`google-chrome`, `chromium` or `chromium-browser` on the `PATH`) | the browser tool (`crates/frank-browser/src/cdp.rs`) | the browser tool stays off, with the error "no Chrome or Chromium binary"; it is also what lets the second agent open a page in a browser. Without it the second agent reads the files and runs what it can, and still says what it could not try |
| Python (`eval.pythonInterpreter`; empty by default) | the python `eval` kernel | the python kernel stays off; a missing interpreter disables only that kernel (`crates/frank-settings/src/eval.rs`) |

## Clean-machine runs (Ubuntu 24.04 and Debian 12)

Measured on 2026-12-30 in fresh Docker containers (empty HOME, no Rust, a source bundle of the pre-release tree, scripted provider, no keys). Steps, in order:

1. Ubuntu 24.04: `apt-get update && apt-get install -y git curl build-essential` (exit 0, 92 s), then `git clone` of that bundle (exit 0), then `tools/install.sh` (exit 0, 657 s, mostly the build), then `FRANK_SCRIPTED_REPLIES_FILE=/tmp/replies.json ~/.local/bin/frank -p --model scripted/scripted-1 "hello"` printed `Hello from a scripted reply.` (exit 0, 7 s). Total 756 s wall-clock from the first `apt-get` to the answer.
2. Debian 12: the same prerequisites (exit 0, 71 s), clone (exit 0), `tools/install.sh` (exit 0, 621 s), the scripted answer (exit 0, 2 s). Total 694 s wall-clock from the first `apt-get`. Then the bare `~/.local/bin/frank` with no terminal exited 1 with `entering the terminal: No such device or address (os error 6)`.

Not run: a clean macOS account. A Mac install builds on that Mac. An empty HOME has no cargo in `~/.cargo/bin`, but any `cargo` already on `PATH` is used first, so the installer fetches rustup online only when no `cargo` is on `PATH`.

## Uninstall

`frank uninstall` lists what it will remove and asks `remove these?`. Answer `y` or `yes`. Pass `--yes` to skip the question; without a terminal and without `--yes` it removes nothing.

First it stops the daemon of this agent folder, the same way `frank daemon stop` does. If that stop refuses (lanes are running and no terminal is there to confirm), nothing is removed.

Then it removes Frank's files: the binary links in `~/.local/bin` and their `.prev` links, `.frank-install`, the `assets` and `tools` links, `launch-unit`, the `.frank-installed` marker, the installed seed `share/frank`, the PATH line install.sh added to your shell startup file, the capacity and daemon service files when they name this bin dir, the daemon's socket, lock, log and token, and the shipped files in the agent folder that you have not edited. It keeps:

- your settings, sign-ins and credentials, sessions, memory and the texts you edited, all in the agent folder;
- provider keys saved in the OS key store under service `frank`: `frank uninstall` and `--purge` leave them there, so remove them with `frank provider rm <provider>` before uninstalling (it keeps a key another account still uses, and says so), or delete the service `frank` items in the OS key store yourself;
- anything it does not recognise.

The machine guard file is shared by every agent directory on the machine and is never removed. Each install path left in place is printed as `kept <path>: <why>`: a binary or `assets` in the folder the running `frank` was started from when `update.binDir` names another, a file or folder under an install name in `update.binDir` that the installer did not make, and everything under those names when `update.binDir` is a system folder or one you do not own. No other folder is looked at.

When it finishes it prints where your files are: `Your files are kept in <agent folder>: ...` with the names it found, and `The source checkout is <path>`, which you delete yourself.

`frank uninstall --purge` also removes the Frank home (`~/.frank` unless `gate.home` says otherwise), which holds the agent folder. It asks again on a terminal, even with `--yes`. Use it instead of a plain `frank uninstall`: after it the `frank` command is usually gone, so delete the folder yourself. The `frank` command stays only when it is kept (an executable outside `update.binDir`, which uninstall prints as `kept ...`). The full list of what is removed and kept is in [update.md](update.md#frank-uninstall).

The checkout is never removed. Delete the `frank` clone yourself when you no longer need it.

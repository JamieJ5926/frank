# Configuration

`frank-config` is the one owner of the app document and the files that sit beside it. The layered `settings.toml` engine is `frank-settings`, described at the end of this page.

## What frank-config owns

- **The app document** (`crates/frank-config/src/app.rs`). `app::load` reads `assets/config/app.toml`, embedded at build time. The `FRANK_APP_CONFIG` variable names a file of the same schema that replaces it for the process. The document holds the default model, the agent directory name and its env override, the tool output limits, the compaction limits, the share, MCP and skill settings, the chat layout values and the `[text]` table path. A key the file does not know is an error, so a typo does not fail silently.
- **The agent directory.** A `frank-daemon` process takes its own `--agent-dir` first, whatever the environment says ([daemon.md](daemon.md)); no other process has that source. The CLI takes `FRANK_CODING_AGENT_DIR` when set, else the agent dir `FRANK_LANE_DAEMON_SOCKET` names (a lane's daemon socket), else the agent dir `FRANK_DAEMON_SOCKET` names (the running daemon's socket, which every local bash shell and eval kernel gets), else `<home>/<agentDirName>`. The agent dir is the socket's grandparent (`<agent dir>/<daemon dir>/daemon.sock`). An empty override is an error that names the variable. `process_agent_dir` resolves it for the running process. The Python and shell helpers in `tools/` use that order with `frank daemon status`'s socket before `~/.frank/agent`; a helper that does not read `FRANK_DAEMON_SOCKET` itself still reaches it through `frank daemon status`. The one shared helper is `tools/agent_dir.py` for Python and `tools/agent-dir.sh` (`frank_agent_dir`) for shell; the tools import or source it. Only the tools installed, copied or streamed alone carry an inline copy: the shell tools `tools/capacity-sample.sh`, `tools/install.sh`, `tools/land-batch.sh`, `tools/scripted-tests.sh`, `tools/scratch.sh` and `tools/probe/scripted_pair.sh`, and the Python tools whose `except ImportError` branch carries a copy for when they are copied alone. A tool that takes its own agent-dir argument, and `tools/install-verify.sh` (which reads `FRANK_CODING_AGENT_DIR`, then the status socket, as `docs/update.md` says), is not on this lookup. `frank-build`'s `settings::resolved_agent_dir` takes the first two steps only (`FRANK_CODING_AGENT_DIR`, then the lane socket), and its callers fall back to `~/.frank/agent`.
- **A build folder never uses the live agent directory.** A binary run from a cargo build folder (an ancestor directory named `target`, or one holding a `CACHEDIR.TAG` file) never uses a live agent directory: not the passwd-home `~/.frank/agent`, nor the lane daemon's `FRANK_LANE_SCOPE` directory. It uses `$TMPDIR/frank-build-agent` instead, and inside a lane the lane's own scratch. A command that sets another `FRANK_CODING_AGENT_DIR` keeps it; setting the live one explicitly is redirected too. A build binary whose agent dir comes only from a shell's daemon socket (`FRANK_LANE_DAEMON_SOCKET` or `FRANK_DAEMON_SOCKET`) is also redirected to `$TMPDIR/frank-build-agent`. The installed frank is unchanged.
- **The lane live-write refusal.** `refuse_lane_live_write` refuses a settings write from a lane tool process when it would land in the live agent directory. The caller names the socket env variable and passes the loaded document. The live directory comes from the passwd entry, not `HOME`, because the installed launcher sets `HOME` to the Frank home.
- **The OS key store** (`keychain.rs`). `read`, `write` and `delete` take a service and an account and go through `keyring-core` to the store for the platform: the macOS Keychain, Windows Credential Manager or the Linux Secret Service. Provider keys use service `frank` and the env name as the account. A missing store is a `KeyStoreError` that names it; a secret is never printed or logged. `frank login <provider> --key-env VAR` needs no store: its `[accounts.<label>]` row holds `keyEnv = "VAR"` and reads that variable on every call. A pasted key (`--key-from-stdin`) on a machine with no store is refused before it is read, with the message that names the variable to set and the run that reads it: `frank login <slug> --key-env VAR` for a provider the catalog lists, or `frank provider add <slug> --base-url URL --key-env VAR` for one it does not.
- **The root registry** (`roots.rs`). `RootRegistry` owns the roots file the daemon reads and the `frank roots` command writes. A root's session id is checked by `frank_fs::session_id::assert_valid_session_id`.

## What frank-config does not own

- **The typed settings sections** (`[compaction]`, `[share]` and the rest of the keys a user sets in `settings.toml`). The layered settings engine is `frank-settings`; The app document's `[compaction]` and `[share]` sections are typed in this crate (`CompactionLimits`, `ShareConfig`), and `frank-settings` re-uses them.
- **The theme's moved-key check.** A look key left under `[chat]` in `app.toml` is refused by the theme owner. The caller passes that check to `app::load`, because this crate cannot name the theme crate.
- **Frank's text.** The `[ai]` section of a text file is parsed and not installed until frank-ai has a text table.

## Where keys and chat text are stored

Under the agent directory (`~/.frank/agent` by default):

| what | path | mode |
| --- | --- | --- |
| Chat transcripts | `sessions/<folder>/<time>_<id>.jsonl` | file 0600, folders 0700 |
| Session archive and metrics index | `data/sessions.sqlite`, `metrics.sqlite` | files and their `-wal`/`-shm` sidecars 0600, the `data` folder 0700 |
| Daemon socket, token and lock | `daemon/daemon.sock`, `daemon/token` | folder 0700, socket and token 0600 |
| Portal devices, code, posts and replies | `portal/` | folder 0700, files 0600 |
| OAuth logins | `oauth/` | folder 0700, files 0600 |
| Placeholder key | `secret-placeholder.key` | 0600 |
| Settings and accounts | `settings.toml`, `accounts.toml` | process umask (0644 with the usual 022); accounts holds labels and key-store item names, not keys |

API keys stay in the system key store: the macOS Keychain, Windows Credential Manager or Linux Secret Service, under service `frank`. An account added with `frank login <provider> --key-env VAR` stores no key; it reads that variable on every call. [privacy.md](privacy.md) says what leaves the machine.

## Role folder files

A role folder's `skills.toml` accepts `autoload`, `catalog` and `on_demand`, and its `extensions.toml` accepts `extensions`. A key either file does not know is refused at load time, with an error that names the key. `on_demand` and `extensions` are refused as unsupported while they are non-empty; an empty list loads.

An `autoload` or `catalog` name that matches no skill prints a warning. Write it `name?` for a skill the user may or may not have installed, as the shipped roles do: it is selected when the skill is found and prints nothing when it is not. A misspelt `name?` is therefore silent too.

`frank init` and the update step never change a shipped file you edited, and they never merge one. Each shipped file has a record under `.shipped/` in the agent directory, holding the bytes last shipped. A file whose bytes equal its record is replaced when the seed ships a newer copy. A file you edit is no longer equal to its record, so the installer leaves it as it is and prints a `kept` line; to take the seed's copy again, delete your file and run `frank init` once more. The first refresh after your edit empties that record, and an empty record never matches a file, so the file stays yours from then on. A file the seed no longer ships is kept, with its record, and is never deleted. `frank init --volume NAME` (macOS) sets up a separate volume for lanes and reads its folder names from the global-only `init.volumeProjectsDir`, `init.volumeLanesDir` and `init.volumeScratchDir` keys (defaults `Projects`, `lanes` and `scratch`); see [cli-subcommands.md](cli-subcommands.md#frank-init---volume-name-a-separate-apfs-volume). The shipped seats each name one model (their `model` list holds one `@role` entry), with no fallback.

A role folder's `role.toml` may set `deliverable` to `code`, `vault`, `verify`, `research` or `pr`. It is the seat's default when a task item names no `deliverable`. A value on the item wins. Any other value refuses the role folder, and the error names the file and the allowed values. A role that `extends` another inherits the key. The shipped `docs-keeper` sets `verify`.

A role folder in the agent directory that you made or edited keeps its own `role.toml`. If it does not extend the shipped seat, add the `deliverable` line to it yourself.

A seat's `agent.md` `tools` list names a tool by its bare name, or a tool with a path scope as `tool(glob,glob)`. A scope is refused when it has unbalanced parentheses or an empty name or glob. A `write(glob)` entry confines the seat's writes to the directories its glob names, each root resolved through `tools.writeScopeRoots`: `write(research/**)` allows writes under `research/` only, and a write outside it is refused by the sandbox. A root that the map does not define leaves the seat with no `write` tool and one line naming the key to set. The full rules, including the bash rule, are in [the seat write scope](tools.md#seat-write-scope). `frank role show <seat>` prints the entry as `tools_scope`. A seat whose `role.toml` names `extends` gets the union of the base seat's tool lists and its own, so a tool the base seat lists reaches it unless its own or the base's `tools.toml` names that tool in `deny`.

A role folder or flat `agents/*.md` file under a retired seat name (`frank-deep`, `poteto-agent-deep`, `track-lead`, `poteto-agent`, `pot`, `owner`) never loads: the loader skips it with the notice `<path>: retired seat "<name>" ignored; use <replacement>` (`crates/frank-loader/src/folder.rs#RETIRED_SEATS`), the replacement being `lead` for the first three and `frank` for the last three. The notice is emitted once per process for each folder, so a daemon run writes it to `daemon.log` once instead of on every role load, and a one-shot command still prints it; the loader still returns it on every scan, so `frank role show` keeps reporting it.

## Seat budget keys: `maxToolCalls`, `wallSecs` and `requests`

Three keys cap a seat's child. No key is set on the reviewer seat (`assets/roles/reviewer/agent.md`), and none is added there.

- `maxToolCalls`: tool calls the seat's child may make before it stops with a spent budget. The `agent.md` frontmatter key is parsed by `budget` in `crates/frank-loader/src/seat.rs` (`budget(fields.get("maxToolCalls"), ...)`, `crates/frank-loader/src/seat.rs#budget`), which fills the seat's `max_tool_calls` field. `role.toml` also sets it (`crates/frank-loader/src/folder.rs#attribute` for `agent.md`, `crates/frank-loader/src/folder.rs#attribute` for `role.toml`).
- `wallSecs`: wall-clock budget in seconds for the seat's child turn. The `agent.md` frontmatter key is parsed at `crates/frank-loader/src/seat.rs#parse_agent` and set at `crates/frank-loader/src/folder.rs#attribute`; `role.toml` sets it at `crates/frank-loader/src/folder.rs#attribute`. The seat's value is combined with the lane's own wall budget by `tighter` (`crates/frank-runtime/src/runtime/build.rs#assemble`) and enforced by the daemon from `chat.lane_wall_secs()` (`crates/frank-daemon/src/lanes/runtime/turn.rs#converse`).
- `requests`: model requests the seat's child may send. It is a `role.toml` key only (`crates/frank-loader/src/role.rs#RoleToml`, `crates/frank-loader/src/folder.rs#attribute`). A lane's own request budget is combined with it by `tighter` (called at `crates/frank-runtime/src/runtime/build.rs#assemble`, helper at `crates/frank-runtime/src/runtime.rs#tighter`), so the smaller set cap wins.

An unset tool-call or request limit is unlimited (`crates/frank-tool-trait/src/budget.rs#UNLIMITED`, `UNLIMITED`, applied at `crates/frank-tool-trait/src/budget.rs#Budget.new`).

## Seat MCP servers: `mcp` and `mcpExclude`

A seat's `agent.md` frontmatter picks the MCP servers its children may connect, per seat (decision G-SUBAGENT-MCP, 2026-10-22: child MCP is customizable per seat). The loader reads both keys in `crates/frank-loader/src/seat.rs`.

- `mcp` is an allow list: a YAML list of server names, or one comma-separated string. It is applied first. A seat with `mcp` connects only the named servers, and `mcp: []` connects none. Without `mcp` the seat gets every plain server, plus each frank row its `extensionTools` reach.
- `mcpExclude` is a deny list of server names. It is applied after `mcp`, so a name in both lists is left out. The seat connects every server `mcp` left, minus these. A value that is not a list is a load diagnostic that names the key, and the seat excludes nothing.
- An `extends` base can supply either key. The seat keeps its own `mcp` when it sets one, and takes the base's otherwise. `mcpExclude` takes the base's list when the seat's list is empty (`crates/frank-loader/src/folder.rs`).
- Both keys apply to the build of a lane that runs the seat, because a lane runs the seat it was spawned on (`crates/frank-runtime/src/runtime/build.rs`). A child takes the keys of its own seat, not those of the seat that spawned it. `frank seats` prints the count for `mcp` and the names for `mcpExclude` on each seat's line.

When a server starts: a plain stdio row is started once per host process to learn its tool list; every other lane starts its own copy on that lane's first call to one of that server's tools. The first plain stdio connect is capped by `startupWaitSecs` in the app document's `[mcp]` table (10 seconds by default): on that cap the server is stopped and the lane gets the failure. Lanes that build while the first connect runs wait for it and share its failure; a failure is not remembered, so a later lane tries again. The remembered list is keyed by the row's whole config and the directory the server runs in: the row's `cwd`, or else the lane's directory. A linked git worktree shares its main checkout's list, unless the row names no `cwd` and its command (with a `/`), an argument or an `env` value (also the part after a `=`) is a relative path that exists in the worktree or at the same place in the main checkout. A server that reads its directory without the row naming a file in it still shares that list. The list is refreshed when a call's handshake runs, and `/reload` forgets every list in the process that reloads, so the next lane starts the server again. A lane's first call starts its server without that startup cap; each handshake request is bounded by the row's timeout (`timeoutSecs` or `timeout` in `mcp.json`), else `requestTimeoutSecs` in the app document's `[mcp]` table (60 seconds by default). When a call's start or restart fails its handshake, the tool error carries the last lines of the server's stderr (at most `stderrTailChars` characters of the `[children]` table), with its secrets hidden as in a failed connect. Except for that first connect, a lane that calls no tool starts no process; a server started by a call is stopped after `mcp.idleStopSecs` with no call in flight, and the next call starts it again. Frank rows and `url` rows connect when the lane is built, as before, capped by `startupWaitSecs`. `--offline` (or `offline = true`) connects no MCP server and starts none on a first call.

Example seat frontmatter, a researcher that may use two servers and not a third:

```markdown
---
name: researcher
description: Reads sources and answers with citations
tools: read, grep, find, bash(research/**)
mcp: [docs-search, web-fetch]
mcpExclude: [web-fetch-admin]
---
```
A role folder's `agent.md` holds its front matter (`name`, `description`, `model`, `delegation`, `thinkingLevel`, `tools`, `extensionTools`, `autoloadSkills`, `offer`) and ends with the seat canary line. `extensionTools` grants extension tools by name or `*` to that seat only; a task child gets them only through its own seat's key, never from `defaultExtensionTools`. Its `thinkingLevel` is the only setting a role keeps there. The model of a role lives in its `[modelRoles]` row in `settings.toml`, never in `agent.md`. `frank role set ROLE MODEL --thinking LEVEL` writes the model to the `[modelRoles]` row and the level to the `[thinkingLevelsByRole]` row, both in `settings.toml`, and leaves `agent.md` alone, `frank role new` and `frank role clone` create the `agent.md`, `brief.md`, `role.toml`, `skills.toml`, `tools.toml` and `extensions.toml` files (the last five only when the source role has them). With `frank role new --tools`, the copied `tools.toml` drops its `allow` key (a `deny` key is preserved; a file left with no keys is not created), so the new role's effective tools are exactly the `--tools` list, narrowed only by that `deny` — without `--tools` (as in `role clone`) `tools.toml` is copied unchanged, and `frank role rm` moves the folder to `<agent-dir>/_backups/roles-deleted-<unix seconds>/` instead of deleting it. The verbs and their exit codes are in [cli-subcommands.md](cli-subcommands.md#frank-role-and-frank-model-set-a-roles-model-create-roles-list-the-catalog).
>
## Agent types switched off (`offer`, `enabledAgents`)

A role folder's `agent.md` may carry an `offer` header key. With no `offer` key the agent type is on from the
first start. `offer: factory` switches it off until `frank factory on` switches on the factory agent types, and
`frank factory off` switches them off again. `on-request` is list-only: it is off until its name or `"*"` is in
`enabledAgents`. Any other value is a diagnostic and the agent type is on from the first start.

The global setting `enabledAgents` lists the agent types switched on, by seat name, and `"*"` switches on
all of them. Its default is an empty list. `frank role on <name>` adds a name to it and `frank role off
<name>` removes it. A type named in `enabledAgents` stays on after `frank factory off`. `frank role list`
shows which types are on. When the active profile, or the `--config` overlay, sets `enabledAgents`, `frank role on`
and `frank role off` refuse and name that profile or file, because the global file they write would have no
effect; edit the profile instead.

Seats whose `agent.md` carries no `offer` key are on from the first start. Seats carrying `offer: factory` are
switched on by `frank factory on` and off again by `frank factory off`. `enabledAgents` naming a type, or
`"*"`, switches that type on at any time, and a type it names stays on after `frank factory off`.
`frank role on`, `frank role off` and `frank role list` follow the same state. The shipped seat inventory is
root-capabilities.md.

A seat that starts helpers also switches them on, and it does so when the seat is always on or already on:
`frank role on reviewer` switches on `watcher`, for example.

- `frank role on root` also switches on the helpers that `root` starts.
- `frank role on task` also switches on the helpers that `task` starts.
- `frank role on explorer` also switches on the helpers that `explorer` starts.
- `frank role on reviewer` also switches on the helpers that `reviewer` starts.
- `frank role on verifier` also switches on the helpers that `verifier` starts.

`enabledAgents = ["*"]` switches on all of them at once.

A seat started by name may also start the types in its own `spawns` list, even when they are switched off, so a
playbook's helpers run on a new install. A type that is not in that list is refused, as below. A seat with no
`spawns` list, such as the root chat, is refused for a switched-off type. Shipped skills name the `explorer`
fallback when a helper type is switched off.

A run that starts a switched-off agent type is refused with the line:

    Agent type "planner" is switched off. To switch it on, run `frank role on planner`, then start it again.

## The `[skills]` table

`[skills]` holds `dirName` (the skills folder under the agent and project config directories), `maxNameLength` (64), `maxDescriptionLength` (1024) and `maxFileBytes` (1048576, the largest skill file read whole). The shipped values are the defaults; the skill loader still builds its limits in code and does not read this table yet. The `@import` refusals in a context file (an unreadable, missing or cyclic import, one past the depth or size limit, or one outside its directory) are reported as diagnostics, and their `@name` line stays in the text.

The root seat reads its own role folder's `skills.toml` the same way a child seat does: `autoload` names the skills its prompt lists, and `catalog` names the skills it may resolve on demand (`skill://name`, `/skill:name`). If the root seat names neither key, every discovered skill is both listed and in the catalog. The catalog keeps a skill resolvable by `skill://` even when it is not autoloaded, so narrowing `autoload` shrinks the prompt's skill list without making the skill unreachable.

`[context]` holds `maxExpandedBytes` (default 1048576, the most imported text inlined into context files in one load). Past it, expansion stops with one diagnostic and the remaining `@path` lines stay as written.

## Agent-Reach

`agent-reach` 1.6.3 is installed as `<agent-reach binary>` in the user's local bin folder, a symlink into uv's tools folder (`<uv tools folder>/agent-reach`), and its Claude plugin folder is `<agent-reach plugin folder>`, wherever you cloned it. Agents run with `HOME=<agent home>`, their own home folder, so their channels, browser, tools and cooldowns live in `<agent home>/.agent-reach`; your own state is in `<your home>/.agent-reach`, outside the agent home. The plugin is not in either live agent dir's `frank ext list`, so frank does not register it: the researcher role calls the binary through bash. Its default stays off, because no agent directory names it in `extensions.claudePlugins`.

The default channels `github`, `youtube`, `v2ex` and `web` need no `add`, and `github`, `youtube`, `v2ex` and `web read` work with no login. Reddit's filter answers an anonymous read request with its block page (HTTP 403 / `PLATFORM_BLOCKED`; its HTML shows "Prove your humanity"), and X returns `NEED_LOGIN`. You log in once yourself with `HOME=<agent home> agent-reach login reddit` or `HOME=<agent home> agent-reach login twitter`; this opens a visible Chrome window on that site's login page and saves the session in the agents' shared browser. Reddit's network-security filter can also block reads from some networks with an HTTP 403 "blocked by network security" page even when logged in; logging in again does not fix that. Never log in as an agent, never copy browser cookies and never post. `web search` uses Exa's free hosted quota and can answer `RATE_LIMITED`; a rate limit sets a one-hour channel cooldown in `state.json` that blocks `web read` too, so use Frank's `web_search` first. `agent-reach read` must be checked by its returned text, not only its `ok` field.

To register the plugin for one agent dir, append its folder to `extensions.claudePlugins` in that dir's `settings.toml` (one line under `[extensions]`: `claudePlugins = ["<absolute path to agent-reach-plugin>"]`, or the folder appended to the existing list). For the live agent dirs (`~/.frank/agent`) this is NEEDS ROOT; the root makes that edit. `extensions.claudePlugins` is a live key, so `/new` or `/resume` picks it up and `/reload` does not.

## The shipped file

`assets/config/app.toml` ships the default values. A value there is a default, not a constant: changing it changes what Frank does after a rebuild, or without one when `FRANK_APP_CONFIG` names an edited copy.

The vendored old-Frank tree (`crates/frank-sidebar/assets`, read through `panel_assets` in frank-sidebar) is not compiled into the binary. Its files ship under `<binary dir>/assets/old-frank/` (the folder is still named `old-frank`), and `asset_path` and `read_asset_text` look in the project's `.frank` directory, the agent directory and its `defaults` directory first, then that shipped directory. Nothing falls back to a compiled copy: a file no root holds is an error that names every path tried. Every install path copies the tree beside the installed binary: `frank update`, `frank host update`, `tools/install.sh` and `tools/install-verify.sh` (maintainer only, not in this repository).

Every install puts the whole `assets/` tree at `<binary dir>/assets`, because the built-in themes, the web panel page and the bundled extensions are read from there at run time; a UI text file or the `default` theme that is missing falls back to the copy in the binary, the rest fail. `tools/install.sh` and `frank update` stage it with the binaries. `frank host update` puts it there in its install step too, and its seed step, `tools/install.sh --seed-only`, replaces `<binary dir>/assets` (on a generation layout, the live generation's) with that tree and its `old-frank` files. The step builds the tree at `assets.new`, renames the old one to `assets.old`, renames the new one in and only then deletes `assets.old`; a run cut off between the two renames leaves the old tree at `assets.old`, and the next `--seed-only` run renames it back before it does anything else. `tools/install-verify.sh` (maintainer only, not in this repository) refuses a candidate pair, and fails an install, that lacks `assets/themes/light.toml`.

The shipped `assets/text` files are merged per key over the compiled-in copy (`crates/frank-config/src/text.rs#deserialize_table`): a missing key comes from the program's own copy, and a key the reading program does not know is ignored, so an older chat or daemon keeps working after an install adds a text line. A person's own `[text] file` override is still strict (`deny_unknown_fields` in `crates/frank-config/src/text.rs#parse_override`), so a typo in it is reported. New keys used to need a file the older loader did not read: `assets/text/tui-redesign.toml` (the redesign footer's context format), `assets/text/tools-yield-rule.toml` (the yield tool's description, user-only choices, take-named-default rule and no-message refusal) and `assets/text/tools-todo-status.toml` (the ask tool's too-many-questions error, the one-lane pool format and the goal idle notice) are listed in the text loader's `AREAS` only from this build on. The todo tool's wrong-status error stays in `assets/text/tools-agent.toml`, because the previously released daemon already reads that table and requires `wrongStatus`. The UI text tables (`assets/text/*.toml`), the built-in themes (`assets/themes/*.toml`), the export viewer (`assets/export-html/`), the panel page (`assets/panel/index.html`) and the bundled extension sources (`assets/ext-ts/`, `assets/ext/`) are not compiled into the binary either. Each owner reads its files from the asset directory `frank_fs::assets` names, `<dir of the executable>/assets/`. Only the daemon pins it: a daemon from this build on resolves the directory once, at the top of `main` (`frank_runtime::pin_shipped_dirs`, which covers the shipped assets and the built-in themes), and leases its generation, so later installs neither redirect it nor prune that generation while it runs. Every other process resolves the directory on each read and follows the current generation. A user theme file in `<agent dir>/themes/<name>.toml` still layers over the built-in `themes/<name>.toml`. A file the install did not copy is an error that names its path, never a silent fallback to the copy current at build time. A `cargo run` puts no `assets/` beside `target/debug/frank`, so a development run needs `ln -s "$PWD/assets" target/debug/assets` once.

`tests/bake/allowed.tsv` lists every remaining compile-time embed under `crates/`; a new `include_str!` or `include_bytes!` fails `tests/bake/check.sh` until its row is added.

## The /settings screen

`/settings` in the chat opens the settings screen. With `chat.settingsView` at its default `basic` it
lists these 15 settings, each under its own name in the screen:

- **Model** (`defaultModel`): the model the chat starts on.
- **Provider** (`defaultProvider`): the provider a bare model name is looked up under.
- **Thinking level** (`defaultThinkingLevel`): how hard the model thinks at startup.
- **Theme** (`theme`): the colours the chat is drawn with.
- **Light theme** (`chat.lightTheme`): the theme used when the terminal has a light background.
- **Ask before running** (`tools.approvalMode`): how often Frank asks before a tool runs.
- **Sandbox** (`sandbox.mode`): how far shell commands may change files on disk.
- **Folders it may write** (`sandbox.writeRoots`): extra folders the shell and the file tools may change.
- **Folders it may read** (`tools.readRoots`): folders `read` may open outside the project.
- **Project trust** (`defaultProjectTrust`): whether a project's own settings are trusted when no decision is stored.
- **Models in the picker** (`enabledModels`): which models `/model` offers.
- **Message while busy** (`chat.busyEnter`): what the send key queues while a reply runs.
- **Full screen** (`chat.tuiMode`): whether the chat takes the whole terminal.
- **Hide thinking** (`chat.hideThinkingBlock`): whether thinking blocks are left out of the transcript.
- **Panel size** (`panel.dockCols`): the widest the side panel may grow.

Tab shows the rest of the keys. Typing a filter searches every setting. To list every key from the
start, set this in `settings.toml`:

    [chat]
    settingsView = "advanced"

## Layered settings (frank-settings)

`frank-settings` reads `settings.toml` in layers. Its shipped defaults are `assets/config/settings-defaults.toml`; the keys of the settings registry are the only keys a layer may set.

- **Layer order.** The `settings.d/*.toml` files in the agent directory are read first after built-in defaults, sorted lexicographically by filename and merged in order, then the global file (`settings.toml` in the agent directory, which wins over `settings.d` on conflict). A project file (in the project's config directory) is read on top of the global layers, and it wins for project-settable keys it sets. `settings.d` is only read in the agent directory, never for a project. Only `.toml` files in `settings.d` are read (no dotfiles, no `.bak*` names, no subdirectories); each is checked like `settings.toml`, and a symlink resolving outside the agent directory is refused with an error naming its path. `frank config check` checks every `settings.d/*.toml` and names the file on each error, and `frank config show` (plain and `--json`) reports `settings.d/<file>` as the source for keys it set. The selected setup's (profile's) `[settings]` patches come over the global file, its parents' `profile.toml` files first and its own last. For the default setup the project file is laid over the patches again, so the project's keys win; a setup the project, the chat or a task item chose keeps its patches over the project's keys. The `--config` overlay is the top layer of a run. See [Named setups](#named-setups). A safe floor (`safe::engage`) skips every file and runs on the built-in defaults.
- **Untrusted projects.** A project file is read only when the project is trusted. An untrusted project cannot change a setting.
- **Global-only keys.** A key whose registry row says it is not project-settable is dropped from a project file; the global or default value stays.
- **Unknown keys.** A launch drops a key the registry does not know and prints a warning that names it. The strict check (`check_file`) refuses the file and names the key. The overlay accepts only its own tables, and refuses any other with an error.
- **Moved keys.** A key that moved to the theme is a hard error at load. The error names the file and the new key.
- **Strings.** A value that starts with `!` is a shell command only in the global file; a project file's `!command` resolves to the empty string. A `$NAME` reference resolves only for names on the allowlist (`HOME`, `PATH`, `USER`, `SHELL`, `TERM`, `TMPDIR`, `LANG`).
- **Scope of this unit.** `frank-settings` holds the core keys and the `session`, `handoff` and `init` groups. The other settings groups (chat, panel, providers, tools and the rest) are lifted in a later unit; until then their keys count as unknown, and the overlay takes no tables.

`doctor.extraStores` is a project-settable array of tables, empty by default. Each `[[doctor.extraStores]]` row adds one big-store row to `frank doctor`: `name` labels the row and its `data/store-sizes.tsv` samples, `path` is the store measured (a path that does not exist is skipped; `~` expands), and optional `maxGb` caps the row in GiB and FAILs it over the cap. [daemon.md](daemon.md#disk-bounds-frank-doctor) describes the rows and the samples.

```toml
[[doctor.extraStores]]
name = "big-store"
path = "~/big-store"
maxGb = 500
```

A machine that only takes builds sets `buildOnly = true` on its `[machines.<name>]` row: it runs no Frank daemon, so `frank doctor` reports `<name> build-only, no daemon` instead of a failing peer, and `frank host update <name>` refuses with the cause instead of installing a daemon nothing on that machine would start. `[machines.build-host]` is the row that sets it: this machine is an overflow build machine only, the placing daemon's `remote.autoPlace` is false so no unnamed spawn sends a lane there (an explicit `--machine build-host` still does), and `build.remote.machines` is how builds reach it.

Placement is configured in two places. Each `[machines.<name>]` row carries `priority` (lower chosen first, 100 when unset), and `[remote]` carries `localPriority`, `localMax` and `placeLoadFactor`; each of these keys has its own row in the key table in `docs/settings.md`, under Daemon and devices.

Offloading old transcripts to another machine is configured by `sessions.offload.host`, `sessions.offload.folder`, `sessions.offload.keep` and `sessions.offload.batchFiles`. The feature is off until the host and the folder are set. See [Offload to another machine](sessions.md#offload-to-another-machine).

## Named setups

A setup is a profile: a `profiles/NAME/profile.toml` in the agent directory. It sets the model each role runs on (`[models]`), the thinking level of each role (`[settings.thinkingLevelsByRole]`), the review (`[settings.task]`), the review rounds of each priority level and a cap per agent. One example file:

```toml
# profiles/fast/profile.toml
[models]
feature-builder = ["anthropic/claude-haiku-5-5"]
reviewer = ["anthropic/claude-haiku-5-5"]

[settings.thinkingLevelsByRole]
feature-builder = "high"
reviewer = "medium"

[settings.task]
review = "panel"

[settings.task.panels]
reviewer = ["anthropic/claude-haiku-5-5@high"]

[settings.priority.normal]
reviewRounds = 1

[settings.lanes]
defaultBudget = 5
```

`task.review` is `none` (no reviewer), `one` (one reviewer on the review seat's own model) or `panel` (one reviewer per `task.panels` entry of the review seat). `reviewRounds` is set in one `[settings.priority.<level>]` table per priority level; a feature-builder runs at `high` by default. `lanes.defaultBudget` is the USD cap per agent.

Four places choose a setup. The widest is first; the narrowest wins, and the chosen setup reaches every agent below it:

| Place | Where it is set | Scope |
|---|---|---|
| default | `activeProfile` in `settings.toml` in the agent directory | every project without its own choice |
| project | `activeProfile` in the project's `.frank/settings.toml`, read when the project is trusted | this project |
| chat | `--profile NAME` at launch, or `/profile NAME` in a chat | this run or this chat |
| one ask | a `task` item's `profile` (root chat only) | that item and every agent below it |

An unknown name is refused: a chat or a task item names a setup with no folder and gets an error.

A project's own rows win over a default setup: its `[modelRoles]` and `[settings]` keys beat the default setup's. A setup that the project, the chat or a task item chose wins over the project's own rows.

To see which setup a run uses, run `frank role table`. It prints four setup lines first: `setup` (the name and the place it was chosen: `this run`, `project` or `default`), `reviews`, `rounds` and `budget`, each followed by the place it came from. Each seat row then has a `MODEL FROM` column and a `FROM` column, whose place words are `setup NAME`, `project`, `settings`, `--config` or `built-in`, or the role folder file that names the value (`agent.md` or `role.toml`). `MODEL` is the model a new agent of the seat starts on: the row its route starts on, which is the first of the seat's models that the catalog has and whose provider is not switched off (`frank provider off`), else the default model when the catalog has none of them, whose place is that of `defaultModel`. When the catalog has models for the seat but every one of their providers is switched off, `MODEL` is the first of those models and `WARN` gives the lane's refusal. `WARN` also shows `asked-not-used` when the value asked for is clamped to a different one. A `WARN` value in any seat, panel or preset row makes `frank role table` exit 1. A seat whose `agent.md` or `role.toml` names its model as `@alias` shows the place of that alias's `[modelRoles]` row under `MODEL FROM`, and a model from the header of the seat's playbook shows `playbook NAME`, or that row's place when the header names `@alias`. A setup row for the seat or its playbook that gives the model (`setup NAME`) comes before the seat's own entries, and the playbook header before both. A seat that cannot start shows `-`, and the reason follows the table. `frank role list` prints the same model for every seat, with the file that names it instead of the place word. A selected setup that did not load (a `profile.toml` that does not parse, or a name with no folder) falls back to `default`; its diagnostic follows the four setup lines as `warning: <diagnostic>`. A run prints the same diagnostic once to stderr when it starts, and a `task` item that names such a setup fails with its parse error.

To give one kind of job its own model in a project, add a row to the project's `.frank/settings.toml`: a `[modelRoles]` row for the model, and a `[thinkingLevelsByRole]` row for the level. The role names are `bug-fixer`, `feature-builder`, `reviewer` and `researcher`.

The run records its setup in `lane_runs.profile` in the session archive. The column is empty for a run that chose no setup, or one that applied only `default`.

## The one Frank home (`gate.home`)

`gate.home` (a path, global layer only) is the one directory Frank's build state derives from. Empty,
its default, is the agent directory's parent, so an agent folder inside `.frank` reads the `.frank`
folder itself and no home path is written in code. A relative value resolves against the agent
directory, and `~` expands.

Six keys take their path under the home, from the `HOME_DERIVED` table in
`crates/frank-settings/src/gate.rs`, which the resolvers and `frank config show` both read:

| Key | Under `gate.home` | Shipped value (home unset) |
|---|---|---|
| `gate.root` | `builds/land` | `/tmp/frank-land` |
| `gate.slotDir` | `builds/slots` | `/tmp/frank-build-slots` |
| `lanes.targetDir` | `builds/land/target` | empty: `target` under the update worktree |
| `lanes.warmTargetDir` | `builds/land/target` | empty: `target` under the update worktree |
| `update.binDir` | `bin` | `~/.local/bin` |
| `lanes.retroLedger` | `agent/retros.tsv` | `~/.frank/agent/retros.tsv` |

- A value you set on one of the six wins over the home. A key that still holds its shipped value
  counts as unset, and the home decides it. Each shipped value is read from its own group's
  `DEFAULTS` text, so no default is written twice.
- With no home set, all six keep their shipped values, so a machine that has not adopted a home sees
  exactly the paths it saw before. `frank config show` prints both states: the shipped values with
  no home, and the paths under the home once one is set.
- The readers are `gate::root` and `gate::slot_dir` in
  `crates/frank-settings/src/gate.rs`; their callers reach the resolved path without naming it, among
  them the lane runtime (`crates/frank-daemon/src/lanes/runtime/accessors.rs`), the doctor's
  silent-fault `remote` row and `frank lane list` (its `where it runs` line). Only `frank update`
  reads the two lane target keys (`crates/frank-update/src/update.rs#target_dir`). `update.binDir` is resolved at
  `crates/frank-update/src/update.rs#install_dirs` and `lanes.retroLedger` at
  `crates/frank-daemon/src/orch/mod.rs#settle` and `crates/frank-diagnostics/src/status.rs#top_improvements`; those
  three read the raw value, so a home moves `frank config show`'s value before it moves them.
- `tools/build-slot.sh` (maintainer only, not in this repository) takes its own default for the same directory (`BUILD_SLOT_DIR`), so a home
  that moves `gate.slotDir` has to move the script's default with it.

## The gate identity (`gate.identity`)

`gate.identity` (a string, project layer, in the `[gate]` table of the repo's `.frank/settings.toml`) names the author and
committer the gate and the landing shell tools write on trunk history. Its value is one `Name <email>` string. The
value lives only in that file, never in code.

- Empty, the default, inherits the global git identity, as before: gate merges and record commits, and the landing shell
  tools, take `user.name` and `user.email` from the global config.
- A malformed value (not exactly one `<...>` with a nonempty name and a nonempty email with no whitespace;
  spaces in the name are allowed) is an error naming `gate.identity`, and the
  gate refuses rather than writing a commit under the wrong identity.
- Set, it forces both author and committer on the gate clone's merge commits and its green-record commit, and on every
  commit the landing shell tools (`tools/root-land.sh`, `tools/land-branch.sh`; maintainer only, not in this repository) make on trunk. The determinism rule in
  `docs/gate.md` then rests on this configured identity instead of the global one: the same head and trunk give the same
  sha on every run, whichever machine's global config happens to be loaded. The key row itself is in `docs/settings.md`
  under Gate; this section is the rule it carries.
- Each lane's shell gets its own git settings file `<lane dir>/gitconfig` written by the daemon before the lane runs: it includes the shared global gitconfig and names the author as `user.name` and `user.email`: from `gate.identity` when it is set, else from the shared gitconfig's own `user.name` and `user.email` when it has them. The shared gitconfig is the daemon's `GIT_CONFIG_GLOBAL`, unless that names a lane's own `<lane dir>/gitconfig`, in which case it is git's two global files, `$XDG_CONFIG_HOME/git/config` (or `$HOME/.config/git/config`) then `$HOME/.gitconfig`. The file is read from the trunk checkout's `.frank/settings.toml` (a lane worktree takes its main checkout's), and from the global settings when the project has none. `GIT_CONFIG_GLOBAL` in a lane's shell points at it, so `git config --global` in one agent changes that lane alone and the shared file stays as it was. On macOS only, the lane's file also sets `grep.threads` to `tools.walkConcurrency` from the global settings, so `git grep` does not start one thread per core. To use another number, set `grep.threads` in the shared gitconfig or the repository's git config, or pass `git grep --threads <n>`: each of these wins. The lane's file is written once, so a changed `tools.walkConcurrency` reaches only lanes that have no file yet.

## The research map on a placed agent (`kb.dir`, `kb.map`)

`kb.dir` names the knowledge base folder and `kb.map` the research map in it. Both keys stay per machine: their scope is `machine`, so `frank host update` never sends them ([update.md](update.md#agent-folder-and-checkout)). The key rows are in [settings.md](settings.md).

When the global `kb.dir` is set on the machine that places an agent, placement ships that machine's map to the machine the agent runs on. When `kb.dir` is empty there and `kb.map` has its default, the placed agent reads `kb-received/MAP.md` under that machine's own agent folder (`RECEIVED_MAP_DIR` and `AGENT_MAP_FILE` in `crates/frank-memory/src/kb/mod.rs`).

- The map is sent whole at every placement, about 7.4 MB each time, and replaces the copy an earlier placement left. A lane sees the map as it was when it was placed. A later edit reaches that machine with the next placement on it.
- An explicit `kb.dir` on the placed machine wins: an agent there reads that folder and not the shipped copy.
- A machine whose `kb.dir` is empty ships nothing, so a received copy is never passed on.
- A shipment that fails is logged in one line and does not stop the placement. The agent then reads the copy already there. With an empty `kb.dir` and no copy, the `kb` tool is left out of the run.

## `frank config show`

`frank config show` prints every settings key as `id = value (origin)`, then the accounts. `--overlay FILE` applies a sparse overlay to the shown values, in the same order a run applies it; the overlay may patch only the `[bash]`, `[chat]` and `[panel]` groups. The command starts no agent. It adds no config key, so it has no default row here.

`frank config show --key KEY` prints one key, or one row below a table, such as `modelRoles.reviewer`. Add `--why` to print, under the row, the file and line that set the value, the reason comment above that line, and the newest change-log row of the key. With `--json` the document gets a `why` object with `file`, `line`, `reason` and `change`.

Test profiles used by the pot simulation are not shipped profiles; they are kept for the maintainers under `tools/pot-sim/profiles/` and are not in this repository.

`frank config set KEY VALUE` (or `KEY=VALUE` pairs) writes one settings value (or a `modelRoles`, `thinkingLevelsByRole`, `task.presets` or `modelSets` row, or a nested `task.presets.<name>.<field>` / `modelSets.<name>.<role>` field) into the file that owns it, after copying each touched existing file once to a `<name>.bak-<unix seconds>` backup. A row or table goes to `<agent_dir>/settings.toml` when `settings.toml` already defines that row or table directly, else to the single `settings.d/*.toml` that defines it, else `settings.toml`; scalars go to the file already holding the key. A new key goes to `settings.toml` unless `--file settings.toml` or `--file <name>.toml` selects `<agent_dir>/settings.d/<name>.toml` (names with `/` or `..` are refused). Nested row-field writes merge that field into the row and keep its other fields, creating the row only if the merged row passes validation. Table and list values take TOML first, then JSON objects/arrays (bare unquoted model ids still work), such as `task.presets.demo={"model":"...","agent":"reviewer","effort":"high"}`. All edits are validated in memory before any write, so a failed type check writes zero files and makes no backup; `--dry-run` prints the diff and writes nothing. `frank config schema --json <row-prefix>` (for example `task.presets.verify` or `modelRoles.explorer`) returns the row's current `value`, `fields` types, owning `file` and existing schema keys with `schema_version: 1`. It refuses inside a lane tool process, and it refuses a key that an active profile or the `--config` overlay sets, since the write would change nothing. It refuses, with the error the next load would give, a write after which `task.panels` or `task.cheapReviewers` still names a model the catalog does not have; a `catalog` row of the same call counts as in the catalog. A file that already does can be repaired with `config set`, which is the one command such a file does not stop. `config set` writes the file the key comes from, so when a trusted project file overrides a key whose global value is the bad one, repair it with `frank --no-approve config set KEY=VALUE`, which writes the global file; the refusal says so. It also refuses, on preview and write alike, a `defaultModel` that no catalog row (`models.toml` included) answers to, looked up as a chat looks it up: a bare id is `provider/id` under `defaultProvider`; a `defaultProvider` or `models` catalog row set in the same call counts. An `@role` alias is refused, since startup never resolves one for `defaultModel`. A provider with no key yet passes. It refuses an `activeProfile` or `printProfile` that names no profile that loads; make the profile first with `frank profile new`. An empty value, and the profile name `default`, always pass. A refused call writes nothing and exits 1. Three more keys take a seat or reviewer target:

- `task.panels.<seat>` takes a comma list of catalog model ids; each id must resolve in the catalog, and an unknown id is refused with the reason. A reviewer bound from the panel runs the panel model first and then the seat's own model rows, and moves to the next row only on quota or billing exhaustion. A model named on an item (`model`) stays alone. `frank lane show` shows the model that ran.
- `seat.<name>.thinking` takes one level for the seat's `roles/<name>/agent.md`, the `thinkingLevel` key. The level must be one the seat's first model row allows; a refused level names the allowed list. `frank role set --thinking` does not write this key; it writes the role's `thinkingLevelsByRole` row instead. A save keeps the comment on the `thinkingLevel` line, the spacing before the value, the file's line ends and its last newline, and changes no other line, except that comments on lines of a multi-line value it replaces are dropped with it. A wrapped `[...]` list is read whole to its closing `]` whatever column its entries start in, and a list with no closing `]` is refused, leaving the file as it was. A `thinkingLevelsByRole` entry for the seat shadows the file, and the command prints a note naming it.
- A seat's `roles/<name>/agent.md` may carry `compactionThresholdTokens` to give that seat's lanes their own compaction line. A seat whose `role.toml` names `extends` takes the base seat's value unless its own `agent.md` names one. `compaction.laneThresholdTokens` in settings is the line for every lane. A seat's `compactionThresholdTokens`, when set, replaces `compaction.laneThresholdTokens` for that seat; the catalog row's `compaction_threshold_tokens` and the context window minus `compaction.reserveTokens` still cap it, and `compaction.thresholdTokens` still caps every session. A seat with no value keeps the lane-wide line. Neither moves the root chat's line.
- `seat.<name>.chain` takes a comma list whose entries are catalog ids or `@role` rows of `modelRoles`. The first entry is the seat's main model and the rest are fallbacks, written as the `model` list of the agent.md. A save keeps the comment on the `model` key and each entry's comments (on its line and above it), which move with the entry; a removed entry takes its comments with it, and a wrapped `[...]` list is saved as a block list, where a comment on a line holding several entries goes with the last of them (on the `model:` line it stays with the key). After any seat write the command prints the `frank role show NAME` lines that the write changed, in the same `key=value source=file` form. An `@role` entry with no `modelRoles` row is refused, and the refusal names the configured role names. `frank role show` prints the rest of the chain as `fallback_chain` lines, one per entry after the first, each `@role` resolved to its `modelRoles` model id. `role.toml` `fallback_chain` entries are resolved the same way, printing `id (@role)` for a resolved alias and `@role (no modelRoles row)` for a missing one, and `--json` holds all `fallback_chain` rows under that key, as an array when there is more than one. After each seat write the command prints the file's path. `frank role use NAME` applies a `modelSets` set to `[modelRoles]` in one write per layer file, and `frank role use --list` or `--diff` shows the sets or the change without writing.

`frank model replace OLD NEW [--dry-run]` moves every setting and role file that names one model, `@alias` or provider to another, in every settings layer file. Use it in place of one `frank config set` for each key. The keys it moves, the keys it leaves alone and what running and waiting lanes do after the change are in [cli-subcommands.md](cli-subcommands.md#frank-model-replace-move-everything-from-one-model-to-another). A provider swap moves each model to the same model at the new provider: the same id after the last `/`, or the same `name`. Two rows with different ids match once `models.toml` gives them the same `name`.

When `frank provider off` switches off the interactive chat's provider, its next turn moves to the usable `defaultModel` with the conversation kept; a `/model` pick stays unless its provider is off. A chat on the default also follows a changed `defaultModel`, without a reload. A run already going does the same: its next request, a tool-loop request or a retry, goes to a usable model (the route's first step that is on, then the chain's first step that is on, then the model a run with no `--model` starts on) with the conversation kept, checked before each request, after a wait too. A call waiting to retry, out a 429 hold or an outage sends its next request on the model staged for it meanwhile, with its retries reset.

A route's model and account moves along its fallback chain are written to the session when they happen, not when the run ends, and each logs one `daemon.log` line: `frank: <owner>: model swap <from> -> <to>: <cause>` for a move (a return to the primary has a cause starting `restored:`), and `frank: <owner>: model kept <provider/id>: <cause>` for a refused move, with `<owner>` being `lane <lane>` or `chat <session id>` and `<from>` and `<to>` being `provider/id` plus `@account` when an account is drawn from. A held primary is logged once per episode. A manual `frank lane model` swap logs `frank: lane <lane>: model swap <from> -> <to>: manual swap`. Moves made while writing a summary have exceptions, listed in `docs/lanes.md`.

A running agent takes a changed role. When its provider answers out of credit (HTTP 402), an agent whose role has a fallback (`seat.<name>.chain`, the role's `model` list) and no other account of the same model that can take the call sends the next request to the next model of that list, at any provider, keeps its conversation, and after a move to another provider stays there. A fallback added or changed while the agent runs counts from its next request, without a restart, once the daemon has read the edit (a few seconds); the agent's current model does not change for that. An agent with no fallback stops with `provider out of credit: <provider>`, which `frank lane show` prints, and waits for that provider to answer again. An agent that was given one model (`--model`, a `model` on a `task` item, `frank lane model`, or an experiment preset that names a model) runs that model alone and takes no role change, and one carrying its own chain or placed on another machine keeps the list it has ([lanes.md](lanes.md)).

One-line `frank config set` examples, quoted so the shell passes each pair whole. A list is a TOML array, and its entries may be bare when the whole pair is quoted:

```
frank config set --dry-run 'tools.lazy=[]'
frank config set --dry-run 'tools.lazy=[read,find]'
frank config set 'tools.lazy=["read","find"]'
frank config set 'update.probes=["prompt","attach"]'
frank config set task.briefDefaults.delegable=sample
frank config set --file models.toml 'modelRoles.explorer=anthropic/claude-haiku-5-5'
frank config set 'task.presets.demo.effort=high'
```

A list or table value is parsed as TOML `v = <text>`. If that parse leaves any key besides `v` (for example `["a"]` followed by a newline and `w = 1`), the command refuses it and names the unexpected key, rather than silently dropping the extra key.

`--dry-run` prints the diff, which holds only the changed lines, and writes nothing, with no backup. A real write backs up each existing file the batch touches once per call to `<name>.bak-<unix seconds>` before it writes that file, and a file that did not exist yet gets no backup (`crates/frank-cli/src/commands/config.rs#set_pairs`, `crates/frank-config/src/model_row.rs#backup`).

`frank config set --why TEXT` records why the value changes. Each changed TOML row gets a comment line above it, `# why (<UTC date>): TEXT`, which replaces an earlier reason on that row; a later change of the value without `--why` removes it. A settings key's change also puts `TEXT` in its `why` field in the change log. A `seat.<name>` key gets the comment above its line in the seat's `agent.md` and no change-log row. A `[[models]]` row gets the comment above its table in `models.toml`. A YAML file gets no comment, so its reason goes to the change log only, and a YAML row that already holds the value records no reason; the output says which.

`frank config set --machine NAME` sets the pairs on the `[machines]` row NAME. A key that belongs to one machine is set on that peer in one ssh call, which runs `frank config set` there with the same pairs and the flags `--dry-run`, `--json`, `--why` and `--file`. A shared key is changed here and reaches the peer with `frank host update NAME`, unless a trusted project's settings file already sets the row: the change is then written to that file, which does not travel with `frank host update`. The shared keys are the ones `frank host update` carries: every key whose scope is `agent` (`frank config show --json` prints each key's `scope`), every `seat.` key, and the `models` and `catalog` rows. A shared key whose value holds a `!command`, `$VAR` or `${VAR}` expression is not sent, and the peer keeps its own value. The output says which keys are shared, and which of them went to the project file. With `--json`, the peer's changes are listed in `changed`, each with its `machine` name. A refusal on either machine leaves both as they were. If the peer was changed and a write here then fails, the error says so and lists the peer's changed keys.

`frank config changes` prints the settings change log, newest first: `--limit N` (20 by default), `--key KEY` for one key, and `--json` for every field of each row. A row with a reason ends with `  why: <text>`. Every settings write logs a row naming its maker, `frank config set` included. A typed `/model <id>` in a chat appends a `chat-model` row for that chat and changes no settings file, so the log holds rows that are not settings writes. See [Change log](settings.md#change-log).

`task.reviewers` is a CLI-only alias of `task.panels.reviewer`. It is not a stored setting, so the settings file holds only `task.panels.reviewer`. `frank config set 'task.reviewers=[]'` writes `[task.panels] reviewer = []`, an empty panel, which means one lane on the seat's own model (`crates/frank-settings/src/task.rs#task.panels`). `frank config set 'task.panels.reviewer=<id>[,<id>]'` takes a comma list and refuses an empty value.

The `modelRoles` rows that `frank config show` prints are the rows the role verbs write. `frank role set` and `frank role swap` write `[modelRoles]` in the layer file that owns the row, `frank role new` writes a row only with `--model`, `frank role clone` writes none, and `frank role rm` leaves `settings.toml` alone. `frank role set` and `frank model set` never write `agent.md`: a level they are given goes to the role's `thinkingLevelsByRole` row. `frank role set ROLE MODEL@LEVEL` and `frank role set ROLE MODEL --thinking LEVEL` write it, and so do `frank model set ROLE MODEL@LEVEL` and `frank config set modelRoles.<role>=<id>@<level>`, which store only the bare id in `modelRoles`. `frank config set thinkingLevelsByRole.<role>=<level>` writes the level alone; a value that is not a level name is refused. Each of the file writes backs its file up to `<name>.bak-<unix seconds>` first, and takes `--dry-run` (a diff, no write, no backup) and `--json` (one object with `ok`, `changed`, `backup` and `warnings`). Exit 0 means the change is made, exit 2 is bad input, and exit 3 is a failed validation, including a loader problem after the write, which restores the backup first.

`frank inbox` and `frank schedule` are lifted with it: both talk to a running daemon through `frank-rpc` and `frank-daemon-control`, and read no settings key of their own beyond `inbox.openCommand` (the program `frank inbox open` runs).

## `frank config models`

`frank config models add|edit|price|rm` write one `[[models]]` row of the agent directory's `models.toml`. `frank config models show <id>` prints the row the catalog merges, as TOML, or as one JSON object with `--json`. A row is named by `provider` and `id`; `--provider` picks one when two providers share the id.

- `add <id> --provider P` appends a row. The provider's `api` and `baseUrl` come from the catalog or a `frank provider add` descriptor (OpenAI-compatible) unless `--api` or `--base-url` sets them. When no default is usable, chat falls back to the first shipped provider whose credential resolves (`Setup::credentialed_model`): an account row, a set catalog credential env var, or an own-login row whose provider `Setup::kept_providers` kept on, and after all provider defaults the first enabled model row with a resolved account. Adding a row does not change `defaultModel`. `--name` defaults to the id. A reasoning row needs a `thinkingLevelMap` with `max`, and `--credential-command` is the argv, comma separated, whose stdout is the key. It is needed only when no account for the provider exists; an account made by `frank login` works without it.
- `edit <id> --set KEY=VALUE` sets one field; the value is a TOML scalar or inline table, and a `KEY` the catalog does not read is refused by the reload. A row the file lacks is added as an overlay on its shipped row, with only the fields given.
- `price <id> --input X --output Y --cache-read Z --cache-write W` sets `[models.cost]` fields per million tokens; the other cost fields stay.
- `rm <id>` removes the row from `models.toml`, and saves the removed row to `_backups/models/<provider>-<id>-<unix>.toml`. A shipped row the file does not hold cannot be removed, and `rm` exits 3 without writing when a `modelSets` set names the row.

On `anthropic-messages` rows, a request that sends cache markers on a row that sets `systemIdentity` and has four or more `maxCacheBreakpoints` (the default) puts the system text in two blocks: the text shared between chats and folders, then the rest. The second block starts at the first of the `root_context` section, the `handoff_note` section, the memory guidance (`# Memory Guidance`), the `task_context` section or the `cwd` section that follows the `project_context` section; in a prompt with no `project_context` section, at the first of them that follows a closing tag and a blank line; when neither finds one, at the last `cwd` section. Lanes get no `root_context`, `handoff_note` or memory guidance, so they keep `playbooks` and `project_context` in the shared block. A tag quoted inside `AGENTS.md` or rule text does not start the second block. The two blocks join into the same text. Both are marked, so a session in another folder reads the shared part from the cache. The identity block is left unmarked, and the last tool and the newest user messages are marked as they are without the split. A row without `systemIdentity`, a row with fewer breakpoints, `cacheRetention = "none"`, or a prompt with none of those sections sends one block, marked as before.

A reasoning row's `thinkingLevelMap` names the levels the row offers and the effort each one sends. A row with no map offers `off` to `high` (plus `xhigh` and `max` with `adaptiveThinking`), so a lane set higher is lowered with a warning. On `openai-responses` rows the value goes out as `reasoning.effort`, and an empty value (`off = ""`) offers the level and sends no `reasoning` field. The shipped ChatGPT rows carry a map, so `xhigh` and `max` reach the model; `gpt-5.5` has no `max` effort and sends `xhigh` for it. None of them has a `minimal` effort, so `minimal` sends `low`.

The optional row key `progressUpdates` (boolean, default unset: false) marks an `anthropic-messages` row whose model writes progress updates, so the `thinkingProgressUpdates` setting ([settings.md](settings.md)) asks it for them. A `models.toml` row of your own for such a model must set it.

Two optional row keys control prompt caching on `openai-completions` rows, and `supportsPromptCacheKey` also gates the `openai-responses` key below:

- `supportsPromptCacheKey` (boolean): `openai-completions` sends a `prompt_cache_key` derived from the model id, the assembled system prompt and the offered tool definitions (hosted tools included) only when this is `true`. Requests with the same inputs share a key across lanes, regardless of the user message; lanes of the same seat can get different keys if their assembled prompts or tools differ (for example worktree or lane context in the prompt). Unset or `false` omits the field. `openai-responses` requests on a `chatgpt` row send a `prompt_cache_key` derived from the session id (one conversation, one key on every turn and retry) whenever this is not `false` and the `cacheRetention` setting is not `none`; a row that sets it `false` omits the field, as does any other provider. ChatGPT uses the Responses `session-id` header for cache affinity. Frank supplies the same digest there only when sending the body key, preserving an explicitly configured header. Sharing a key does not guarantee a cache hit.
- `promptCacheRetention` (string, optional, default unset): sends the configured value as `prompt_cache_retention` on `openai-completions` requests, independently of `supportsPromptCacheKey` (for example `24h`). When unset, Frank omits the field and the provider applies its default. Set it only on an endpoint that supports the field and value.
- `sessionHeader` (string, optional, default unset): the name of an HTTP header that carries the conversation's session digest on every `openai-completions` and `openai-responses` request for the row (for example `x-session-id`). When set, Frank always sends the header: the conversation's digest (16 lowercase hex digits) when the request has one, and the fixed value `0000000000000000` for session-less calls (the advisor review and media requests). Unset sends no session header, the default.

Before anything is written, the candidate text is loaded and its `modelSets` are checked against it: a candidate that does not load, or a set that would name a missing row, exits 3 and leaves `models.toml` as it was. A write then backs `models.toml` up to `models.toml.bak-<unix seconds>` (with `-N` when that name is taken) and writes the new text. `--dry-run` prints a unified diff and writes nothing, with no backup. `--json` prints one object: `{"ok", "changed": [{file, key, old, new}], "backup", "warnings"}`. A write refuses a lane's live daemon unless `--dry-run` is given. Exit codes: 0 changed or shown, 2 bad input, 3 a row that does not validate or a file that does not load.

### A bad `[[models]]` row

A row with an unknown key, a missing or mistyped field, or no credential is skipped at a cold start (a daemon start or a `frank -p` turn), by `frank model list`, `frank model show`, `--list-models` and frank-print, and by the chat's model list. The other rows load. Where rows are listed or loaded at a start, stderr gets one line per skipped row, `warning: skipped <file>: models[<index>] (<provider>/<id>): <reason>`, and asking for that model by id fails with the same reason, as does `/model <id>`, even when another provider has a row with that id. A chat takes the skipped rows from the daemon that runs it, with its model list, so after `/attach <machine>` `/model <id>` goes by that machine's `models.toml`, not this one's. A daemon too old to send them counts as having skipped none. `frank config check` reports every skipped row, and an error that fails the whole load, and exits 1. A bad row that overlays a shipped row leaves that model out too, since the shipped row could have another address, key or price. A bad row with an `id` and no `provider` could overlay any shipped row with that id, so every shipped row with it is left out, and `<any provider>/<id>` gives the reason. A row that a valid row in the same file names by `provider` and `id` is kept, wherever the two stand in the file. `modelSets`, `task.panels` and `task.cheapReviewers` may name a skipped model without failing the settings load; a `defaultModel` that is skipped does not stop the daemon, and a lane spawned on the default fails with the row's reason.

The file is still refused as a whole by every check made before Frank writes it, and by a reload during a run, which keeps the rows it has. A TOML syntax error, a bad shipped row, a bad `relay.toml` row and a `[gateways]` error are always fatal.

A user `models.toml` may also add `[[providers]]` rows. A row whose `id` no shipped row has is appended to the catalog. A row whose `id` a shipped row has is skipped with a `warning:` line naming the id. A row may carry a `[providers.balance]` table, shaped as the shipped rows' tables are, and the balance poll reads it the same way. The default is no extra rows.

A provider's kind says how it bills: `account` (a plan with a usage limit), `paid` (charged per use) or `local` (no bill, no plan). `frank usage` and the Costs page count money and account use by it; a provider with no kind is `unknown` and in neither total. A kind comes from `kind` on a shipped `[[providers]]` row, or for a provider id with no shipped row from the top-level `[provider_kinds]` table of `assets/config/models.toml` (`id = "account" | "paid" | "local"`). Adding a catalog row just to give a kind would enable or disable that provider, so user-added ids get their kind from `[provider_kinds]`; a `kind` on a user row does not count. The shipped kinds and the split are in [usage.md](usage.md#paid-list-and-account-use).

A shipped provider row, not a user `[[providers]]` row, may name `credentialEnv`, the environment variable that holds its key (for example `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `OPENROUTER_API_KEY`, `XAI_API_KEY` or `GEMINI_API_KEY`). A model row of that provider with no `credentialCommand` and no `accounts` loads when that variable is set, and its key is read from it on each call. Only the shipped rows are read: a `credentialEnv` on a user `[[providers]]` row is ignored.

A model row's `accounts` labels must be defined in this machine's accounts file, and naming an unknown label is an error. For a row relayed from another machine (`relay.toml`), and for the local row behind it, a label this machine does not define is left out with one warning that names it, and the request runs on the accounts that remain. When none of the listed labels is defined, the relayed row is refused, and the local row behind it is left out with a warning instead. The check made before a lane is placed resolves the local row the same way.

When a model row's `accounts` lists a provider's accounts, Frank tries them in this order: the provider's stored logins (an `oauthFile` login such as one `/login anthropic` saved, and the row's own `credentialCommand` login), then the named key accounts. A login is sent as a subscription Bearer login with the row's headers. An account whose `credentialCommand` prints a key (`format = key`, the default) is a key: it is sent in `x-api-key` with no subscription headers, the same as a `storedKey` account. A provider's own key from `ANTHROPIC_API_KEY` or `--api-key` is also sent as an API key. A run's `--account <label>` pins that account and starts at it; print and json runs honour it; the interactive chat ignores it for now. A key account is used when no login works. To stop using a login, remove its row with `frank accounts rm <label>`.

## The second look at finished work (`hooks.resultCheck`)

On by default. When a job in your chat changed something and is finished, a second agent tries the result before Frank tells you it is done. A plain question starts none, and its reply streams live as before. Once the job starts a call that may write (`write`, `edit`, `ast_rewrite`, `bash`, `eval` or `task`), the reply text from then on is held; the reply and `Done` show together with the verdict. Tool activity and approval questions still show live. With `hooks.resultCheck` set to `false`, nothing is held.

- When it runs: in a root chat, print runs too, after a normal end. It runs when the job wrote or edited a file, ran a command that changed a file the command names or a file in the chat's folder, or started a helper that may write. It does not run while helpers still run, and not for a goal round that says it is not done.
- Who checks: the agent type named by `lanes.verifierSeat`. It works in its own copy of the project, in a fresh folder under the temp directory made for that check. Beside the copy is a `tmp` folder for the agent's temp files, and the whole folder is removed when the check ends. The copy leaves out the `.git`, `target`, `.local`, `.cache` and `.rustup` folders and the agent directory, and a folder with one of those names is left out only when it is a folder; a project's own `.frank` settings and rules are copied. Dependency folders (`node_modules`, `.venv`, `.cargo`, `vendor` and `site-packages`) are copied last, after the project's own files, and only while `hooks.resultCheckCopyMaxMb` has room; a dependency folder past that is left out, and the brief says how many entries were left out. A symbolic link is copied as a link and not followed. An entry that cannot be read is left out, and the brief says how many. A project whose own files total more than `hooks.resultCheckCopyMaxMb` (default `512`) gets no copy and the verdict is `Not checked: could not make a copy of the project: the project is larger than hooks.resultCheckCopyMaxMb (512 MB).` The real project is never touched; the brief names the copy and tells the agent not to change the real project. The agent runs with no approval questions only when the OS box can be applied here: macOS Seatbelt, Linux bubblewrap, or, where bubblewrap does not run, Linux Landlock. Its shell then writes only its copy and its `tmp` folder, which `TMPDIR`, `TMP` and `TEMP` point at (`/tmp` is read-only in that box), and it has no network. Under Landlock, no TCP or UDP socket may bind or connect, loopback included, so the agent cannot serve a page on localhost and fetch it: it reads the files and runs local scripts instead, and the brief says so. Bubblewrap and Seatbelt keep loopback. The Landlock box needs the Landlock ABI that denies TCP and UDP ports, ABI 10 or newer as the kernel reports it; on an older kernel without bubblewrap no box is offered. Where no box can be applied, the check asks you about each approval, as any run does; it never runs unboxed and unasked. It is given your own messages, Frank's last answer and the files, with the job's changed files named inside the copy. `hooks.resultCheckAskChars`, default `20000`, caps the characters of your earlier messages it is given; your newest message is always given whole.
- No browser: when the computer has no browser (`browser.sessionEnabled` off, or no Chrome or Chromium found at `browser.chromePath` or the known locations), the check says once `no browser on this computer: the second agent will read the files and run what it can`. Chrome or Chromium is what lets the second agent open a page in a browser; without it the second agent reads the files and runs what it can, and still says what it could not try, ending with one plain sentence telling you what to look at in a browser. The agent is then told not to call `browser_session`, to check another way (read the HTML, CSS and JavaScript, run scripts and tests with bash, and serve and curl when its box allows a local address; under Landlock it does not, so it reads the files instead), and to end its report with one plain sentence telling you what to look at in a browser. When a browser is there, the agent is told so and may use `browser_session`.
- What follows: the verdict is shown with the reply. `Checked: <report>` means the work stands. `Not done. <report>` sends the work back to be fixed, at most `hooks.resultCheckMax` times (default `2`; `0` sends none back); the reply of a round that is sent back is not shown. `Not checked: <reason>. Look at the result yourself before you rely on it.` is the verdict when the check gives no answer or did not run. A blank answer or a check that did not run is `Not checked`, never a pass.
- What it costs: one more agent run for each job that changed something, counted in the chat's tokens.
- Limits: a file changed by a program the command does not name, or outside the chat's folder, is not seen. Work that changes no file, such as a sent message or a web form, is not seen.
- Off: `frank config set hooks.resultCheck false`.

## The finish check (`hooks.finishCheck`)

Off by default. When `hooks.finishCheck` is `true`, a turn that ends normally (the model's last reply has no tool call and stops with `StopReason::Stop`) gets one custom message as its next step. The message is the shipped text `assets/texts/finish_check.md` (the seed copy under the agent directory's `texts/` wins when a user edits it). It asks the model to compare its work against the task's literal requirements (exact strings, file names, formats, commands, flags) and fix any miss before it finishes.

- `hooks.finishCheck`, default `false`: the on switch. Off, the stop hooks are unchanged and no request changes.
- `hooks.finishCheckMax`, default `1`: the most re-checks one prompt gets. The count is the finish-check messages in the prompt's cycle. `0` sends none.
- It runs at the stop point, after the file stop hooks and the playbook reminder, and before the todo reminder. An error, an abort, a refusal or a tool-use stop gets no check.
- It does not run while `session.badReplyNudge` is on: a reply with no call then gets the nudge and the loop continues, and the run ends at the cap before the stop point, so the check never runs.

## The verify check (`hooks.verifyCheck`)

Off by default. When `hooks.verifyCheck` is `true`, a turn's normal stop runs the verify check: if `edit` or `write` changed a code file in this prompt and no `bash` command matching `hooks.verifyCheckCommands` exited 0 after the last such edit, frank sends one custom `verify-check` message asking the model to run a check, and the run takes another step. The message is the shipped text `crates/frank-runtime/assets/prompts/verify_check.md`. It runs at the stop point before the finish check, so the two are judged in that order. When `lsp.turnEndNotes` and `lsp.turnEndWaitMs` are on, an interactive run's turn-end language-server check runs after both, as [tools.md](tools.md#errors-at-the-end-of-a-turn) describes.

- `hooks.verifyCheck`, default `false`: the on switch. Off, the stop hooks are unchanged and no request changes.
- `hooks.verifyCheckMax`, default `2`: the most verify-check messages one prompt gets. `0` sends none.
- `hooks.verifyCheckCommands`, a list of regular expressions: a `bash` command whose text matches one of them is a check command. The defaults match `cargo build`, `cargo check`, `cargo test`, `cargo clippy` and `cargo nextest`; `pytest`, `mypy`, `ruff`, `tsc`, `eslint`, `vitest` and `jest`; `go`, `npm`, `pnpm`, `yarn` and `bun` with `test`, `build`, `lint`, `check`, `vet` or `typecheck`; and `make` and `just` with `test`, `check`, `lint` or `build`. A project adds its own scripts in its settings. An invalid pattern prints a warning and mounts no verify check.
- `hooks.verifyCheckSkipExtensions`, default `md`, `mdx`, `txt` and `rst`: a file whose extension (without the dot) is listed is not a code file, so an edit to it does not arm the check. An `edit` call with no `path` (its patch form) counts as a code edit, and a `write` to a `scheme://` address other than `conflict://` does not. An edit or a check whose tool result is an error does not count.

Limits: a background job (a `bash` call with `async`) does not count as a passing check; an edit made by a shell command or through `eval` is not seen, so it neither arms the check nor resets it; a piped command reports the exit status of the pipe's last stage; and a lane that ends through `yield` has no normal stop, so the check never runs there.

## The system prompt's tools block (`prompt.toolsInventory`)

`prompt.toolsInventory`, default `compact`: how the `<tools>` block of the system prompt lists the tools. `compact` lists only the deferred device names, comma separated, because the request already names every tool it sends a schema for. `full` gives each selected tool a line with its purpose, with ` (device)` on device tools. Both keep the device paragraph, which says how a device is called, because a device can be mounted after the prompt is built. `omit` leaves the block out, and a template's `{{tools}}` value is empty. Each tool's name and description already reach the model in the request's tool schemas, so `compact` and `omit` remove a copy and no tool. A profile sets it under `[settings.prompt]`.

## Ended lane folders

A lane that has ended (completed, failed, cancelled or budget) and is not held, with no lane working in its folder, leaves no lane folder and no `SCRATCH_PREFIXES` dirs under `gate.scratchRoot` (`lane-<N>`, `v<N>`, `verify-<N>`, `verifier-<N>`, `kit-<N>`) at settle or within one 60 s retire tick. Before deleting a folder, the daemon saves the lane's own worktree leftovers to `frank/wip/<lane>` as usual and saves unsaved work in every git repository under the folder to `<agent_dir>/data/lanes-kept/<lane>.<n>.bundle`, verified with `git bundle verify` and logged one line per bundle; a save failure keeps the folder and logs its path and reason. Running or held lanes, a folder a running or held revived lane works in, a held restart casualty (for `max(lanes.casualtyKeepSecs, lanes.worktreeKeepHours)`), `lanes.keepLaneIds` and a dir a live process names or holds open keep their folder. `frank lane revive` checks out the lane's branch and reapplies the wip commit. Reports and briefs do not keep a folder; `lanes.worktreeKeepHours` only extends the restart-casualty hold.

## Lane yield nudge (`lanes.yieldNudgeRearms`)

A yield seat that stops without calling `yield` gets a nudge. `lanes.yieldNudgeRearms` (default `1`) sets how many more nudges follow the first, each sent only after the seat made new tool calls since the previous one. `0` is the one-shot behaviour from before this key. The lanes page documents the prompt and the failure, [lanes.md](lanes.md#when-a-yield-seat-is-nudged).

## The wait before a retry (`[retry]`)

The wait before a retried model call is the first of these that the failed response gives:

1. The `retry-after-ms` header, in milliseconds.
2. The `retry-after` header, as seconds or as a date.
3. The wait the error body names. Google's `retryDelay` value, else its `quotaResetDelay` value, anywhere in the JSON; else a duration after `try again in`, `retry in` or `retry after`, in any letter case. A duration is number and unit parts written together or separated by a space, such as `250ms`, `1.5s`, `1m30s`, `3h 20m` or `5 seconds`: `ms`, `s`/`sec`/`secs`/`second`/`seconds`, `m`/`min`/`mins`/`minute`/`minutes`, `h`/`hour`/`hours`. A number with no unit or with another unit, such as days, is ignored.
4. Exponential backoff: `retry.baseDelayMs` (default `2000`), doubled for each further attempt and spread by `retry.jitterPercent` (default `20`). A 429 does not count as an ordinary attempt but as a rate-limit park, capped separately by `retry.maxRetries`, and parks count with the other retries toward `retry.maxEpisodeRetries` (default `8`, `0` for no limit); a repeated 429 that names no wait takes the same exponential backoff at its park count, so the first waits the base delay, the second twice that, and so on.

`retry.maxAgentDelayMs` (default `60000`) caps the delay of a retry, and a wait from a header or the body is not spread. A retryable 429 that names a wait also cools the model on that account for that long, capped at `accounts.cooldownMaxMs` (default `1800000`), and every lane on it waits, so the next call can come later than `retry.maxAgentDelayMs`. A response with `x-should-retry: false` is not retried, and neither is one whose text matches one of the spent-quota wordings in `QUOTA_MARKERS` (`crates/frank-types/src/failure.rs`, for example `monthly usage limit reached`); a 402 is classified as quota too, and not retried, unless its body names a context overflow. Apart from those, a response is retried when it is classified as transport, timeout, rate-limited (429), server (500-599) or an empty reply; any other error status (such as 400 or 403) whose text names throttling or an outage is classified as rate-limited or server and retried.

A dropped connection (a transport failure) is retried on the same account: the retry takes no account move and holds nothing. A row with no account, such as a relayed row, is still held. After `accounts.fallbackAfter` (default `2`) transport failures in a row, or when the retries are spent, the call still moves to the next chain step. The model's step that was left is then held, not the account, for `accounts.transientCooldownMs` (default `60000`): the next calls start on the fallback, and the step is tried again when that time is over. The account's other models, and other sessions on them, are not affected. With `accounts.retryPrimaryEachRequest` on, only a `Retry-After` hold keeps the route off step 0, so dropped connections do not hold it then. Timeout, 5xx, 429, quota and refused-login failures are unchanged: they move to the next account of the step first.

With a later chain step that `fallbackOn` opens to a 429, the route does not sit out a named wait. After a 429 it moves to an account of the step that can take the call, and when none can and one is inside a named wait, to the next step, without sending another request to the step. Without a later step, or with `fallbackOn = "usage-limit"`, a call on a held account waits out a hold of at most `retry.maxAgentDelayMs` before it is sent; with a longer hold it is sent at once.

When a 429 or quota answer names a wait longer than `retry.maxAgentDelayMs` and no other account or chain step is left to try, the call ends at once, in a lane or a chat. The error is the provider's own, followed by the provider's name and the time its limit ends. The account stays held, so other lanes skip it. Another account of the step that is free again within `retry.maxAgentDelayMs` is waited for instead. A 429 that names no wait takes the backoff above.

A new session spreads lanes over a step's accounts by lane number. A resumed, revived or reloaded session starts on the account of its last successful turn, when that account is on the step and enabled, so the provider's prompt cache is read again. A pinned account wins, and limits still move the session as above. A relayed session forgets its account when the peer's own daemon restarts ([daemon.md](daemon.md#model-relay)).

## Images dropped after an HTTP 413

No setting and no model row states a request byte limit. A request with images that is refused with HTTP 413 is resent once, and the budget comes from the refused request: images are replaced by a text marker, oldest first, until the image bytes (base64, as sent) are at most half of what was refused. The newest image is kept, unless it is the only one. The resend can still be refused, for example when the newest image alone is over the provider's limit; the error then goes to context-overflow recovery and no removal is remembered.

## Root prompt

The root prompt is the system prompt of the root chat, the chat a user talks to. It is not a lane's prompt, and `roles/root/agent.md` is not part of it: that body loads only for `frank prompt --agent root` and for a lane spawned with `--role root`. `frank prompt dump` prints the root chat's sources, and `frank prompt --agent root` prints the seat's.

The root prompt's own two files live in the root seat folder: `roles/root/system.md` is its preamble and `roles/root/append.md` is its addendum (`prompt::ROOT_SYSTEM_FILE` and `prompt::ROOT_APPEND_FILE` in `crates/frank-runtime/src/prompt.rs`; the folder's name is the `rolesDir` setting, `roles` by default). Each is read from the project's `.frank/` copy first, then the agent directory's. Both are optional and fall back to the older top-level names, so a run without them reads exactly what it read before. Neither file is a role folder file (neither is in `ROLE_FILES`), so `frank prompt --agent root` never reads them.

Without a `SYSTEM.md` or `roles/root/system.md`, the root chat's preamble is `texts/preamble_root.md`. It asks the operator before building something new when an answer would change what gets built, says what it will make, and leaves it running with a link to it. Lanes use `texts/preamble.md`.

`system_prompt` (`crates/frank-runtime/src/runtime/prompt_build.rs`) builds the root prompt from these sources, in this order:

1. The preamble: `SYSTEM.md` when one exists, else `roles/root/system.md`, else the built-in `texts/preamble_root.md`. The loader still reads `SYSTEM_TEMPLATE.md` from the agent directory as a compatibility fallback for an agent dir that predates the root seat folder (`prompt_build.rs`, `template_path`; `override_file` in `crates/frank-runtime/src/runtime/setup.rs`).
2. The built-in texts, which the agent directory's `texts/` overrides (`PromptTexts::load` in `crates/frank-runtime/src/prompt.rs`).
   A role brief calls `{{text:NAME}}` to render `texts/NAME.md` in its place; the shared texts for review and verify are `texts/verify.md`, `texts/review_first_pass.md` and `texts/verifier_plain.md`.
3. The rules folder, read by `load_rules` (`crates/frank-runtime/src/runtime/setup_providers.rs`).
4. The addendum: `roles/root/append.md` when one exists; the loader falls back to `APPEND_SYSTEM.md` as a compatibility read (`prompt_build.rs`, `append_text`), then the profile's instructions and any `--append-system-prompt` value. A lane reads `APPEND_SYSTEM.md` alone and never `roles/root/append.md`, so the root's own addendum text stays out of a child's prompt.
5. Skills and playbooks (`crates/frank-runtime/src/prompt.rs`).
6. The context files, `AGENTS.md` among them (`setup.context_files()` in `setup.rs`), capped by `contextMaxBytes`. The root seat may set `context_sections` in its `role.toml` (the disk key `context_sections` in `crates/frank-loader/src/role.rs`) to narrow the agent-directory `AGENTS.md` to the listed `## ` sections in the root prompt; project context files are kept whole, no list leaves the whole file as before, a non-empty list that matches no `## ` heading keeps the whole file, preamble included, and an empty list narrows each agent-directory file to nothing (the lane path's existing semantics). Of the shipped roles only root and reviewer set `context_sections`; the others set none, so no section of an `AGENTS.md` they load is dropped. The narrowing resolves the root seat through `frank_loader::Seats::load` (`root_context_files` in `crates/frank-runtime/src/context_sections.rs`), sharing `keep_sections` with the lane path; a root seat the load skips falls back to the unfiltered files.
7. Memory, then the handoff note (`crates/frank-runtime/src/prompt.rs`).

### A settings write during a chat

When a settings file changes, a running chat rebuilds its tools and system prompt before its next request, so `tools.*` and `prompt.*` keys apply to it. The instruction files (`project_context`) stay as the chat read them, so writing a key does not bring in an edit of `AGENTS.md`. A new chat, `/new`, `/reload`, a compaction, a model or mode switch, and the root chat's refresh every 20 turns read them again. A `contextMaxBytes` that the block no longer matches rebuilds it from the files at once; `contextImportMaxDepth` waits for the next of those reads. The other blocks, the template, rules, addendum and memory among them, are built from their files as they read at the rebuild.

## Child prompt: the role reads first

A child's prompt is `build_prompt` (`crates/frank-runtime/src/runtime/prompt_build.rs`) built from the seat it runs: the seat's rules, its context files and its role text. The role text is the `§ Role` block from the seat's `agent.md` (or its `prompt_fragments`), then each autoloaded skill's body with its path (`child::role_text` in `crates/frank-runtime/src/runtime/child.rs`). `prompt::insert_role` (`crates/frank-runtime/src/prompt.rs`) puts it in as the `role` block, first. The `context` the spawning `task` call shares with its batch is not part of that block: it is the `§ Context` text of the `task_context` block, just before `cwd`, so lanes of one seat with different context send the same bytes up to the blocks that differ per lane.

The seat's own role is what the child does; every block after it is scaffold the whole harness shares, so the model reads them in this order:

1. `role`: the seat's body and its autoloaded skills.
2. `preamble`: the seat's template (`templates/<name>.md` when its `template:` names one, else the seat folder's `SYSTEM_TEMPLATE.md`, else `SUBAGENT_TEMPLATE.md`), or the built-in preamble text when the seat has no template. A seat with none keeps the shared opening line.
3. `tools`, `rules`, `delegation`, `reply_language`, `docs`, `generic_rules`, `role_rules`.
4. `addendum`: a user's `APPEND_SYSTEM.md`, the active profile's instructions and any `--append-system-prompt` value, in that order. A child's role is never appended here.
5. `skills`, `playbooks`, `project_context`, `task_context` (only when the `task` call gave a `context`), `cwd`.

The shipped `texts/delegation.md` is template-rendered, including the copy `frank init` writes into the agent directory while it matches the shipped record in `.shipped/texts/` (or the seed's text when no record exists). An edited copy that differs from that is appended literally and is not template-rendered: its `{{#if agent:NAME}}` blocks are rendered only in the shipped text. The memory section appears only when the `memory` tool is offered.

A context file inside the working directory is named relative to it in `project_context` (`AGENTS.md`, not the worktree's full path); a file outside it keeps its full path.

The `playbooks` block names the directories the loaded playbooks live in, one line per directory, not a per-playbook index and not the playbook bodies; a playbook's text is read with the `read` tool by its path in one of those directories, and the full playbook list is found by reading those directories (`playbooks_block` in `crates/frank-runtime/src/prompt.rs`). A playbook's skeleton is template-rendered with the flags `{{#if factory}}` (on when `factory.enabled` is on), `{{#if plain}}` (on when it is off) and `{{#if researchOnline}}` (on when `research.online` is on, the default), so the factory wording, the everyday wording and the online-research block of one playbook are each kept in their own block. `research.online` toggles the online-research instructions in the hillclimb and perf-issue playbooks; a `Research: on` or `Research: off` line in the brief overrides the setting for that one job, so with `research.online = false` and no `Research: on` line no online-research instructions render. Likewise the `{{#if priorArtOnline}}` flag (on when `research.priorArt` is on, the default) controls the bounded external prior-art bullet in the bug-fixer and feature-builder briefs: `research.priorArt = false` turns it off, and the brief's last `Prior art: on` or `Prior art: off` line overrides it for that job. Likewise the `docs` block carries an addressing line rather than a page index: a page is read with `docs://<path>`, and bare `docs://` names every page, so the full page list comes from `docs://` itself.

The role is emitted once, as one block. A template is rendered once below it, and the role is not repeated at the end of the prompt, so a seat's body and the shared requirements each read once. A seat whose `personaMode` is `replace` is unchanged by this order: its role text, with the `§ Context` text at its end, is the preamble, and the template, tools, rules, skills, context files, memory and playbook list are left out. The reply language, the cwd and the editing-depth block still follow it.

The order is what makes a child follow its seat before the shared scaffolding. `frank prompt --agent <seat>` prints these blocks in this order for a seat, and `frank prompt --brief <seat>` prints the assignment the same seat receives, in this order: the shared worker rules of `skills/playbooks/worker.md` come first, then the seat brief under `assets/roles/` (for example `bug-fixer`, `explorer` and `implementer`), which opens by naming the seat and then carries its orders, delegable lines and static body, and the per-helper goal comes last. The shared rules lead so sibling helpers of one seat share that prefix, and the seat's intro line stays first within the seat brief. No brief asks for a read, and a parent adds no order to read them.

The context bytes in `frank prompt --agent <seat>` and `frank prompt dump` use the same file selection as the worker and root chat respectively. A seat’s `context_sections` filters agent-directory instructions, not project files: a non-empty list that matches no `## ` heading keeps the whole file, preamble included, a list that matches at least one heading keeps only the listed sections and drops the preamble, and an empty list empties the file. The preview is not a token count for an entire turn.

## Rule files

A rule is one `*.md` file: the agent directory's `rules/` folder, a trusted project config
directory's, or `RULES.md` beside it. `frank prompt dump` names the rule files behind the prompt's
`generic_rules` and `role_rules` blocks.

The only rules Frank ships are the `principle-*` skills under `assets/profiles/base/skills/`: `frank init`
links each one into the agent directory's `rules/`. No other rule file is seeded, so a shipped seat's
`rules = [...]` names only `principle-*` rules; any other name warns `no rule named <name>` on a fresh
install. A rule of your own goes in your `rules/` folder.

The frontmatter keys:

| Key | Value | What it does |
|---|---|---|
| `name` | text | the name `rule://<name>` reads; the file stem when absent |
| `description` | text | the one line the prompt's advisory list shows for an always-apply or on-read rule |
| `alwaysApply` | `true`, `false` | `true` puts the rule in every run's prompt as an index line (see below); `RULES.md` is always `true` |
| `lanes` | `true` (the default), `false` | `false` keeps the rule out of every lane's prompt and rule matching; the root still gets it |
| `noToolCallBefore` | `true`, `false` | a text rule fires only while the turn has made no tool call |
| `condition` | list of regexes | the rule interrupts a reply whose streamed text matches one of them |
| `scope` | `text` (the default), `opening` | which text a `condition` watches |
| `toolRun` | table | the rule fires on a run of tool calls instead of on text |

`scope` is `text` or `opening` and nothing else: `text` watches every response's text, `opening`
only the text the run's first response opens with. A `tool` or `thinking` value, or a misspelt one,
is a loader error — `error: rule <path>: unknown scope "tool": scope is text or opening` — and the
rule does not load, because no matcher has a reach for it. A rule with neither `condition` nor
`toolRun` is prompt text only: its body reaches a model only when the index inlines it (below) or a
model reads `rule://<name>`.

When a `condition` matches, the reply is cut there: the text streamed so far is kept, a tool call whose
arguments had finished streaming is kept and runs, and a call still streaming is left out of the kept
reply and does not run (the model can make it again in its next answer, which follows the reminder). On
chat-completions endpoints a call finishes only when the stream does, so a call cut before that is left out.

A role's `role.toml` `always_rules` key (default `true`) decides whether an append-mode seat receives the always-apply rule pool; `false` leaves the seat only the rules its `rules = [...]` list names, and `rules = []` keeps its meaning.

The prompt renders the always-apply rules as an index, not as their bodies: a heading line
("Always-apply index; bodies: trigger or `rule://<name>`. Stubs below are inlined in full.")
followed by one index line per rule — its name and its
description cut to at most 120 characters. A rule whose body is inlined right below is listed as
`- <name>` with no description. So is a rule that is not always-apply and has a `condition` or
`toolRun`: its body arrives when the trigger matches. A description that is cut ends after its last complete
sentence (a period before a space and an uppercase letter, closing a word with no other period, so
`e.g.` does not count) when that keeps at least 40 characters, else at a word end with an ellipsis.
An index line carries no trigger suffix except `[on-read]` on a rule with no `condition`, no
`toolRun` and no inlined body, whose body arrives only via `rule://<name>`. The heading is printed
once: the `generic_rules` block carries it, and `role_rules` carries it only when there is no
`generic_rules` block.
Five stub rules are the exception and inline their full body verbatim under the index line: a rule
whose name contains `evidence-before-claims`, `fix-root-causes`, `prove-it-works`,
`foundational-thinking` or `subtract-before-you-add` (the `principle-*` rules). Every other
rule's body stays on disk and arrives on trigger/interrupt (a `condition` or `toolRun` fire) or
on a `rule://<name>` read. Non-always-apply rules in `role_rules` render the same way: an
index (name, cut description, `[on-read]` where it applies) with bodies arriving on
trigger/interrupt or via `rule://<name>`. `frank prompt dump` prints the `generic_rules` block as the index
renders it, and after the aggregate `tools` line it prints one line per tool schema
(`tool <name>: <bytes> bytes, <tokens> tokens`) plus a `tool overhead` line (wire bytes minus
the per-tool sum), so the per-tool lines sum exactly to the aggregate wire total. The settings
that shape these index lines are unchanged: `skillDescriptionChars` (see
[settings.md](settings.md#settings)) still caps skill descriptions in the skills index, and
`tools.lazy` (see [settings.md](settings.md#settings)) still decides which tools are sent as
`fr://` devices instead of schemas.

`toolRun` names the tools whose calls count (`tools`), the tool whose call resets the count
(`without`) and the number of calls in a row that fires the rule (`limit`). `tools` and a `limit` of
1 or more are required, `without` is one tool name or absent, and a `toolRun` may not also carry
`noToolCallBefore`; anything else is a loader error that names the file.

```yaml
toolRun:
  tools: [read, grep, find, bash, ls]
  without: task
  limit: 8
```

The loop counts the tool calls a run makes, in the order it makes them: a call to one of `tools`
adds one, a call to `without` sets the count back to zero, and a count that reaches `limit` fires
the rule. A fire appends one `rule-interrupt` message holding the rule's body, the next request
sends it as a user turn, and the model answers again; the count then starts from zero, so a long
run reminds the model each time it reaches the limit. A `condition` rule fires once per run
instead. A call counts under the name its tool is registered as, so an alias the model writes
(`glob` for `find`) counts for the tool it runs. The counting is `fire_tool_run` in
`crates/frank-agent/src/agent_loop.rs`, called where a batch's calls are dispatched; the matcher is
built by `stream_rules` in
`crates/frank-runtime/src/runtime/chat.rs` from the frontmatter `crates/frank-loader/src/rules.rs`
parses.

The reminder's wording is the built-in `crates/frank-runtime/assets/prompts/stream_rule_interrupt.md`. A
`texts/stream_rule_interrupt.md` in the agent folder replaces it, read when the run builds its surface. Its
placeholders are `{name}` (the rule's name), `{path}` (the rule's file), `{matched}` (the matched text,
filled when the rule fires) and `{content}` (the rule's body).

A `condition` rule that matches a streaming reply stops it there, and the model answers again. The
chat keeps the stopped reply. `frank -p`, `frank daemon send` and `frank lane show --report` write
it to stderr, before the answer, under `rule <name> stopped this reply:`; stdout holds the answer
alone. Each stopped reply is cut at 8192 bytes, with a line naming the bytes cut and the
`frank sessions show` command that reads it whole. A reply stopped before the last tool ran (a
`yield` excepted), or one the answer or a later reply holds word for word, is not written. Neither
an interrupt Frank adds nor a message queued while the reply is answered again drops it. `daemon
send` and `-p` show what was stopped during their own run; `lane show --report` starts a new list at
a message that follows an accepted `yield`. A run with `--no-session` keeps no file to read the rest
from.

## Actions

The `[actions]` table names read-only commands an advisor note's `DO NOW` lines may run, so the
next turn receives their output as `<fact>` entries inside the advisory. Keys and defaults:

| Key | Default | What it does |
|---|---|---|
| `enabled` | `true` | Whether the action list may run at all. |
| `advisor` | `false` | Whether a matched command in a DO NOW line attaches its output to the advisory. |
| `timeoutMs` | `5000` | How long one action may run before it is timed out. |
| `outputMaxBytes` | `4000` | The most output bytes one action may attach. |
| `maxPerNote` | `3` | The most actions one note may run. |
| `list` | empty | The named action entries, each with `argv` and `advisorMatch`. |

`actions.advisor` is **OFF by default**: prototypes P1 (`frank lane list` failed under the
read-only profile: daemon socket denied) and P3 (`git log` failed under the read-only profile on
`/dev/null`) failed, and the plan does not show that turning it on by default is safe.

Actions run as `argv` only, in the read-only sandbox with a cleared environment, the session `cwd`
and `timeoutMs`. A timeout or a failed command attaches an exit marker to the output and never
blocks a reply; the advisor's follow-up turn always runs. Where the read-only sandbox cannot run
(off macOS, or without `sandbox-exec`), the refusal is that action's output, with the exit
`spawn-error`, and the reply still goes on. `timeoutMs` must be at least 1: a load with `0` is refused. `advisorMatch` is a literal substring of
a DO NOW line.

This is an example to add to `settings.toml`, not a built-in action:

```toml
[actions.list.daemon-count]
argv = ["pgrep", "-fl", "frank-daemon"]
advisorMatch = "pgrep -fl frank-daemon"
```

## Protected paths (`protectedPaths`)

A `bash` recursive force delete (`rm` with both a recursive and a force flag) may run only inside the
`deleteRoots` of `assets/config/deny-defaults.toml`. The `{laneFolder}` root in that file also lets a
lane session delete inside its own folder, but not the folder itself or its session directory: the
folder is the daemon's own lane folder for the lane when the daemon has one (a revived lane keeps
its predecessor's folder, and a shared write lane in its parent's checkout has none), else the
parent of the session's `<folder>/wt` worktree when that parent is named for the lane, else
`<lanes.workspaceDir>/<lane id>` (an empty `workspaceDir` means `lanes/` under the agent directory).
A `for` loop over a glob inside a subfolder of that lane folder is allowed on the same terms. The `{lanesDir}` root in that file is the configured `lanes.workspaceDir` (`lanes` under the agent directory when it is empty). Inside it a delete may run only in a folder named `lane-<digits>` directly under it, or in what is inside one: any other folder in it and the lanes folder itself are refused. When the session is a lane, `{lanesDir}` adds nothing, so a lane deletes only inside its own folder and never another lane's. Outside
a scratch-write seat (or a result check's box), an existing lane folder is also a write root of the
lane's bash sandbox under `workspace-write` or `bubblewrap`, and of the `project` approval rules. A session outside a lane has no such root. Inside a
root or not, it is also refused when it names:

- the home directory, or a folder above it;
- a `protectedPaths` entry, a folder above one, or anything inside one.

The shipped entries are `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.kube`, `~/.azure`, `~/.docker`,
`~/.config/gcloud`, `~/.config/gh` and `~/Library/Keychains`. An entry is `~`, `~/<path>` or an
absolute path. In an entry, `~` covers both the `HOME` of the frank process (whatever the call's `env`
says) and the login user's home from the system account record (`getpwuid`), and so does the
home-directory rule, because the installed launcher runs frank with `HOME` set to a Frank-owned
folder. If the account lookup fails only `HOME` is covered; when both are the same folder nothing
changes. A `~` in a command's own target still expands from `HOME`, as the shell does. An entry
that is a symlink is protected both as the link and as the place it leads to. A `for` loop over a glob
is refused when the glob's directory is at or above the home directory, or is, holds or lies inside a
protected path, so a loop over `~/*` is refused too.

The refusal starts `blocked by deny policy: recursive force delete of <target>` and says it names the
home directory or a protected folder.

When the session directory is the home folder or a folder above it, it is not a project root. It gives no
permission to delete recursively anything directly in it or directly in the home folder, so
`rm -rf ~/Documents` is refused. Unchanged: deeper paths such as `rm -rf ~/proj/target`, sessions in
a project under home, temp directories and a plain `rm` of one file.

The file `safety.denyFile` names may add entries, and cannot remove a shipped one:

```toml
protectedPaths = ['~/.password-store', '/srv/backups']
```

The shipped entries keep the delete-only meaning above. The entries a user adds in the deny file also block every write: `edit`, `write`, `ast_rewrite`, `bash` and eval code are refused for them in every approval mode, and no approval can pass the refusal. A deny file may also add to the lists `publishes` and `usesNetwork` (see [tools.md](tools.md#when-frank-asks)). The built-in `loopbackHosts` list (`localhost`; loopback IP addresses always count) names the hosts a `curl` or `wget` may reach without asking, and the same list lets acting `browser_session` actions (`click`, `type`, `fill`, `press`, `evaluate`) run without asking on a page served from one of those hosts in `project` mode; a deny file may not set it. For example, a project's `.frank/deny.toml`:

```toml
protectedPaths = ['~/.password-store', '/srv/backups']
publishes = ['twine']
usesNetwork = ['rsync']
```

On macOS the OS enforces these paths in the sandbox, and `sudo` does not run in such a session. On Linux without bubblewrap only the reading of the command holds them.

A session that runs in a linked git worktree (a `task` helper's, for example) also takes the `protectedPaths` of its main checkout's deny file, at the same `safety.denyFile` path, as a union with its own deny file: the entries only add. So a helper in a worktree of the project refuses the folders the project's `.frank/deny.toml` protects, even when the worktree has no deny file of its own. Its other lists are read from its own file only.

A new install on Linux turns the box on when bubblewrap works there. `frank init` writes the global `settings.toml` only on a fresh install: when the agent directory has no `settings.toml` and the session archive file does not exist yet. If `bwrap` on `PATH` exits 0 running `true` with the isolation flags a bubblewrap command uses (within 5 seconds), it writes `sandbox.mode = "bubblewrap"`; otherwise it writes nothing and `sandbox.mode` stays `off`. It prints one line saying which. An existing `settings.toml` is never changed, and no sudo is asked for.

## Run flags for models and config

These flags change one run and write no settings file. Each one's default is the value it has when the flag is absent.

| Flag | Default | What it does |
|---|---|---|
| `--models PATTERNS` | none: `enabledModels` from settings | Comma list of model patterns that replaces `enabledModels` for this run. Blank entries are dropped. |
| `--list-models [PATTERN]` | off | Prints the catalog rows matching PATTERN and exits without calling a model. |
| `--offline` | off | Skips the MCP connect: no MCP server connects and none starts on a lane's first call. |
| `--safe` | off | Runs on the built-in settings and the slim profile; every settings file and profile folder is ignored. |
| `--last-good` | off; needs `--safe` | With `--safe`, runs the profile the last clean launch recorded in place of `slim`. |
| `--theme NAME` (alias `--use-theme`) | the `theme` setting | Draws the chat with this theme for this run. |
| `--profile NAME` | `printProfile` (`print`) for a text print run, else `activeProfile` from settings | Runs with this profile for this run. A text print run (`-p`, a bare message) with neither this flag nor `FRANK_PROFILE` takes `printProfile`; set `printProfile = ""` to make it follow `activeProfile`. A print run that continues or names an existing session (`-c`, `--session`, `--fork`, `--session-id`) keeps that session's profile. A profile's `tools.deny` adds to the layered deny list instead of replacing it. |
| `--config FILE` | none | Reads FILE as the top settings overlay for this run. |
| `--alias NAME` | none | Expands the flags the `[aliases]` table of the agent directory's `settings.toml` lists under NAME, in place. A single-value flag or switch the command line gives after the `--alias NAME` pair wins over the alias; a repeatable flag such as `--models` adds to the alias's values. |
| `--tui-mode MODE` | the `chat.tuiMode` setting | Screen the chat takes this run: `regular` or `fullscreen`. |
| `--max-time DURATION` | none: no limit | Stops the session after a positive duration in seconds, or with an `s`, `m` or `h` suffix. |
| `--supports CAPABILITY` | off | Prints the capability and exits 0 when this binary supports it (`binary-refresh`); otherwise exits 1. |

`--endpoint tcp://IP:PORT` is not in this table because it names no setting. `daemon ps` and `daemon attach` read it, reaching another daemon's `daemon.listen` listener; any other command refuses it by name. [rpc.md](rpc.md#reaching-another-daemon) has the details.

With `daemon.autoStart` on, a print run's `task` call and the `prompt` tool of `frank mcp serve` start a daemon when none answers. `frank-print` starts it by running the sibling `frank daemon ps`, which starts only the `daemon.dir` daemon, so a separate `daemon.lanesDir` daemon is not started by `frank-print`. With `daemon.autoStart` off the `prompt` tool runs in process when no daemon answers. After an operator `frank daemon stop`, `prompt` starts no daemon, runs in process and returns a normal reply. A `task` call in a print run still gets the stop refusal. A text print run itself stays in process.

# Frank docs

Frank runs AI coding agents with the computers, model accounts and keys you already have. It is written in Rust. Each agent runs one loop: it sends the conversation to a model, runs the tools the model asks for, and repeats. A *lane* is one agent run that the Frank daemon keeps track of. A *playbook* is the runbook an agent follows for one kind of job.

Start with these three pages:

1. [first-start.md](first-start.md): sign in to a model and get a first answer.
2. [cli-subcommands.md](cli-subcommands.md): a reference for sign-in, providers, models, `frank doctor`, and the daemon, host and lane commands. `frank --help` lists every command.
3. [configuration.md](configuration.md): where settings live and what each file does.

[how-frank-works.md](how-frank-works.md#what-exists) lists what the binary does today, with one command for each.

## Pages

| page | what it covers |
|---|---|
| [install.md](install.md) | Installing from a clone, what `tools/install.sh` puts where, the PATH line, and `frank uninstall`. |
| [how-frank-works.md](how-frank-works.md) | The agent loop, how a run starts, every mode and command, sessions, interfaces and the process model. |
| [first-start.md](first-start.md) | The first-start screen: who answers, how each provider signs in, and what Frank saves. |
| [tools.md](tools.md) | Each built-in tool, its arguments and its limits. |
| [sessions.md](sessions.md) | Saved sessions, resuming them, and handling a torn last line. |
| [configuration.md](configuration.md) | Config files and their layers, the system prompt, context files, and the shell and MCP settings. |
| [settings.md](settings.md) | Every setting in the layered TOML files: its name, default and when it takes effect. |
| [proxy.md](proxy.md) | `frank proxy`: a local OpenAI-style API, its setup and its limits. |
| [compaction.md](compaction.md) | How a long session shrinks to keep working. |
| [decision-models.md](decision-models.md) | The small models Frank uses for its own decisions, and each call site. |
| [cli-subcommands.md](cli-subcommands.md) | A reference for sign-in, providers, models, `frank doctor`, and the daemon, host and lane commands; `frank --help` lists every command. |
| [usage.md](usage.md) | Print mode (`frank -p`), the json, rpc and acp modes, the chat screen and its slash commands, and the usage report. |
| [lanes.md](lanes.md) | Lanes: an agent run the daemon keeps track of, how a parent starts one, its budget, and how it settles. |
| [machines.md](machines.md) | Running a lane on a second machine: ssh setup, `frank host add` and `status`, `[repos]` on the peer, starting a job there, and connection loss. |
| [rpc.md](rpc.md) | The json and rpc modes, the line protocol, the command table, and the ACP client (`frank acp-client`). |
| [update.md](update.md) | `frank update`: the installed binaries, the `[update]` settings, the install throttle and the install gate. |
| [privacy.md](privacy.md) | What Frank sends over the network and where, and what stays on your computer. |
| [hub](tools.md#hub) | The agent hub: inboxes, channels and the `hub` tool agents use to message each other. |
| [project-chat.md](project-chat.md) | One standing chat per project: setup, opening it in a terminal, the side panel or a new tab. |
| [panel.md](panel.md) | The read-only side panel: `frank --panel`, its page, its JSON document and its event stream. |
| [playbooks.md](playbooks.md) | Playbooks: what they are, their frontmatter, the `playbook:` line in a brief, and `frank factory on`. |
| [portal.md](portal.md) | The web portal: its sections, how you sign in, and how to use it from a phone. |
| [contributions.md](contributions.md) | Contribution projects in the portal: who acts next on each pull request and when Frank reads GitHub. |
| [measured.md](measured.md) | Measured numbers and the commands that produced them. |
| [tui.md](tui.md) | The terminal UI library: keys, keybindings, text measuring, autocomplete and the chat painters. |
| [extensions.md](extensions.md) | The extension design: the wire, bundled pieces, the TypeScript host, the Rust SDK and reload. |
| [eval](tools.md#eval) | The `python` and `js` eval tools: kernel scope, cancel, and the `eval.*` settings. |

The chat screen (bare `frank`) is described in [usage.md](usage.md). Its painters are in `frank-tui-chat::chat`, and the terminal library is in [tui.md](tui.md). To find the page for one command, tool, mode or chat command, read [What exists](how-frank-works.md#what-exists).

## What Frank does not do yet

- Line mode. [usage.md](usage.md) says it is not built.
- The native terminal surface (`chat.nativeSurface`) is partly built: the probe and the transcript parts exist, and mobile, images, panel data, approvals and the default switch do not. See [tui.md](tui.md).
- The inbox HUD and tab. The `frank inbox` commands and the daemon store exist.
- Channel mirroring of inbox items. The record type exists, and nothing writes it yet.
- Moving a live session or lane to another machine. A new lane can start on another machine with `--machine`, but a running one does not move. See [how-frank-works.md](how-frank-works.md) (remote lanes).

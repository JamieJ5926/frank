# Adapters for other agent harnesses

Another coding agent can drive Frank's lanes without swapping harness. A host table says where each
supported harness keeps its skills and its MCP and ACP configuration. `frank init --host` reads the
host table, and `frank mcp serve` offers the `lane-start`, `lane-wait` and `lane-report` tools.

## The host table

`assets/adapters/hosts.toml` holds one table per host, under `[hosts.<name>]`. Three top-level keys
apply to every host:

- `install`: the shipped skill folders that `frank init --host` copies, now `["drive-frank"]`.
- `configEnv`: the environment variable that names the XDG config directory, `XDG_CONFIG_HOME`.
- `configDefault`: the config directory when that variable is unset or empty, `{home}/.config`.

Each host row has these keys:

- `skills`: the user-level folder the host reads skill folders from.
- `project`: the folder for skills inside a project, relative to the project root. A host with no
  `project` has no project skills folder, and `frank init --host <name> --project` refuses it.
- `unverified`: `true` marks a skills path that was not read from the host's own documentation.
  `frank init --host` prints a note for it and still writes there. No row sets it today.
- `mcp` and `acp`: the MCP and ACP configuration. Nothing reads them yet.

Every path is a template. `{home}` is the user's home directory and `{config}` is the config
directory described by `configEnv` and `configDefault`. A path never names a machine: no leading `/`,
no `~`, no drive letter.

A `# unverified` comment on an `mcp` or `acp` line marks it the same way. Settle each one before an
installer writes it into a user's config.

The file is data. `frank init --host` reads the `install` list and each row's `skills` and `project`
paths; nothing reads `mcp` or `acp` yet.

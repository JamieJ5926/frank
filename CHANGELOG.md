# Changelog

Frank follows [semantic versioning](https://semver.org). The first public release is version 0.1.x, where x counts the changes landed before the build; `frank --version` prints the full number.

## First public release, version 0.1.x

First public release. Frank is installed from a clone of this repository. Where a release carries ready-made archives, [docs/install.md](docs/install.md#ready-made-downloads) says how to install one.

### Added

- `frank`: a terminal chat, and print mode with `frank -p "message"`.
- `frank-daemon`: one background program that runs the chats and agent sessions.
- Many agents at once: `frank factory on` adds agent roles and a shared task board in a git project ([docs/lanes.md](docs/lanes.md)), and agents can run on other computers you connect ([docs/machines.md](docs/machines.md)).
- `frank-panel`: a side panel page, and a web page (the portal) for projects, questions, chats, agents and settings.
- Playbooks: runbooks that tell an agent role how to work.
- Model access through a provider sign-in or a key you already have. A scripted model answers from a file you write, with no network, for a first run.
- `tools/install.sh`: builds the ten binaries with `cargo build --profile dist` and installs them into `~/.local/bin`.
- `frank uninstall`.
- Issue and pull request forms, a pull request template, and a build check on GitHub.

### Known limits

- The tree has no Rust test suite. Changes are proven by running the built program.
- The interactive chat and the agents that need a model account were not run in the public-copy trial, which had no terminal and no account (see [docs/release-notes.md](docs/release-notes.md)).

# Changelog

Frank follows [semantic versioning](https://semver.org). The first public release is version 0.1.x, where x is the landing count the public cut stamps (`tools/public-cut.sh`; 336 on the head this page was checked at).

## First public release, version 0.1.x

First public release. Frank is installed from a clone of this repository; ready-made downloads are not published yet (see [docs/install.md](docs/install.md)).

### Added

- `frank`: a terminal chat, and print mode with `frank -p "message"`.
- `frank-daemon`: one background program that runs the chats and agent sessions.
- `frank-panel`: a side panel page, and a web page (the portal) for projects, questions, chats, agents and settings.
- Playbooks: runbooks that tell an agent role how to work.
- Model access through a provider sign-in or a key you already have. A scripted model answers from a file you write, with no network, for a first run.
- `tools/install.sh`: builds the ten binaries with `cargo build --profile dist` and installs them into `~/.local/bin`.
- `frank uninstall`.
- Issue and pull request forms, a pull request template, and a build check on GitHub.

### Known limits

- The tree has no Rust test suite. Changes are proven by running the built program.
- The interactive chat and the agents that need a model account were not run in the public-copy trial, which had no terminal and no account (see [docs/release-notes.md](docs/release-notes.md)).

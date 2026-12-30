# Contributing

Thank you for looking at Frank. Questions and bug reports are welcome as issues. For a change larger than a small fix, open an issue first so the approach can be agreed before you write it.

## Build and run

From a clone, either install the built binaries:

```sh
tools/install.sh
```

or, with Rust 1.90 or newer already installed, build them in place and run the result from `target/dist/`:

```sh
cargo build --profile dist -p frank-cli -p frank-daemon-bin -p frank-panel-bin -p frank-chan -p frank-factory -p frank-ext
target/dist/frank --version
```

`tools/install.sh` puts the binaries in `~/.local/bin` (use `--prefix DIR` for another folder). Details are in [docs/install.md](docs/install.md).

`tools/install.sh` installs Rust inside the clone when it finds no `cargo`; a plain `cargo build` does not, and the `cargo` that Ubuntu 24.04 packages with apt is too old ([docs/install.md](docs/install.md#what-you-need)).

Both ways need `git`, `curl` and a C compiler (`build-essential` on Debian or Ubuntu). A stock Ubuntu 24.04 or Debian 12 install needs nothing more: the Linux keyring support is vendored (`dbus-secret-service-keyring-store` with its `vendored` feature in `Cargo.toml`), so no D-Bus development files are required.

## The proof rule

The tree has no Rust test suite: no crate has a `#[test]`, so a passing `cargo test` proves nothing about your change. Prove a change by running the built program on the command the change affects, and quote its output in the pull request.

The GitHub build check runs the same `cargo build --profile dist` line on a hosted Linux runner. A green check means the build succeeded there; it does not test behaviour.

## Pull requests

- Fork the repository on GitHub, commit on a branch of your fork and open the pull request against `main`.
- The maintainer applies an accepted change to a private tree and publishes it to `main` from there, so GitHub may show your pull request as closed rather than merged.
- One change per pull request, with one goal, so a reader can check it on its own.
- Use the pull request template. Say what you changed, the command you ran to see it work, and its output.
- Keep commits readable. Name the area in the first line, for example `docs: say how the scripted reply shape is read`.
- Never force-push a branch that someone else is reviewing.

## Repository rules

- Numbers, limits, paths, hosts and model ids come from configuration, not from the source code.
- If another part of the code already does the job, change that part instead of adding a second copy.
- No dead code. The workspace denies unused code and unused imports (`Cargo.toml` and `clippy.toml`).
- A change that adds or changes a command, tool, configuration key or file format updates its page under `docs/` in the same change.
- Code or assets copied from another project keep their notice in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). Add the notice in the same change that copies the code.

## Licence

Your contribution is released under the MIT licence in [LICENSE](LICENSE).

## Security and conduct

Report a security problem privately, as [SECURITY.md](SECURITY.md) explains. Do not open a public issue for it. Conduct rules are in [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

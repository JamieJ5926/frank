# Release notes: first public release, version 0.1.x

The first public release of Frank. The version is 0.1.<landing count>; `frank --version` prints it. The list of changes is in CHANGELOG.md.

## Get it

Clone the repository, then run the installer from the folder that holds the README:

```sh
tools/install.sh && ~/.local/bin/frank
```

You need `git`, `curl` and a C compiler. The first build is long: it compiles the six packages that hold the ten binaries. Rust is installed for you when no `cargo` is found. A release may also carry [ready-made downloads](install.md#ready-made-downloads) that skip the build.

## Try it without an account

Print mode with a scripted reply needs no network and no sign-in. The steps are in [README.md](../README.md#first-five-minutes), step 3.

## What was checked for this release

- The licence is MIT. Code and assets copied from other projects keep their notices in [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md).
- Each pull request on GitHub runs a build of the six packages on a hosted Linux runner (`.github/workflows/build-check.yml`). A green check means it builds there.
- A new-person run in an empty Ubuntu 24.04 container covered the install, the version line, print mode with no account, and the scripted reply. The interactive chat and agents that need a model account were not run.

## Known limits

- Ready-made archives, where a release has them, are for macOS on Apple silicon and Linux x86_64 with glibc 2.39 or newer. Elsewhere, build from the clone. The macOS programs are not signed with an Apple developer certificate.
- Chrome or Chromium is optional. Without it, the checking agent reads files and runs what it can.
- The tree has no Rust test suite. Prove a change by running the built program.

## Report a problem

Bugs, feature requests and questions go in issues. Security problems go through GitHub's private vulnerability reporting (see [SECURITY.md](../SECURITY.md)).

# Release notes: version 0.1.515

Frank 0.1.515, the first release after 0.1.407. The version is 0.1.<landing count>; `frank --version` prints it. Each line below is one change in the chat, the command line or the daemon. The list of every change is in CHANGELOG.md.

## New

- `/undo` puts back the files that the last turn's edits and writes changed. A second `/undo` brings them back. Shell commands are not covered.
- The terminal sends a notice when a question waits for you while the chat window is in the background. It is on by default (`chat.notice`).
- `frank accounts` shows how many hours each plan has left at the current pace.

## Fixed and faster

- Reopening a chat keeps its plan mode and fast mode.
- When a network cut or a failed retry ends a reply, the text already shown is kept and not shown twice.
- `--mode json` and `--mode rpc` runs exit nonzero when a provider error ends the reply.
- A message sent to a running agent is no longer lost when the daemon restarts before the agent's next request.
- If the configured compaction summary model fails, the chat's own model writes the summary.
- Space ticks a row on a multi-select question.
- The side panel keeps showing a running agent's messages after Frank restarts.
- `/clear` starts a new chat again, as `/new` does.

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

## Known limits

- Ready-made archives, where a release has them, are for macOS on Apple silicon and Linux x86_64 with glibc 2.39 or newer. Elsewhere, build from the clone. The macOS programs are not signed with an Apple developer certificate.
- Chrome or Chromium is optional. Without it, the checking agent reads files and runs what it can.
- The tree has no Rust test suite. Prove a change by running the built program.

## Report a problem

Bugs, feature requests and questions go in issues. Security problems go through GitHub's private vulnerability reporting (see [SECURITY.md](../SECURITY.md)).

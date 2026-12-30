---
name: verify-visual
description: "Capture the rendered head and the baseline at the same size and state, look at both PNGs and describe every difference. Use for a change to a rendered surface: crates/frank-tui, crates/frank-tui-chat, crates/frank-chat, crates/frank-sidebar, crates/frank-panel-tabs, crates/frank-panel, crates/frank-theme, crates/frank-chat-look."
covers: crates/frank-tui/, crates/frank-tui-chat/, crates/frank-chat/, crates/frank-sidebar/, crates/frank-panel-tabs/, crates/frank-panel/, crates/frank-theme/, crates/frank-chat-look/
kind: visual
check_covers: crates/frank-sidebar/, crates/frank-panel/, crates/frank-panel-tabs/, crates/frank-theme/, crates/frank-chat/src/tab_mode, crates/frank-chat/src/tab_mode.rs, crates/frank-chat/src/app/sidebar_feed, crates/frank-chat/src/app/sidebar_feed.rs, assets/themes/
check_command: python3 tools/screen-gate.py check --bin target/debug/frank
---

# verify-visual

Capture the head and the baseline at the same columns, rows and state, then compare the two PNGs. A difference the brief did not intend is FAIL.

## Side panel: the gate decides first

For a `check_covers:` path, in a project that has `tools/screen-gate.py`, the first step is `cd HEAD_CHECKOUT && python3 tools/screen-gate.py check --bin PATH`. HEAD_CHECKOUT is a checkout of the head; PATH is the absolute path of the head build your brief names; you cannot build. Run the check as its own `bash` call, with nothing after it and only `cd DIR &&` before it: after `; echo`, a pipe or a second line the landing rule does not count it. A line that runs only `check --help` or `check --changed-since HEAD` compares nothing and does not count. Run it without the `/usr/bin/time -l` wrapper, since a wrapped run does not count. To report its cost, make a wrapped run first and this plain run after it: only your last run of the check counts, so run no other form of it afterwards.

- Exit 0: the frames match the approved references.
- Exit 1: `VERDICT FAIL` with the printed diff quoted.
- Exit 2: `VERDICT BLOCKED`, the capture could not run.

If the head changes files under `tests/screens/`, whatever the exit, compare the old and new reference and judge whether the brief asked for that difference. Picture reading covers what the gate cannot judge: whether an intended change is good, and surfaces it does not cover.

## Capture both sides

The head is the build or checkout the brief names. The baseline is the `origin/main` build or the installed binary, whichever the brief names. Run both from the same starting state and at the same columns, rows and state.

- Terminal surface: run `bash <capture-script> still --cmd '<command>' --cols N --rows M --out DIR` (`<capture-script>` is the terminal capture helper the brief names, by the path the brief gives) once for the head and once for the baseline, each with its own `DIR`.
- The side panel: the global flag goes before the subcommand, so run `frank --config <overlay> panel` (`frank panel --config` is refused). Press `1` for the Agents tab. Start that in a tmux session on its own socket, then capture the pane with `bash <capture-script> still --tmux SESSION --tmux-socket SOCK --out DIR`, which keeps the colours.
- A window: get its window id and run `screencapture -l <window id> <out.png>`.
- A web surface: use `browser_session` with its `screenshot` action and keep the image path it returns.

`<capture-script> still` writes `still.png` in its `--out DIR`, so give each side its own directory (for example `DIR/head/still.png` and `DIR/baseline/still.png`) and keep the directories after cleanup so the evidence outlives the run.

For a surface behind a design setting, capture the same conversation with the setting at its default value and at the new value, at one narrow and one wide width, as well as head against baseline.

## Compare

Open both PNGs with `read` (the model must take image input) and describe the difference from the pixels: the region, the old and new text, colour or layout, and whether the change is the one the brief asks for.

## Report

Print the two image paths, quote the comparison, and end with one `VERDICT` line: `VERDICT PASS` when every difference is intended (or there is none), `VERDICT FAIL <the unintended difference>` when a difference was not intended, or `VERDICT BLOCKED <the missing input>` when a capture could not run. A visual change with no rendered capture is `VERDICT BLOCKED`, never `VERDICT PASS`. A side-panel report also names the head image path, since the land check refuses a PASS that names no image.

For a surface behind a design setting, give the operator both images (default and new, at both widths). The new value is not made the live setting until the operator says yes; a `VERDICT PASS` judges the head, it is not that yes.

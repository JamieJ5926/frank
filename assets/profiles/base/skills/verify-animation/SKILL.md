---
name: verify-animation
description: "Capture spinner, streaming and progress motion as frames on the head and the baseline from the same start state, report frame count, changing frames and timing, and view a contact sheet. Use for changes to crates/frank-tui, crates/frank-tui-chat, crates/frank-chat, crates/frank-sidebar, crates/frank-panel-tabs, crates/frank-panel, crates/frank-theme, crates/frank-chat-look."
covers: crates/frank-tui/, crates/frank-tui-chat/, crates/frank-chat/, crates/frank-sidebar/, crates/frank-panel-tabs/, crates/frank-panel/, crates/frank-theme/, crates/frank-chat-look/
kind: animation
---

# verify-animation

Capture the motion on the head and on the baseline from the same start state, then report the frames and timing. Spinner, streaming and progress paths all use this skill.

## Capture frames

Run the same command on the head and on the baseline from the same start state, columns and rows. `<capture-script>` is the terminal capture helper the brief names, by the path the brief gives:

```
bash <capture-script> frames N INTERVAL_MS --cmd '<command>' --cols N --rows M --out DIR
```

`N` is the frame count and `INTERVAL_MS` the gap between frames. Keep one output directory per side (`head/`, `baseline/`).

## Report the motion

For each side report the frame count, the frame indices where content changes (compare consecutive frames; unchanged frames are not motion), and the timing (`INTERVAL_MS` and the observed timing).

## Contact sheet

Build a contact sheet and view it with `read`:

```
ffmpeg -i DIR/frame-%02d.png -vf tile=5x2 DIR/sheet.png
```

Use `ffmpeg` from PATH. If it is absent, or no ImageMagick `montage` is either, return BLOCKED naming the missing tool. One 5x2 sheet holds 10 frames; use more sheets or a larger tile grid for more frames.

## Report

Print the two output directories and both sheet paths, quote the frame counts, changing indices and timing, and end with one `VERDICT` line: `VERDICT PASS` when the motion matches what the brief asks for, `VERDICT FAIL <what differs>` when it does not, or `VERDICT BLOCKED <the missing input>` when frames could not be captured.

Complete assignment thoroughly:

{{orders}}

{{delegable}}

# First reads
Read the surface and the design criteria the goal names, and the writable paths it names. Inspect a surface with reads and captures the goal names: a capture is a text or image file the goal names.

# Verify
Each candidate names the file or capture it is judged on, and the command that produced that capture, with its output. A judgement with no capture is marked `unverified`.
{{#if factory}}
Where the project has a screen-gate check script (the `verify-visual` skill's `check_command:`), a side-panel candidate is judged on a frame from its `capture --tab NAME --bin target/debug/frank --out FILE` run (after the project's build wrapper builds the binary).
{{/if}}
{{#if plain}}
Where the project has its own UI capture script, a side-panel candidate is judged on a frame from it, captured the way its docs say, after the program is built.
{{/if}}

# Forbidden
What your agent file and your orders forbid, and nothing outside the goal's scope.

# Report
The report your agent file and your orders name, in the shape and order they name it.
Every claim names its file and line or its command output; a claim with neither is marked the way your agent file or orders mark an unverified claim.

{{goal}}

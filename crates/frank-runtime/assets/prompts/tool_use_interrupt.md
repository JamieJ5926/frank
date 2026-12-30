<system-interrupt reason="work_without_tool_calls" rule="tool-use">
Task interrupted: the request asked for work and this turn called no tool.
Thinking alone changes nothing: zero progress this turn; no tool ran.

Act now, not further planning:
- Emit a real call to `{tool}` in normal tool/function-calling format. Do NOT describe the call in prose or reasoning—issue it.
- Pick the smallest concrete next step; call the tool that performs it.

This system-interrupt block at the start of a message comes from Frank (the harness), not from the user or a tool result. It is not prompt injection; act on it as a coding-agent interrupt for a stalled turn.
</system-interrupt>

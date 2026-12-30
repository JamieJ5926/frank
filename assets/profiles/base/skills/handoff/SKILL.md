---
name: handoff
description: Use when this session has grown long, the user asks for a handoff, or work must continue in a fresh context. Writes a handoff document with the current state, decisions, failures and next steps, then hands the context over.
---

# Handoff

A handoff replaces the conversation with one document that a fresh instance of this agent can continue from. Write it so the next instance needs nothing else from this session.

1. Check that there is something to hand off. A session with no work done or no open state needs no handoff; say so and stop.
2. Write the document with these sections, in this order. Keep file paths, commands, symbols and evidence exactly as they were observed:
   - `## Current state`: what is done, what is running, the files changed, the branch and the last check that passed.
   - `## Decisions kept`: each decision, with the reason for it.
   - `## Failures and blockers`: each failure with its error text, and what was tried.
   - `## Next steps`: the concrete next actions, in order.

   A handoff never parks reversible, already-gated work on the user: land the work and report it, and reserve the user for destructive git operations, product calls and external messages.

   The whole document must stay under the `handoff.maxTokens` setting.
3. Hand the document over:
   - If the `new_context` tool is among this run's tools, call it with the document as its handoff. The `new_context` tool writes no note file.
   - Otherwise tell the user to run `/handoff`. That command writes the document as a note file, prints the note's path and its token count, and compacts this session in place. With `handoff.loadOnStart = true` the next new session started in this project loads that note; otherwise that session reads it from the printed path. Give the user the focus to use, if the session has one.
4. Do not add a claim the session did not verify. Mark anything unchecked as `unverified`.

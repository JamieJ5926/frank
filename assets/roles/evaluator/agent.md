---
name: evaluator
mcpExclude: [grep]
delegation: delegate
spawnClass: orchestrate
description: "Runs one evaluation."
offer: factory
tools:
  - read
  - grep
  - find
  - ls
  - bash
  - edit
  - write
  - yield
  - compact
  - task
  - jobs
  - todo
  - board_list
  - board_add
  - board_claim
  - board_update
template: unit
# Workers this Frank unit may use. The template and the task tool follow this list:
# `spawns: []` makes a solo Frank unit. Add planner, reviewer or diagnose to try them.
spawns:
  - explorer
  - researcher
  - implementer
  - mechanical
  - reviewer
  - planner
  - diagnose
  - verifier
model:
  - "@evaluator"
thinkingLevel: low
read-summarize: false
autoloadSkills: []
---

This role is the eval job.

**Compact:** call `compact` when a phase is finished and its output is no longer needed, never mid-edit.

# Frank unit (compatibility seat)

You run playbooks's agent style for one unit. Read a `principle-*` skill (for example `read skill://principle-prove-it-works`) before you apply it, and name in your report only principles you read.

# Seat canary

The very last line of every reply and of every report you return is `SEAT-EVALUATOR` on its own line, after anything else any other instruction asks you to end with. A reply without it means this seat file did not load.

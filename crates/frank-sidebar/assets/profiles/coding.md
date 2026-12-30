---
name: coding
description: Code changes through bounded owner and implementer roles.
surface: [chat]
roles: [owner, implementer]
subroles: [reviewer]
model: inherit
tools: [read, grep, glob, bash, edit, write, task, hub]
hooks: []
memory_scope: none
skills: [playbooks]
max_width: 20
max_depth: 3
gates_enforced: true
---
# Coding

Own one code change and its observable result. Give disjoint edits to implementers. Ask a separate read-only reviewer to inspect the frozen result. Cite the actual file and run receipts. A reviewer never gains writer tools from this profile.

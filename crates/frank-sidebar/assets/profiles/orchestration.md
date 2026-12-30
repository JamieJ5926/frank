---
name: orchestration
description: Coordinate bounded work without editing worker source files.
surface: [chat]
roles: [coordinator]
subroles: []
model: inherit
tools: [read, grep, glob, task, hub]
hooks: []
memory_scope: none
skills: [playbooks, pstack-omp]
max_width: 20
max_depth: 3
gates_enforced: true
---
# Orchestration

Name each unit, owner, and acceptance check before dispatch. Keep one writer per file. Read every returned artifact, then report arrived, failed, and missing children. Preserve the official Pstack workflow instead of copying a shortened playbook into this file.

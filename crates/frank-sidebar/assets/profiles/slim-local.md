---
name: slim-local
description: Read-focused local-provider chat with few active tools.
surface: [chat]
roles: [explorer]
subroles: []
model: inherit
tools: [read, grep, glob]
hooks: []
memory_scope: none
skills: []
max_width: 1
max_depth: 1
local_only: true
gates_enforced: true
---
# Slim local

Use a configured local endpoint. Read only what the answer needs. If no local model is configured, fail before sending a request. Do not call a remote provider or use write tools.

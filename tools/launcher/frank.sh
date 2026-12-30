#!/bin/sh
# frank launcher: written and rewritten by tools/install.sh, never edited by hand.
# The install fills three placeholders: @BIN@ (the installed binary), @HOME@ (the one Frank home, ~/.frank/home) and
# @AGENT_DIR@ (the live agent directory). The install fills each, quotes included, as one single-quoted shell literal.
#
# A caller that already sets FRANK_CODING_AGENT_DIR keeps it, empty or not: the launcher then passes the caller's own
# environment through untouched, so a lane, a verifier or a probe can point one command at a scratch agent directory,
# and an empty value reaches the binary's own refusal instead of being replaced. A lane's tool process (FRANK_LANE_DAEMON_SOCKET
# set) is the other pass-through: its shell carries no FRANK_CODING_AGENT_DIR, the binary finds the agent dir from that
# socket, and the lane keeps its own GIT_CONFIG_GLOBAL instead of the shared one. FRANK_DAEMON_SOCKET (the running
# daemon's socket, which every local bash shell and eval kernel gets, an earlier issue) is the third pass-through: the binary
# finds the agent dir from that socket too. Without that rule a scratch run
# silently used the live one (2026-12-10, lane-example: a verifier's scratch `frank sessions archive` wrote the live
# sessions.sqlite, 56 lane rows and 936 messages) because the installed launcher replaced the variable before the
# binary ran.
B_FRANK=@BIN@
B="${FRANK_V3_BIN:-$B_FRANK}"
if [ -n "${FRANK_CODING_AGENT_DIR+x}" ] || [ -n "${FRANK_LANE_DAEMON_SOCKET:-}" ] || [ -n "${FRANK_DAEMON_SOCKET:-}" ]; then
  exec "$B" "$@"
fi
exec env HOME=@HOME@ FRANK_CODING_AGENT_DIR=@AGENT_DIR@ GIT_CONFIG_GLOBAL=@HOME@/.gitconfig GH_TOKEN="$(gh auth token 2>/dev/null)" "$B" "$@"

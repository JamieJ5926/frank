# assets/
Model-facing text read at runtime (prompts, guard and tool text). Nothing here is compiled into the binary.
Lookup order: <cwd>/.frank, then the agent dir, then the defaults root (FRANK_DEFAULTS_DIR if set, else ~/.frank/agent/defaults).
Install (frank-install.sh in ~/.omp/scripts) copies this tree to ~/.frank/agent/defaults.

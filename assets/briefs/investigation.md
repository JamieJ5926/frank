playbook: {{playbook}}

# Goal
{{goal}}

# Lane
This lane is read-only: read files and run read-only commands, and change nothing. The deliverable is a cited answer, every claim naming the file, line or command output it came from.

# Target
Read anywhere in the tree.
{{target}}

# Change
Say what the answer has to settle, and which code or docs it comes from.
{{change}}

# Acceptance
{{acceptance}}

# Steps
Read the playbook at `playbooks/<file>.md` (`<file>` is the `playbook:` line) where you need its detail, and copy its steps into your todo list. Follow the playbook where it differs from the list below. Every `# Acceptance` line is a claim of the answer, and its line names the command or file a reader can check that claim against.

1. Route the question through the subsystem it asks about, and read the code rather than the docs about it.
2. Say which files and lines carry the behaviour, with `path:line` for each.
3. Answer in the shape the question needs: overview, how it works, where it lives, and the gotchas.
4. Mark anything you did not check as `unverified`, and name what would settle it.

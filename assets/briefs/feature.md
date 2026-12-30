playbook: {{playbook}}

# Goal
{{goal}}

# Target
The fault is here, as far as the person who wrote this brief knows. {{target}}

A wrong Target is not a reason to stop. If you prove the fault lives somewhere
else, fix it there and open your report with the path you actually changed and
the evidence that put it there. Do not edit outside this list
when the fault really is here.

# Change
Name the data shape the feature is built from and where it lives, then the change in order. Say which callers move with it, and delete what it replaces in the same change.
{{change}}

# Acceptance
{{acceptance}}

# Steps
Read the playbook at `playbooks/<file>.md` (`<file>` is the `playbook:` line) where you need its detail, and copy its steps into your todo list. Follow the playbook where it differs from the list below. Every `# Acceptance` line is a command you run on the built binary or the real config with its output quoted, and a clean compile is not proof.

1. Read the subsystem the change lands in before you design anything, and name the data shape and its organizing structure.
2. Write the throughput checkpoint: blocking first steps, independent workstreams, shared mutable state, smallest safe decomposition.
3. Build the smallest unit that ends in a check, and verify it on the built binary before the next.
4. Migrate every caller and delete the old API in the same change; no shims.
5. Commit in ordered units if your `# Lane` section tells you to.

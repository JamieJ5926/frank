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
Open with the baseline: the command you measured and the number it printed, on the unchanged tree. Then say what the number is limited by, and what you change.
{{change}}

# Acceptance
{{acceptance}}

# Steps
Read the playbook at `playbooks/<file>.md` (`<file>` is the `playbook:` line) where you need its detail, and copy its steps into your todo list. Follow the playbook where it differs from the list below. Every `# Acceptance` line is the measurement command you run on the built binary with its output quoted, before and after; a passing test is not a number.

1. Measure the baseline first, on the unchanged tree, and quote the number with the command that printed it.
2. Say what limits that number, and rule out that the measurement is of something else.
3. Change one thing at a time, and re-measure the same way after each change.
4. Keep the change that moved the number, drop the one that did not, and quote both runs.

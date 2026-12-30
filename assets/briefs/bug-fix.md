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
Open with the failing picture: the command you ran and the output that shows the defect. Then say what changes, and why that is where the system first went wrong.
{{change}}

# Acceptance
{{acceptance}}

# Steps
Read the playbook at `playbooks/{{playbook}}` where you need its detail, and copy its steps into your todo list. Follow the playbook where it differs from the list below. Every `# Acceptance` line is a command you run with its output quoted: the original repro failing before your fix and passing after it is the check that counts, and a unit test shows branch behavior, not that the bug is gone.

1. Reproduce it yourself on the matching surface, and quote the output.
2. Binary-search the cause: form the candidate hypotheses, then rule them out until one survives.
3. Plan the fix, and fix it where the system first went wrong rather than where the symptom showed.
4. Verify on the same surface. The original repro now passes; "inconclusive" is not a pass.
5. If your `# Lane` section tells you to commit, commit the failing repro before the fix, so git history shows the defect and its repair.

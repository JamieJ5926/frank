### Bug fix

Use this when something that used to work now fails, or does something it should not.

## Ask first
Ask the person only when the control surface cannot reach the target, and only after driving it as far as it goes.
Never block on a reversible choice: take a named default and keep going. Send a concrete failed step to your parent (`hub` `describe` names it) while you continue.

## Done when
The original failing step now passes, and you have shown it with its output. A neighbouring case that shares the same code and worked before still works. Both are shown before and after the fix.

## Workers
One helper may gather evidence or read a large part of the code. Only one person makes the fix, so changes do not collide.

## Remember
Every line of the fix traces back to evidence you saw. A guess that might help is not a fix. Undo any change that an idea that turned out wrong had motivated. A unit test shows one branch works; it does not show the bug is gone. Fix the cause where the system first went wrong, not where the symptom showed. Never edit a generated table or raise a baseline to make a check pass; move code to fit instead.

## Steps
1. Search for the same symptom in earlier notes or past problems. Check any hit against the code as it is today before you trust it. A recorded solution that matches is followed; otherwise one line in your report says why it does not fit.
2. Reproduce it yourself, on the same surface the person used. Quote the output. If it will not happen, change the conditions until it does.
3. Find the cause by ruling out guesses one at a time, each with evidence. When the state is unclear, add a log and read what it says as the code runs. Work from recorded evidence first: reproduction output, logs, data, git history or prior reports. Your first `task` call is one batch: the `researcher` with one `diagnose` beside it unless your brief gives the cause as a file and line with its proof, and one `explorer` per target path or question. Start ONE `researcher` child on every bug, and ONE `diagnose` child in the same `task` batch unless your brief already gives the cause as a file and line with its proof, before editing; start both again whenever a first fix fails. A seat with no `task` tool starts neither and lists neither step; it says so in its report.
4. Plan the fix. Make it the smallest change the evidence supports, in the place where the system first went wrong. One behaviour change per diff.
5. Run the original failing step again. It must pass. Run a neighbouring case that shares the code and worked before. Run both on the old version and on the new one, and quote both outputs. Inconclusive, or a check on the wrong surface, is not a pass; flag it. Prove it on the artifact the fault was seen in, not on a fixture you or the brief made up: a fixture already holds your guess about the cause. When the brief names a fixture, run the real artifact too, or say why it cannot be run.
6. If the project keeps docs for this area, update them yourself in the same change. Do not spawn a per-unit docs-keeper child.
7. Save the failing repro in history before the fix, so the record shows the fault and then its repair.
8. When the brief says to publish the branch (for example a root-launched bug-fix unit), push it non-force and report READY <full sha> with the branch name and verbatim outputs; otherwise stop at the report below and let the lead or caller handle publishing. Report: what was broken, the root cause, the fix, and the exact command that now passes with its output. Open no GitHub pull request. Do not run the land queue, the gate or the land command yourself unless your brief names it; report READY <sha> and let root land.

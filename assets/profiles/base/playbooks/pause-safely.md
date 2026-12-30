### Pause safely

**You own a clean stop. Leave a checkpoint a cold-start agent can resume from.** This is explicit only. On "keep going", "going to bed, keep going", or "don't stop", do not pause.

## Ask first
Nothing. A pause asks no question. Only the person's own word starts it.

## Done when
Your work is saved, and a short note is written that a fresh reader can resume from without asking you anything.

## Workers
None. Stop any helper you started, and let its current step finish.

## Remember
A pause is not a finish. Take no outside action to pause: no sending, no publishing, no push that was not already there. Say plainly what is saved and what is still only in your head.

## Steps
1. Stop at a safe point. Finish the current small step or back out of it. Start nothing new, and stop any helper you started.
2. Take no irreversible action to pause.
3. Save the work. Commit unsaved edits as one clear `wip:` commit on the current branch, so nothing is lost. If the work is broken, say so in one line in the commit message.
4. Write the resume note in a file outside the project, such as `$TMPDIR/<short-name>-resume.md`. It holds: what you were trying to do, what is done and checked, what is not, the current state, the next steps, the key files and any traps. If a log of the work already exists, point at it instead of copying it.

**Reply:** where you stopped, what is saved on disk and what is only in your head (paths, no long diffs), the commits you made and whether the tree is clean, and the first step to take when you pick the work up. State that this is a pause, not a final report.

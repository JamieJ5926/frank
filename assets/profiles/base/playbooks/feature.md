### Feature

Use this when someone needs something new that they can see or use.

Name the design choice you made, the options you rejected and why, then build.

## Done when
The agreed behaviour works on the real thing, shown with its output. A neighbouring behaviour that shares the same code still works. The person has seen it and said it is what they asked for.

## Workers
Use one helper to look for existing work before you design. Use helpers for large parts of the build, and a different helper to check the finished work. You own the design and the final check. One exception at any size, whatever the `Planner:` line says: unless the brief names the files to change, the data shape and the case most likely to break, start ONE `planner` in your first `task` call, with step 1's `researcher`. Code-coupled work goes to one owner; fan out only for independent slices that parallelize.

## Remember
Look for existing work before you write anything. If a design choice belongs to the person, name it, give the options you rejected and why, then build. Build in small steps, and check each one before the next. Keep the docs the project keeps for this area up to date.

## Steps
1. Check the repo's code, owners, docs and available vault research alongside design. In the same `task` call, always start one `researcher` named `PriorArt`, and one `explorer` per target path or question, to find, with sources, existing tools, how other harnesses do this and what we already tried. A small unit told to work alone skips the child and gives the reason in one line. Reuse what exists. If it already does the job, stop and say so.
2. Design. Name the data shape, the one or two choices that matter, and what each option costs.
3. Build in small, ordered steps. Check each step on the real thing before you go on.
4. Check the behaviour on the surface a person would use. Run it. "It compiles" is not a check.
5. Check the neighbouring behaviour, both before and after the change.
6. Update the docs for this area.
7. Save the work in small commits, each one checked; never rebase.
8. Report what you built, the choices you made and why, and the exact command to see it working, and the READY sha.

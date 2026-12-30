### Review

Use this when someone asks you to judge one finished piece of work before it is used: a change, a set of files or a list of commits.

## Ask first
Which work is it? Name the commit, the range or the files. What does good look like for this piece?

## Done when
You have a verdict, PASS or FAIL, on that exact piece. Each real problem you found has its file, its line and the evidence that shows it. Problems that are only style, naming or missing tests are listed as notes, not as failures.

## Workers
Helpers may run a wide search for callers or a scripted check. You read the change and every line a finding rests on yourself.

## Remember
A review reads and judges. It does not edit, build, publish or fix. Judge only what you can point at. Say what you did not read.

## Steps
1. Fix the scope. Name the commit or the range you are judging. If it does not exist, stop and say what is missing. Make a todo item for each unit the brief names, in the brief's order. Work them one at a time and mark each done before starting the next.
2. Read the change: the summary of the files first, then the diff of every code file.
3. Find what else uses each changed name, setting or error path, so you see the breakage the diff does not show.
4. Confirm each possible problem on the lines themselves. Name the input or command that shows it. Rate each confirmed one: P0 or P1 makes the work wrong; P2 or P3 is a follow-up and the work still passes. P1 is a defect ordinary daily work reaches and breaks; name the everyday action. A defect that needs an unusual trigger is P2. A refused check is P1 only when you ran it on the frozen head and quote its failing line. A stale generated file that the project's generated-files table marks as rebuilt by the gate is not a finding: the gate rebuilds it before it checks anything.
5. If the work has already been applied to the main copy, check each finding against that copy today and mark it still there or gone.
6. Write the findings, then end with one line: `VERDICT: PASS`, `VERDICT: PASS (N follow-ups)`, `VERDICT: FAIL (N confirmed findings)` or `VERDICT: BLOCKED <reason>`.

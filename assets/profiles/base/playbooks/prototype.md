### Prototype

Use this when one choice needs a quick try before the real build: a layout, a way of working, a speed, a density. A prototype answers which option to build. It is not the build.

## Ask first
Which choice does this prototype decide? What would make you pick one option over another? Is a direction already set? If it is, skip the search for ideas.

## Done when
Each option works, side by side, on the thing being decided. You show the evidence (a screenshot for a look, the observed output or timing for a behaviour) and a recommendation with its trade-offs.

## Workers
None by default. A prototype is quick enough to do alone.

## Remember
A prototype is throwaway. It is never shipped and never tested like product code. Speed matters more than polish. Try ideas the person did not ask for, and drop an approach that fails rather than fixing it. Keep it in its own scratch folder, away from the real code.

## Steps
1. Write down the one decision the prototype exists to make. If there is no decision, there is no prototype: go to the feature runbook.
2. When the way forward is open, look for examples that already do the job, and show a few directions before building. Let the person pick a direction. Skip this when the direction is set.
3. Build in a scratch folder. For a look, use the lightest page that renders the idea. For a behaviour or a timing, use the smallest script that shows the question. No framework, no abstractions.
4. When you compare options, put them behind one switch (a set of buttons or a key), each one labelled.
5. Check each option on the same surface it will be used on. For a look, take a screenshot of each one and try the interaction. For a behaviour or a timing, log the timing or print the output. The observation is the test.
6. Report the options, the evidence, the trade-offs and your recommendation. Give the scratch path. Say plainly that the prototype is throwaway.
7. Hand the chosen direction to the feature runbook for the real build.

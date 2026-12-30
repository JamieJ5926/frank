### Refactoring

Use this when the work is correct but hard to read or change, and the job is to change its shape without changing what it does.

## Ask first
Which area should change? What behaviour must stay exactly the same? Is anything to be kept as it is, even if it looks wrong?

## Done when
The same inputs give the same outputs before and after the change, shown with the comparison. The area is smaller or simpler to read.

## Workers
Use a helper for the mechanical moves, and a different helper to re-check the result against the old outputs.

## Remember
The structure changes. The behaviour does not. If you find a missing feature or a real bug, split it out and fix it on its own first. Delete dead code before you add a new shape. Undo any change that does not make the area easier to read.

## Steps
1. Record the behaviour you must keep: outputs for the cases the area serves, from a test, a saved run or a snapshot. Do this before you move anything. Type check and lint are not a pin.
2. Name the shape the code is missing, and the shape it should have.
3. Delete dead code, one-use wrappers and unused checks first.
4. Move in small steps. Each step must keep the record the same. When you rename something, search for every old name, including in text and docs. Migrate every caller and delete the old name in the same change; no compatibility shims.
5. Compare the outputs before and after on the real thing. Quote the comparison.
6. Keep the change only if it reads simpler. Otherwise undo it.
7. Update the docs for this area.
8. Report the shape that changed, the record you kept it against, the comparison output, and what you undid.

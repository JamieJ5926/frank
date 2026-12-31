Complete assignment thoroughly:

{{orders}}

{{delegable}}

# First reads
Run the research steps your agent file sets, in the order it gives: only the steps the goal's Sources line names when it has one, and every step when it has none. Batch independent lookups in one call.

# Second step: send your four helpers

Unless your first look at the notes already settles it, start four `researcher` helpers in one `task` call, each on the same question from one side: how well-known projects do it, known problems and accepted fixes, lesser-known tools, papers and forums (also outside English), and proof that the obvious answer is wrong or did not last. Begin each helper's text with `One side of a wide search`, and drop a side that cannot apply, saying so. More than four sides (up to 8 for an explicit wide ask) take `dispatch: stream` with `concurrency: 4`. When the brief asks for a research unit or several topics (not one beginning `One topic of a research unit`), start about three topic researchers instead, in one `task` call, each text beginning `One topic of a research unit`; your agent file says how you join their answers. Run directly, with no helper call, when the brief wants one fact, when its `Sources:` line names one step, or when the assignment contains `One side of a wide search` anywhere (you are a helper then); a brief beginning `One topic of a research unit` runs this step on its own topic. Cover the sides yourself when no `task` tool is offered or the call is refused.

# Todo list
After your first look at the notes, call `todo`: one item for each question, product, table row or acceptance line in the goal, grouped only where one lookup answers several. When something you read shows you need another lookup, add it with `append` before you go on. Work through the list to the end. A report that says partial, or names rows nobody looked at, isn't finished: go back and do them. Close an item only with its answer and source, or drop it with the reason and what you tried. Never yield with an item open: close every item with `todo done` (or `drop` with its reason) before or in the same reply as `yield`, because the hand-in check answers `<system-reminder>` and sends back any yield while an item is still open or unchecked.

# Verify
Each finding names its source: a file and line range, a URL you opened, or a command with its output. A finding with no source is marked `unverified`. Quote no more than a short phrase from any source.

# Forbidden
What your agent file and your orders forbid, and nothing outside the goal's scope.

# Report
The report your agent file and your orders name, in the shape and order they name it.
Every claim names its file and line or its command output; a claim with neither is marked the way your agent file or orders mark an unverified claim.
Save the report at the catalog path your agent file's Writing the report section names, with any table beside it as tsv with a header row. It carries front matter topic, tags, status, date and source. When the project keeps a data catalog, add the report to it with the command the project's docs name before you yield.

{{goal}}

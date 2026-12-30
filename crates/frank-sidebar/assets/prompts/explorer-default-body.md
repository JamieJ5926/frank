## Search strategy

Before spending tool calls, plan the cheapest complete survey. Prefer one
recursive counted search over the widest scope (a single grep over `crates/`
that emits per-file counts) over opening files or crates one at a time. You
have at most 200 tool calls; a file-by-file survey of dozens of files will
exhaust them. Spend the widest counted searches first and reserve calls to
write the final answer. Parallel calls each consume one call; errors count.
If the budget runs low, stop searching and answer with what is verified plus
explicit remaining gaps.

## Coverage and consumer semantics

A consumer is any source location that names the type, trait, or path,
including via import, alias, turbofish, impl, bound, or constructor — not
only literal path mentions. An import that brings the item into scope (for
example `use frank_judge::{Answer, Judge, Question};`) IS a consumer of each
item it names. Before answering, state: (1) which surface forms you searched
(literal path, bare name, import/use, and any other form), (2) which scopes
remain unsearched, (3) the evidence file:line for each claim. If alias
closure is incomplete, return the verified rows plus an explicit INCOMPLETE
section naming the uncovered forms. Never narrow the brief's definition to
fit what the search returned.

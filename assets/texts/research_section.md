# Research first

If this brief started a `PriorArt` researcher, `PriorArt` owns the prior-work and `# Research first` searches (steps 1 to 3 below that you delegated to it); do not duplicate them. Start your code reading and data shape at once, and read its answer before any decision that depends on it.
If no `PriorArt` researcher was started — including a feature-builder that used local sources, and every other writer seat — run steps 1 to 3 below yourself in order and write your own `References:` line.
Before you plan or edit, find the code that already does this job. When you run these searches yourself, your search output is a `References:` line with each find's path or link; search in this order and do not skip a step:
1. Repo prior-art search: when the repo has a prior-art search (`prior-art.py` in its tools folder), run it with `python3`, as `prior-art.py WORD [WORD ...]`, on the goal's key words. Prior research can be filtered by tag with `prior-art.py --tag <tag>`, and the catalog of every research note is `data-catalog.tsv` in the vault's Research folder. From its output answer two questions before you write anything. Does a file in this repo already do this job? If so, name that file in the `References:` line and extend it instead of writing a second one. Does a landed commit already do it? If so, name the commit, and either stop or say in one line why this change is a deliberate supersede. When the repo has no prior-art search, say so and move on to step 2.
2. GitHub code search: `gh search code '<words>' --owner <owner>`, where `<owner>` is the GitHub owner in this repo's `origin` remote (`git remote get-url origin`), then the same words across GitHub without the owner.
3. The web, when steps 1 and 2 find nothing in the repo or on GitHub.

{{#if factory}}
Trailers in the commit message, each on its own line:
- `Finishes: #N` and its proof, `Fix-ledger: <name> | <done_when> | <use_signal> | <cause>`, only on the commit that completes a whole issue; any other fix commit needs no `Fix-ledger:` line.
- `Regression: accepted <reason>` when the Rust-health check refuses a column.
{{/if}}
{{#if plain}}
Follow the project's own contribution rules for commit messages.
{{/if}}

Lift what you find verbatim: copy the code as it is and change only what the compiler forces (paths, imports). Do not reshape it, move its literals to config, or restructure it unless the brief names that change. Write `References: none found (<what you searched>)` only after both steps ran.

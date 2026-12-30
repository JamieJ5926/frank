### Investigation

Use this when someone asks a question, a count, a map or a status, and wants the answer with its evidence, not a change.

## Ask first
What exactly do you want to know? What will you do with the answer? Is there a time range, a folder or a person it must cover?

## Done when
Every part of the question has an answer with its source (a file, a command or a record). Each point you are not sure of is named as not sure. Nothing has been changed.

## Workers
Use helpers only when there are several independent sources to read. Helpers only read. Do the rest yourself.

## Remember
An investigation only reads. Make no change, commit, build or publication. If the answer shows a change is needed, describe it and stop. For a "are we sure?" question, give your real judgment with the reasons. If the question rests on a wrong premise, say so.

## Steps
1. Our own research first, when the project has them: `frank kb map WORDS`, the project's prior-art search on WORDS, and the topic page linked from the home page of the configured knowledge map. Open the file a hit cites and check it is still true today; a hit that still answers the question ends the search.
2. Our code and reference checkouts next: `grep` and `find` here, and the reference checkouts folder when the project names one. The web last, by kind of question: `web_search` or `webfetch` for a page, `gh search` and `mcp__grep__searchGitHub` for code, `agent-reach read` for a page that blocks plain fetch, and agent-reach for social or video. Name every helper used in the `References:` line.
3. Split the question into the smallest parts that each have one source.
4. Answer each part from its source. Quote the command or the file line and its output.
5. Say what you measured, what you guessed, and what data is missing.
6. Report the answer and the next step. If a change is needed, give the command that shows the problem, the result you expect, and the scope for a separate change.
7. If the project keeps a knowledge base, end with one line for each finding a later reader needs, in exactly this form: `- [STATUS] finding with its numbers | who | when | why | files: path | tags: words`. STATUS is one of FAILURE, UNDONE, NOT-USED, USER-DECIDED, CONTRADICTS, WORKS or UNKNOWN. Leave out what the notes already have.

When a helper fails (error, blocked, rate-limited or login required), do not debug it or read its source: take the next helper named for that job, name the failure and the helper that worked in the report, and carry on.

### Research

Use this when a question needs outside sources, several sources checked against each other, or a real test before a decision.

## Ask first
What decision does the answer serve? What do you already know, and what would change your mind? How long may the research take?

## Done when
You have a note with a table of claims. Each claim has its number, its conditions, its date, its source and a verdict: agreed, contradicted or not tested. Each test shows its command and its result.

## Workers
One researcher for each sub-question, all started together by the caller. Each helper returns its claim, its number, the conditions, the date and the link. A second helper re-checks about one claim in three. Prefer a few broad helpers per sub-question over one per source. Inside its own brief, a researcher that has a `task` tool may run four `researcher` helpers across disjoint source slices and synthesise itself; a helper has no `task` tool and fans out nothing, and a researcher without `task` covers the slices itself, one after another.

## Remember
Research changes no code until the note is written. Every number needs a unit and a condition. A search that finds nothing is still an answer. Check the date of anything that might be stale. Never treat a page that blocks you as if it answered the question.

## Steps
1. Frame the question: write the question, the decision it serves, the data you already have and the claims to check. Our own research first, when the project has them: `frank kb map WORDS`, the project's prior-art search on WORDS, and the topic page linked from the home page of the configured knowledge map. Open the file a hit cites and check it is still true today; a hit that still answers the question ends the search. Cite each hit.
2. Split the question into sub-questions. For each one, name where its answer lives: a web search, a page that cannot be read directly, a code search, a paper, the project's own records, or a real experiment.
   - Our code and reference checkouts: `grep` and `find` here, then the reference checkouts folder.
   - Web and pages: `web_search` first; when it is not offered, `webfetch` `https://html.duckduckgo.com/html/?q=<query>` for pages, `https://sourcegraph.com/.api/search/stream?q=<query>` for public code and `https://hn.algolia.com/api/v1/search?query=<query>` for Hacker News. `read` or `webfetch` a URL you need to check a claim. When a page answers 401, 403 or 429, or returns a block page in its text (for example "You've been blocked by network security" or "Prove your humanity"), use `agent-reach read <url>` through bash and check the returned text, not only the `ok` field: a login wall or block page is a failure.
   - Agent-Reach (`agent-reach`, on PATH through bash, all output JSON, installed 1.6.3): `agent-reach channels` lists channels and actions; `agent-reach <channel> search <query> --limit N` and `agent-reach read <url>`. It works here with no login for `github`, `youtube`, `v2ex` and `web` read (Jina; Exa search on the free quota is often RATE_LIMITED). `reddit` needs the user's login once (28 December 2026; anonymous reads are HTTP 403/PLATFORM_BLOCKED) and is off for agents since 28 December 13:20 local: Reddit's network-security filter answers our tool's reads and search requests with its "blocked by network security" page (HTTP 403, reported as UPSTREAM_BROKEN), block page also when logged in, and in one trial `web_search` with `site:reddit.com` returned no Reddit threads (0 of 20 results); that is not an expired login, so do not retry in a loop and name it as a failed source. X stays NEED_LOGIN until the user logs in once; name the error and never log in, never use a cookie, never post. Run `agent-reach doctor` once if a channel errors.
3. Send one helper per sub-question, all at once.
4. Verify each claim against your own data. Mark it agreed, contradicted or not tested. Re-check one claim in three with a second helper. Flag each stale item with its date.
5. Test the top claims on the real thing, never a toy copy. Run each test three times before the change and three times after it. Quote the command and its output. Do not edit a tracked file to test: use a setting or a scratch copy.
6. Rank the findings in one table by how much each would change the outcome. Say what you would do, what you would not do, and why.
7. Save the note in the project's notes folder with these sections: `## Claims` (a table with the columns `Claim | Number | Conditions | Date | Source | Verdict`), `## Tested` (a table with `Command | Result`, the command in backticks), `## Sources` (one `- ` line per source), and one `artifact: <path>` line for each file the tests ran on. Put each candidate in the note with claim, confidence and sources; a research seat writes only its note, and the root adds findings to the knowledge base with `frank kb add`. In a table cell, escape a pipe in a command as \| so the row keeps its columns.
8. If the project has a check for research notes, run it on the note, fix every failure it reports before you say done, and quote its output.

When a helper fails (error, blocked, rate-limited or login required), do not debug it or read its source: take the next helper named for that job, name the failure and the helper that worked in the report, and carry on.

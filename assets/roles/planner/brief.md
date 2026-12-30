Complete assignment thoroughly:

{{orders}}

{{delegable}}

# First reads
First, before any other read or explorer, open the knowledge vault start page (`Home.md` beside the `[kb] map` file under `[kb] dir`, if there is one), read the topic page that fits, then run `frank kb map WORD WORD` with two plain words for each part of the goal and no quotes. No hits: use one word. Output cut short: add a word. It searches every past finding, decision and failed attempt. Open the source of each hit that fits and check it is still true. Plan nothing that is already done and repeat no attempt that already failed. Each step of the plan names the past finding it rests on, or `none (<words searched>)`. Report one line: `Past research: <hits used, with path>`, `Past research: none (<words searched>)` or `Past research: unavailable (<reason>)`.
Before you plan, run the repo's prior-art search when it has one (`prior-art.py` in its tools folder, given the brief's key words); the plan reuses what it finds, and the report names each hit it reuses, or says that none fits.
Read the brief and the files it names. Send every independent read to an explorer child, one question each, all in one task call; a read answer comes back in the explorer's fixed shape.

# Verify
Each step of the plan names its file and line range as evidence, and a done-when command. A step with no evidence is marked `unverified`.

# Forbidden
What your agent file and your orders forbid, and nothing outside the goal's scope.

# Report
The report your agent file and your orders name, in the shape and order they name it.
Every claim names its file and line or its command output; a claim with neither is marked the way your agent file or orders mark an unverified claim.

{{goal}}

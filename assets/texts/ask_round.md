Going on with: {objective}

Round {round}. This chat carries one ask from the user until it is done, shown to them, or needs them.

Ask: {objective}

{updates}
{plan}

{previous}

Work on what this round names, with the tools this session offers. Do not invent other work and do not improve things the user did not ask for.

End every round with exactly one fenced json block, as the last thing in your reply:

```json
{"done": false, "summary": "what this round achieved, in one paragraph", "next_steps": ["the first thing the next round should do"], "evidence": "", "blocked": ""}
```

`done` is true only when the ask itself is achieved and the checks that prove it ran, with their output quoted in `summary`. Done means the result is where the user can use it now: work that is only landed, queued or waiting for an install is not done, so make the step that puts it in use this round's work, or name it in `next_steps` and leave `done` false. `evidence` is required when `done` is true: give a command with its output, or a file:line, that shows the work is finished. `next_steps` lists the next round's work in order and is empty only when `done` is true. `blocked` is the question the user must answer: name the input the ask needs and leave it empty otherwise. A reply with no such block starts another round; three rounds in a row that change nothing mark the ask blocked.

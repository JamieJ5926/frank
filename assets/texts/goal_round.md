Goal mode, round {round} of {max_rounds}. This session works on one objective until a round reports
it done or the round bound is reached.

Objective: {objective}

{previous}

Work on the objective now, with the tools this session offers. This round gets at most {max_turns}
turns, and it ends when your reply finishes.

End every round with exactly one fenced json block, as the last thing in your reply:

```json
{"done": false, "summary": "what this round achieved, in one paragraph", "next_steps": ["the first thing the next round should do"], "evidence": "", "blocked": ""}
```

`done` is true only when the objective itself is achieved and the checks that prove it ran, with
their output quoted in `summary`. `next_steps` lists the next round's work in order and is empty
only when `done` is true. A reply with no such block, or with a block that does not match this
shape, ends the goal instead of starting another round.

`evidence` is required when `done` is true: give a command with its output, or a file:line, that shows the work is finished. `blocked` is for outside input only: name the input the goal needs, and leave it empty otherwise.

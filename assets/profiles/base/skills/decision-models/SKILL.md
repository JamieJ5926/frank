---
name: decision-models
description: "Use when a task, review or verdict touches decision models, frank decide, frank judge, jevgrep (jg), classification, or decision.* and judge.* settings. Points to docs://docs/decision-models.md."
---
# Decision models

Read `docs://docs/decision-models.md` before changing or describing any decision model path.

- **What it is:** fixed options in, probability per option out, no prose, input tokens billed only.
- **Models are distinct:** `liquid/d1.3-ultra` (Liquid AI) != `Jev` (TypeSafe) != `Decider` (Perplexity).
- **Wire shape != model name:** an endpoint ending in `decisions` uses the Vercel `{model, input, questions}` choice shape; any other `judge.endpoint` uses the TypeSafe `systemone` shape; `decision.backend = model` streams a catalog chat row.
- **Live route & tool:** `decision.backend = decisions`, `decision.model = vercel/liquid/d1.3-ultra` (0.902 agreement, ~0.6 s, $3.54e-6/call); `jg` (`@dzhng/jevgrep`) runs on Jev (`jg doctor`).
- **Avoid:** calling one a chat model, conflating two models, or assuming model name sets wire shape.

# Decision models

A decision model takes a state (the text or input to judge) and a question with a fixed set of options, and returns a probability for each option in one call. It writes no prose. The Vercel AI Gateway `/v1/decisions` API ([docs](https://vercel.com/docs/ai-gateway/sdks-and-apis/openai-decisions)) bills input tokens only, because no output is generated as prose. Benchmarks for these models score calibration (how well stated probabilities match accuracy) and invariance, as well as plain accuracy.

## Models we know

| Model | Maker | Notes |
|---|---|---|
| `liquid/d1.3-ultra` (also `d1-ultra`, `d1`, `d1.2-ultra`) | Liquid AI | A separate model from Jev. The chosen default for `judge.model`, and the live `decision.model` as `vercel/liquid/d1.3-ultra`. |
| `Jev` (`jev-latest`, `typesafe-ai/jev`, `typesafe-ai/jev-1.14.0`, Jev 1.14) | TypeSafe | A separate model from Liquid AI's `d1.3-ultra`. Hosted at `https://api.typesafe.ai/v1/systemone`, or through the Vercel Gateway. |
| `Decider` (`Decider v1.2`, `Decider Flash v1.2`, `perplexity/pplx-decider-flash-v1.3`) | Perplexity | Separate from the Liquid and Jev rows above. |
| `GPT-6 Luna (Decisions)` (`openai/gpt-6-luna-decisions`) | OpenAI | Clears the 0.85 bar in the Vercel bakeoff below. |
| `Microsoft-Decision-1` (`microsoft/decision-1.1`) | Microsoft | Below the bar in the Vercel bakeoff. |
| `Gemini Decision 1` (`google/gemini-decision-1`) | Google | Lowest agreement in the Vercel bakeoff. |

Other models on the Artificial Analysis Decision Index. The 2026-11-06 paste shows 16 of 23 models. The name-to-score and name-to-latency pairings come from a flattened paste and are `unverified` (source): `GLiDE v1.2`, `SubQ Snap 1.1`, `Elephant 9B`, `Drex Max v1.1`, `Celeris-1.1 Decision`, `Drex 2.0`, `Mercury Decide`, `Clef`, `Clef-Omni`. The legend lists these providers: Baseten, Celeris, Cloudflare, Fastino, Inception, Liquid AI, Nace.AI, OpenAI, Microsoft, Perplexity, Subquadratic, TypeSafe.

## Wire shapes and backends

There are two endpoint wire shapes and two settings families.

1. **Vercel `/v1/decisions` shape.** The endpoint is `https://ai-gateway.vercel.sh/v1/decisions`. The request is `{model, input, questions: [{name, type: "choice", instructions, choices: [{value}]}]}`, with one choice question per call. The response is `{answers: [{choice, confidence, probabilities: [{value, probability}]}]}`. Billing covers input tokens only.
   - In `crates/frank-decision/src/decisions.rs`, any `judge.endpoint` whose path ends in `/decisions` takes this shape. A yes/no question (`Question::Noul`) becomes a `yes`/`no` choice, and `p_yes` is read from `probabilities`.
   - In `crates/frank-runtime/src/runtime/decision_backend.rs`, `decision.backend = "decisions"` posts to `{baseUrl}/decisions` of the `decision.model` catalog row, under that row's first `accounts` label or its `credentialCommand`. It answers choice questions only, so `frank decide principles` (which uses `Noul`) fails under this backend. It ignores `decision.thinking`.
2. **TypeSafe `/v1/systemone` shape.** The endpoint is `https://api.typesafe.ai/v1/systemone`. The request is `{model, state, questions: <map>}` and the response is `{answers: <map>}`, supporting `noul`, `choice` and `score`. `crates/frank-decision/src/decisions.rs` (lines 1-2) says any endpoint that does not end in `/decisions` takes this shape.
3. **Catalog chat model fallback.** `decision.backend = "model"` streams a JSON-only prompt to the catalog row named by `decision.model`, at `decision.thinking` (`off`, `minimal` or `low`).
4. **Settings defaults and live settings.**
   - Built-in defaults in code: `judge.endpoint = "https://ai-gateway.vercel.sh/v1/decisions"`, `judge.model = "liquid/d1.3-ultra"`, `judge.threshold = 0.5`, `judge.atSettle = false`, `decision.enabled = false` (`crates/frank-settings/src/judge.rs`, `crates/frank-settings/src/decision.rs`). `decision.backend = "model"`, `decision.model = "vercel/meta/muse-ember-1.1"`, `decision.thinking = "off"` (`crates/frank-settings/src/decision.rs`). `find.judgeModel = ""`, which means the `[judge]` settings are used.
   - Live global settings on the operator machine, as read on 2026-12-06 from the v3 agent directory's `settings.toml`: `decision.backend = "decisions"`, `decision.model = "vercel/liquid/d1.3-ultra"`, `decision.thinking = "low"` (ignored under `decisions`), `judge.atSettle = true`.
   - Every billed decision-judge call writes one row to the `decision_calls` table of the session archive (`sessionSearch.archivePath` when set, else `sessions.sqlite`; `crates/frank-archive/src/session_archive/decision_calls.rs`). A call through `open_backend` is recorded by `DecisionBackend`. The direct judge calls (`frank judge`, the settle judge, and semantic `find` with a decision judge) are recorded by `RecordedJudge` (`crates/frank-tools-web/src/semantic.rs`) with `cost_nano` NULL. `RecordedJudge` takes `sessionSearch.archivePath` from the caller's layered settings, so a selected profile's value is honoured: `frank judge` and semantic `find` pass their run's layered settings, and the settle judge passes the daemon's settings, not a single lane's profile. A `--config` overlay cannot set it, because overlays take only `[bash]`, `[chat]` and `[panel]`. A judge that cannot be built, for example with no key, sends nothing and writes no row. A catalog-row judge (`find.judgeModel`, `judge.checkModel`) writes no row. See [sessions.md](sessions.md).
   - **Secret scrubbing (an earlier issue).** Before any of the three transports send, the state text and each question's text pass through the session's `frank_agent::secrets::Secrets::obfuscate` (built by `frank_runtime::secrets::for_session`): `DecisionBackend::judge` in `frank-runtime` masks once at entry, so the masked text is also what `decision_calls::excerpt` records; `DecisionJudge` in `frank-decision` masks in `judge_with_metric` via an `Arc<dyn Fn(&str) -> String>` mask closure (layer L1 cannot name `Secrets`), supplied by `frank-settings` callers built from `for_session`; `CatalogCheck` in `frank-tools-lanes` masks in `ask_async`. The judge therefore sees `$$HASH:hint$$` placeholders, like the provider and session file already do; answers are closed-set (`Noul`/`Choice`/`Score`), so no placeholder needs turning back into a value. `Choice.options` and `Score.criteria` are masked too, in place: order is unchanged and answer parsing runs against the masked questions, so a choice index still names the caller's original option, while the archived `decision_calls.label` records the masked option text. The semantic find catalog route (`find.judgeModel`) masks its whole prompt — query and candidate sketches — the same way. When `secrets.enabled` is off, `for_session` returns `None` and text passes through unmasked.

## Where Frank calls a decision model

| Call site | Path (functions) | State |
|---|---|---|
| Tool-use interrupt (`work_ask` -> `classify_label` -> `open_backend`) | `crates/frank-runtime/src/runtime/hooks.rs` (`ToolUseInterrupt::verdict`, `tool_use_hooks`, `classify_label`, `work_ask`) | Live. Falls back to a keyword list on error. |
| Real-time ask classification (`label_user_message` -> `session_archive::record_entry` -> `asks::record_one`) | `crates/frank-runtime/src/runtime/chat.rs` (`label_user_message`); `crates/frank-runtime/src/spawn_host.rs` (`open_judge` -> `open_backend`); `crates/frank-archive/src/session_archive/asks.rs` (`record_entry`, `record_one`, `record`) | Live. |
| Reworded repeat check (`record_user_ask` -> `reworded_user_message` -> `ask::reworded_repeat` -> `frank_decision::tasks::repeat_scored`) | `crates/frank-runtime/src/runtime/chat.rs` (`record_user_ask`, `reworded_user_message`); `crates/frank-runtime/src/ask.rs` (`reworded_repeat`); `crates/frank-decision/src/tasks.rs` (`repeat_scored`) | Live. Raises a live request only when the pick's probability reaches `decision.repeatRaiseAt` (default 0.9). The archive labelling's `repeat` does not read it. |
| Archive pass ask classification and repeat check (`archive_loop` -> `open_backend` -> `asks::record`) | `crates/frank-daemon/src/archive_loop.rs`; `crates/frank-archive/src/session_archive/asks.rs` | Live. Backstop that runs every `sessionSearch.archiveSecs`. |
| Ask outcomes and reason backfill (`record_ask_outcomes`, then `ask_outcomes::record` / `backfill_with`) | `crates/frank-tools-lanes/src/answers.rs` (`record_ask_outcomes`); `crates/frank-daemon/src/archive_loop.rs`; `crates/frank-archive/src/session_archive/ask_outcomes.rs` | Live. |
| Settle acceptance judge (`score_settled` -> `decision_judge`) | `crates/frank-daemon/src/lanes/runtime/turn.rs` -> `crates/frank-daemon/src/lanes/judge_flags.rs` -> `crates/frank-runtime/src/judge.rs` (`score_settled`) | Live. Gated by `judge.atSettle`. Writes `data/judge-flags.tsv`. |
| Semantic `find` query (`find` with `query`) | `crates/frank-tools-web/src/semantic.rs` -> `frank_settings::judge::decision_judge`, with `find.judgeModel` as the catalog row when set | Live. |
| Yield report check | `crates/frank-runtime/src/runtime/setup.rs` -> `crates/frank-tools-lanes/src/tools/yield_tool.rs` (`CatalogCheck`, from `judge.checkModel`) | Live when the provider is enabled. Default `openrouter/poolside/laguna-s-2.1:free` is a chat catalog row, not `/decisions`. |
| `frank decide` (`classify`, `rate`, `tool-use`, `principles`) | `crates/frank-commands/src/decide.rs` (`classify`) -> `open_backend`, `classify_label`, `work_ask` | CLI only. See [cli-subcommands.md](cli-subcommands.md). |
| `frank judge` (`--brief --report`, `--agreement`) | `crates/frank-commands/src/judge.rs` (`LazyDecision` -> `decision_judge`); `frank_runtime::judge::score` | CLI only. |
| `frank sessions` archive pass | `crates/frank-cli/src/commands/sessions.rs` (`open_backend`) | CLI only. |

## Lifted implementations from other harnesses

- **Acceptance and settle judge.** Lifted from an earlier TypeScript donor harness (see [credits.md](credits.md)); the port audit is in judge-port-audit.md. It is wired and live in `frank judge`, in the settle judge (`judge.atSettle`), and in semantic `find`.
  - Ported: the decision-model call, the one-question-per-bullet shape, and the cut-from-front state limit (`judge.maxStateChars = 24000`).
  - Not ported: typed `choice`, `score` and `box` question kinds in the judge loop; the batch judge; per-feature prompt files; and the donor's 0.7 rule threshold. Frank uses `judge.threshold = 0.5`.
  - History: calls to TypeSafe failed with HTTP 402 for days. The audit counts are in the measurements table below. The fix moved `judge.endpoint` and `judge.model` to Vercel `/v1/decisions` and `liquid/d1.3-ultra`, which are the built-in defaults above.
- **jevgrep (`jg`, npm `@dzhng/jevgrep`).** An external source-search CLI (`jg`, version 0.8.5, verified with `jg --version`). It runs on Jev, not on a chat LLM. `jg doctor` checks Jev access. `jg auth --provider <name> --stdin` accepts `vercel`, `typesafe`, `openrouter` and `custom`, plus one additional provider; `jg --help` prints the full list. A local `jevgrep` skill exists in the operator's agent directory. `jg doctor` reports auth as not configured until `jg auth` is run. Whether any shipped seat uses it is `unverified`, and the skill is not in `assets/profiles/base/skills/`.

## What we measured

| Measurement | Result | Source and caveat |
|---|---|---|
| Vercel `/v1/decisions` bakeoff: 173 labelled rows, bar 0.85, majority baseline 0.653 | `liquid/d1.3-ultra`: agreement 0.902 (156/173; TP 43, FP 0, FN 17, TN 113), 0.597 s per call, $3.540e-06 per call. Chosen. | DecisionModelOnVercel.md. Single run; probabilities unused. |
| Same bakeoff, other candidates | `openai/gpt-6-luna-decisions` 0.861 (149/173), 0.281 s, $1.527e-05. `perplexity/pplx-decider-flash-v1.3` 0.803, $1.121e-06. `microsoft/decision-1.1` 0.740, $3.231e-06. `typesafe-ai/jev-1.14.0` and `typesafe-ai/jev` 0.578 each, $1.409e-05. `google/gemini-decision-1` 0.509. `parallel/parallel-decisions-fast` returned HTTP 422 and was not run. | DecisionModelOnVercel.md. Same single run. |
| Live latency | Single `/v1/decisions` call 0.597 s in the bakeoff. `frank decide classify` ~528 ms and `frank judge` ~1.2 s. | The bakeoff figure is measured. The 528 ms and 1.2 s figures are `unverified`: they do not appear in the cited reports. |
| Agreement false alarm for `frank judge --agreement` | 12.7% on 126 good lanes. | `unverified`. The figure is not in the vault files read. Current `frank judge --agreement` needs `land.targetRef` set. |
| Earlier TypeSafe Jev vs `liquid/d1.2-ultra` ask bakeoff (n=121) | `jev` accuracy 0.917 (precision 0.912, recall 0.939, p50 0.360 s, $0.0253 per 1k). `liquid/d1.2-ultra` 0.959 ($0.0121 per 1k). Issue triage with `jev` (n=75): accuracy 0.787, precision 0.333, recall 1.000 (not wired). | XDecisionModels-lane-example.md. Status superseded, low confidence. Cites `2026-12-02-decision-model-bakeoff/report.md`. |
| Judge threshold at 0.5, 2026-11-06 | False alarm 50.8% (62 of 122 good lanes); miss 36% (5 of 14 bad lanes). A hand audit of 20 doubted lanes found the judge right on 18 (90%). | 11-jev-decision-research.md. The GOOD and BAD labels are proxies. |
| Judge threshold sweep, pinned 2026-11-22 ledger | At 0.5: false alarm 53.1% (785 of 1478 GOOD), miss 35.8% (72 of 201 BAD). No threshold beat 0.5 on both, so it stayed at 0.5. | Judge threshold sweep note, 2026-11-22. |
| TypeSafe billing outage, 2026-12-03 to 2026-12-06 | 26,781 of 29,631 rows in the ledger failed with HTTP 402. | judge-port-audit.md (table total). The issue register counts 26,790 of 29,680 for a wider window: issue-register.md. |
| Artificial Analysis Decision Index, 2026-11-06 paste | Four evals at 25% each: AA-Omniscience-Decision, HLE-MultiChoice, When2Call and WildGuardTest. Every model-to-score and model-to-latency pairing is `unverified`. | 46-decision-index-aa.md. |

## Three mistakes to avoid

1. **Calling a decision model a chat model.** A decision model returns option probabilities, not prose, and bills input tokens only. `jevgrep` (`jg`) runs on Jev, not a chat LLM. Vercel `/v1/decisions` takes decision models, so a chat-completions model belongs on `decision.backend = "model"` instead.
2. **Treating two named models as one.** `liquid/d1.3-ultra` (Liquid AI) and `Jev` (TypeSafe) are separate models from separate makers. They are listed separately on the Artificial Analysis Decision Index, and they score very differently on our labelled set (0.902 against 0.578).
3. **Assuming the model name sets the endpoint shape.** The route sets it. A `*/decisions` endpoint takes the Vercel `{model, input, questions}` choice shape. Any other `judge.endpoint` takes the TypeSafe `/v1/systemone` map shape. `decision.backend = "model"` streams to a catalog chat row.

## Related

- [settings.md](settings.md)
- [cli-subcommands.md](cli-subcommands.md)
- [sessions.md](sessions.md)
- [how-frank-works.md](how-frank-works.md)

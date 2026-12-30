---
name: principle-prove-it-works
description: "Apply after completing a task, before declaring done. Verify against the real artifact (run the feature, read the actual value, inspect the diff), not a proxy, self-report, or 'it compiles.'"
alwaysApply: true
condition: "(?i)\\b(?:should (?:now )?work|that fixes it|is fixed now|this fixes|should be fixed)\\b"
scope: "text"
---

# Prove It Works

Verify every task output against the real thing, not proxies (file mtimes, output freshness, cached screenshots), self-reports or "it compiles."

After any task ask "how do I prove this works?":
- Check process liveness directly, and read the actual value, not a cached or derived one. When verification fails, suspect the observation method before the system.
- Code: build it (necessary, not sufficient), run the real feature path, check input to output end-to-end; for integrations, test the full communication path.
- Delegated work: inspect the artifact (git diff, file contents, runtime behavior), not the delegate's summary.
- Script the check when you can, kept visible so a reviewer can re-run it (e.g. old vs new compiled output). Commit it only for large work whose trail must be auditable (the **show-me-your-work** skill).

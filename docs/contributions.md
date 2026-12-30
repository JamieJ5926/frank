# Contribution projects

Status: exists
Owner: `frank-panel::portal::contributions`

Open a contribution project in the [portal](portal.md#contributions) to see who has the next step on each open pull request (PR) and why. You can read and copy a prepared draft. Links to the repository, PR, checks, discussion, comparison or issue open GitHub in a new tab. Frank writes nothing to GitHub or to the project folder.

## Which projects qualify

Status: exists
Owner: `frank-panel::portal::contributions`

There is no project setting to turn on. Frank looks for a Git repository in the project folder itself or one folder down. It reads the GitHub remotes: `origin` is the fork, and `upstream` points to the original repository. Without a remote named `upstream`, Frank looks for a GitHub remote with a different owner from `origin`.

The upstream must belong to someone else, and the account signed in through `gh` must have authored at least one PR there. It need not still be open. A fork with no authored PRs stays a normal project. While Frank checks, it keeps the usual project tabs.

## Tabs and links

Status: exists
Owner: `frank-panel::portal::contributions`

`#project/<key>` opens Pull requests for a contribution project. These are the addresses you can share:

| Page | Address | What to look for |
|---|---|---|
| Pull requests | `#project/<key>/contributions` | Your open PRs, each with the next step and a short reason. |
| Prepared | `#project/<key>/contributions/prepared` | Open PRs with a local update, what would be posted and what's missing. |
| Merged | `#project/<key>/contributions/merged` | How long each PR took from opening to merge, and the median. |
| Next issue | `#project/<key>/contributions/next` | One suggested bug, why it came first and what to check before starting. |
| One PR | `#project/<key>/contributions/<number>` | The evidence for the next step and the full draft if there is one. |

More keeps the usual links under `#project/<key>/`: Posts (`posts`), Research (`research`), Plan (`plan`), Chat (`chat`), Agents (`agents`) and Runbooks (`runbooks`). A portal search hit of kind `contribution` shows `#<number> <title>` above `<project> · <who> · <why>` and opens that PR's page.

## Who goes next

Status: exists
Owner: `frank-panel::portal::contributions`

Read the rules from the top. The first that fits decides the label. A progress note from a bot is not a request.

1. **You** — the update needs your own words, approval or choice, or a question from a person in a comment or review still needs your answer. If there's work for **Us** too, the reason names the concrete fix first and the decision stays visible beside it.
2. **Us** — there's work to do: a merge conflict, failed check, requested change, comment needing a reply or PR still in draft. A local update that differs from the published commit, a missing step such as a check not run, or proof against a missing or outdated base also belongs here.
3. **Checking** — the evidence is incomplete, mergeability is unknown, checks are running or no checks were reported. Unknown never counts as passed.
4. **Maintainer** — the PR is out of draft, review evidence is complete, checks passed, none are pending and there's no known work left on our side.

## Local updates and results

Status: exists
Owner: `frank-panel::portal::contributions`

Frank reads these paths relative to the project folder:

- `status.md` has a table with columns `PR`, `PROVEN`, `Local branch`, `Head sha`, `Prepared`, `What would be posted` and `Top missing item`. A linked PR number identifies the row. Separate missing items with semicolons.
- `prepared/pr-N.md` holds the draft for PR number `N`. `Title:`, `Head to post:` (branch and commit) and `Base:` (the commit the checks ran against) describe the update. The file's modification time dates it. Compare the local and published commits to see what's unsent. If the base is missing or has changed, recheck the proof. A missing or unreadable file leaves a gap, not a made-up draft.
- `issues/ranked-*.md` records observed bugs to consider for Next issue.

Prepared counts only open PRs with a prepared record. For example, 3 prepared out of 8 open means 8 open, not 11. Merged measures elapsed hours between the opening and merge times in UTC. Only PRs with both times enter the median. PRs closed without a merge stay separate; closed doesn't mean rejected.

Next issue starts with up to 40 open bugs upstream. Frank skips assigned issues and ones with a linked closing PR. It prefers observed bugs, then higher priority (`prio:p0` or `prio:p1` before `prio:p2`, then `prio:p3`), then recent issues. It looks for the issue number in PR descriptions. If anyone has an open PR mentioning it, Frank skips that issue and tries the next while the request budget allows. Check for overlap if the search was incomplete. Even when no closing PR turns up, someone may already have a branch.

## When Frank reads GitHub

Status: exists
Owner: `frank-panel::portal::contributions`

Loading a page reads saved results, never GitHub. The first view asks a background worker to check. After that it refreshes at most once per interval while the project is visible. Views of the same repository share one refresh. Once the visibility window expires, a closed page causes no background reads. Next issue refreshes at most once an hour.

These [global panel settings](settings.md#panel) take effect with a new process:

- `panel.contributionsRefreshSecs` — minimum gap between refreshes, 600 seconds by default.
- `panel.contributionsVisibleSecs` — how long the project counts as visible after the last request for its contribution data, 90 seconds by default.
- `panel.contributionsRequestsPerHour` — up to 40 calls to `gh` across all projects in a rolling hour by default, and never fewer than 10, which is what one full refresh of a large repository can take. Each attempt counts, even if it fails.

If the limit is reached, `gh` is unavailable or signed out, or a read fails, the last results stay visible with their age and a note. Before the first successful read, counts and lists are unknown, not zero or empty. If neither `status.md` nor the `prepared/` folder can be read, the prepared count and list stay unknown.

## Reading the data

Status: exists
Owner: `frank-panel::portal::contributions`

`GET /api/contributions?project=<key>[&id=<number>]` uses the portal project key, not the GitHub repository name. Without `id` it answers for the project. For example, selected fields from `GET /api/contributions?project=sample` might be:

```json
{
  "project": "sample", "state": "contributions", "upstream": "owner/project",
  "checkedAt": 1780000000000, "checking": false, "incomplete": [],
  "counts": {"open": 1, "prepared": 0, "merged": 2, "closed": 1},
  "open": [{"number": 42, "title": "Keep empty rows", "who": "checking", "why": "No checks reported", "checks": "none"}],
  "mergedMedianHours": 12.5, "mergedWithTimes": 2,
  "github": {"requestsLastHour": 4, "hourlyCap": 40, "refreshSecs": 600}
}
```

`state` can be `unknown`, `checking`, `normal` or `contributions`. Before a successful read, the individual counts and the `open`, `prepared`, `merged` and `closed` lists are `null`. Times are in milliseconds since the Unix epoch. `checkedAt` dates the last good result, `attemptAt` the last attempt and `nextCheckedAt` the check for `next`. `incomplete` lists gaps, `local.missing` names missing files and `github.calls` records read attempts.

`GET /api/contributions?project=sample&id=42` answers for PR 42. Look at `kind`, `who`, `why`, `notes`, `checks` and `evidence` for the decision, `localHead`, `publishedHead` and `compareUrl` for differences, and `prepared.draft` for the full text when available. A missing project parameter gives 400; an unknown project gives 404.

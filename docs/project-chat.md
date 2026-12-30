# Project chat

A project chat is one standing chat for one project folder. The daemon holds it, so it keeps working when no terminal is open. You talk to it like any chat. When you are away it works through the project's finish plan: it starts an agent, has the change reviewed, saves it, proves it, ticks the checklist and takes the next item.

The web page shows each registered chat on its project's Chat tab, and the chat registered as `main` as the main chat.

The portal's `Start a chat for this project` button does the set-up below in one step: it registers the project's chat in `roots.toml`, opens it with no daemon restart, and uses the profile `project` when it is installed, else `default`. The steps below are the same by hand, for a profile or label you want to choose yourself.

It is made of settings and text. The profile is `assets/profiles/project/`: `profile.toml` turns the daemon's own landing off for the chat, `system.md` is its role text, and `tell-main.sh` sends one line to your main chat.

## Set one up

`<label>` is a short name such as `ducks`. `<agent-dir>` is Frank's agent folder.

1. Copy `assets/profiles/project/` to `<agent-dir>/profiles/project/`.
2. In the project's code folder, link the role text, so one copy serves every project: `mkdir -p .frank/roles/root` and `ln -s <agent-dir>/profiles/project/system.md .frank/roles/root/system.md`.
3. Write `.frank/roles/root/append.md`:

   ```markdown
   # This project

   - Project: ducks
   - Code folder: this chat's own folder.
   - Notes folder: /path/to/the/notes
   - Notes files: `How to work here.md`, `What the user said.md`, `Finish plan.md`, `Checklists.md`
   - Main chat: `<agent-dir>/profiles/project/tell-main.sh ducks main "<one line>"`
   - Status table: `frank status --asks`
   ```

   `tell-main.sh` takes the project's name, the main chat's session id or title, and the line. It sends the line with `frank msg` and opens it with who it is from, so the main chat shows it to you and does not act on it. A title two chats share is refused, so give the main chat one of its own with `/name`. `frank msg` talks to the lanes' daemon, so with `daemon.lanesDir` set the line does not reach a main chat on `daemon.dir`; this step needs both on one daemon.
4. To keep these files out of the project's history, add `.frank/` to `.git/info/exclude`.
5. Trust the folder, since the role text of an untrusted folder is not read: run `frank` in the project's code folder, type `/trust yes`, and leave. Do this before the next step, because a chat keeps the text it was first opened with.
6. Register it from the same folder (the portal's button does step 6 and opens the new chat with no restart; it does not set the chat's name, so do that as step 7 says): `frank roots add <label> --cwd . --profile project --session-id <label>`. `frank roots list` prints every stored root, one line each: label, cwd, profile, session id.
7. Restart the daemon once with `frank daemon restart`; it opens the new chat as it starts. Then name the chat: `frank session cmd <label> '/name <label>'`, typed in the same folder.

After a later change to the role text, open the chat and type `/reload`. A restart alone keeps the text the chat already had.

The project needs its own git repository with the four notes files filled in. The chat saves exactly as `How to work here.md` says.

For its own status table, set `gate.statusMilestone` in the project's `.frank/settings.toml` to a milestone of that project's GitHub repository. `frank status --asks` typed in that folder then lists that milestone's issues and the chat asks typed in the project's chats.

## Work side by side

Some steps need your hands, such as plugging in a device or signing in. Mark them in the finish plan as needing you. When you are in the chat it gives you one such step at a time, checks by itself that the step worked, and then gives the next. When you leave it goes on with the items that do not need you.

## Open it

- **In a terminal:** `frank --session <label>`, from any folder. It joins the live chat with its history; it does not make a copy. Closing the terminal does not stop the work.
- **In the side panel:** the Agents tab, and Home's agents section, list each registered chat as one row named by its label, in its repository's colour, with what the chat is doing, its running agent count, the age of its last activity and a waiting mark. The other chats come first and the chat on screen comes last, marked `(this chat)`. A quiet chat stays listed, and with no registered chat the list is unchanged. Enter opens the chat's session in the panel's lane view, including on the `(this chat)` row (where the chat already shows in the transcript when docked), Space, `l` or Right unfolds its agents, and the box under it types into it. `/tab` on its row moves it to a tab. When the side panel's box closes (`/tab`, Escape, or a panel tab change), typing goes back to the main chat's input box.
- **From the panel to a new tab:** `/tab`, typed in the main input or in a registered root's composer in the side panel. `/tab <label>` opens any registered chat, `/tab <session id>` any session, and `ctrl+n` on a row of the `/resume` picker opens that session. All three run the command in `chat.newTabCommand` ([settings.md](settings.md)); while it is empty they print the command to type instead.

On the terminal side panel's Agents tab, the optional [split layout](panel.md#agents-lane-chat-layout) keeps the live Agents list on the left and the open chat on the right when the panel is wide enough. On a narrow panel the chat uses the full panel body without losing its draft or your split preference. This does not change the main chat or the web portal's Chat tabs.

A project chat needs `chat.placement = "daemon"` in the settings of whoever opens it: with `outside`, `frank --session <label>` opens the chat's file in a second process instead of joining the live chat. A label that is not a valid session id (such as `work_`) needs `--session-id`, or the chat has no row on the Agents tab.

## What keeps it going

An agent's result starts the chat's next turn, with or without a terminal open. A daemon restart in the middle of an item does not lose the item: the running agent and its result carry on. When a turn ends with open `todo` items and nothing running, the todo reminder (`todo.remindersMax`) prompts it again.

The finish plan is one ask of its own, for the chat's whole to-do list. Its rounds start free items in plan order. An item marked in progress counts as running only while work runs for it. If nothing is running for it, the item is free until a round takes it or work starts for it. This includes an item left in progress and one the `todo` tool marks in progress when another item closes. New running work claims the item that was already in progress when the work appeared, and the item a plan round itself started work for. An item the `todo` tool promotes to in progress because the previous in-progress item closed stays free when the new work came from a typed message or another turn, so a round starts for it beside that work. A free item gets a round even while an unrelated agent or job runs, and so does an item blocked on something other than you; after that round the plan waits as described below. When every open item is running or waits for you, the plan rests. A blocked item waits for you when its blocker starts with `Waiting on the user`.

An open item whose text names running work counts as running: a job id (`job-12`), an agent's lane (`lane-7`), or an agent's task name written in its CamelCase form. This holds however the item is marked, because the `todo` tool keeps only one item in progress. A blocked item whose blocker names running work counts as running too.

The first round prompt after the chat is loaded (a daemon restart included) or after a summary shows every open row; done rows are not listed. Each later round shows only what changed since the last round's prompt (added, finished, removed, free, started, blocked or waiting, and jobs started and ended), the count of the other rows, and a line saying `todo` with `view` shows the whole list. The last round's report and next steps are in every round.

While work runs, no round starts by itself after a round ends: the next one starts at the first of a job result, a message from you, or a change to the list or running work. A round's json block may carry `wait_minutes`: `0` says a free item can be worked now, so the plan goes on as if nothing ran; a larger number is the time a next step waits on, and a round starts when it arrives, also when nothing runs. The 15-minute standstill round below still runs.

A plan round ends exactly once with its own hand-off, whatever came in between: a daemon handover in the middle of the round's turn (the new daemon continues that turn as the same round), a typed message during or right after the round, or a turn a background notice starts. Where several turns end with a valid handoff block after one plan round's prompt, the newest block is that round's hand-off and the round is counted once; a later block replaces an earlier one. A round whose turns end with no block still counts as ended without a valid hand-off, and its hand-off says so.

The daemon checks the plan on each short idle tick and when a turn ends, and an agent or job that ends counts as a change. After three rounds in a row that change neither the list nor the running work, the plan rests until one of them changes. This holds even if the rounds used tools such as reading the list.

The 15-minute clock resets whenever the list or the running work changes. After 15 minutes without a change, one round names the stalled work and asks the chat to stop it, fix it or mark its items as waiting for you. This happens once per standstill.

When every item is done or waits for you, the plan ends: its ask is Done, with the note `plan: every item is done or waits on the user`. A new free line added to the plan is picked up on the next tick, with no need for you or a schedule to say so. Type `stop` or `pause` to pause plan rounds until you type `go`. Any other message you type still goes to the chat as a typed ask and leaves the plan paused. While the finish plan is live (open or paused), `stop`, `pause` and `go` are controls, not asks of their own.

## Asks from you

Apart from the plan controls above, each message you type to a registered root chat is recorded in that chat's ask list in its session. The turn your message starts settles the ask from what it left behind, with no second model call and no word list: a goal handoff block at the end of the reply, a todo item the turn created and left open, or an agent or background job it started that still runs. A reply with no handoff block that leaves nothing open (the answer given, a quiet "ok", a question answered in the same turn) does not end the ask: it stays Open and the next round starts, and that round must end with a block to close it. Only a valid block with `done: true` closes an ask, or a newer message that replaces it; a completion notice's or an advisory's reply closes nothing by itself. When work is left open, the ask is Open, and the daemon starts its next round as a goal round when the chat is idle with nothing it started running, so the work goes on with no terminal open. A typed ask starts no round at all while any child agent or background job of the chat runs, including while a finish-plan round is free to start; the round starts when that work settles. A round uses the same round prompt and JSON handoff as `/goal`, and `goal.doneCheck` runs before a `done` is taken ([settings.md](settings.md#keys)). A round ends the ask in one of these ways:

- `done: true` with an `evidence` line, and the done check passing when one is set: the ask is Done, with its one-line note. Done means the result is where you can use it now: work only landed, queued or waiting for an install leaves the ask open with the step that is left.
- `blocked: <question>`: the ask is Waiting. The question goes to your inbox as a question, under NEEDS YOU, and your answer there reopens that same ask (no second ask is added).
- Three rounds in a row that change nothing: the ask is Blocked, with the notice `stuck after 3 turns without a change: ...`. This applies to typed asks; the finish plan never becomes Blocked, it rests instead (see What keeps it going).

A typed turn whose reply's last paragraph ends on a question mark makes its ask Waiting with that question in your inbox; a reply that only signs off ("let me know if anything else comes up.") is not a question and ends the ask. A cancel from you during a round, or on the turn your typed message started, stops that ask: it is Blocked, with one line saying so. A message you withdraw from the chat's queue before the model saw it leaves no ask at all, and a message you send while a compaction runs (an idle one or an explicit `/compact`) is held like any steer and becomes an ask when the compaction ends and the model sees it; an inbox answer held across a compaction reopens its ask when the held text goes out. `/loop` runs and extension-command prompts are not typed asks, also when a daemon drain holds the line and sends it again.

A new message you type during a finish-plan round becomes its own ask: it is not sent into the running round as a steer. The round is cut where it stands and its plan ask stays open, the typed message is answered first as the rest of that turn, and plan and typed rounds start again only after that turn has ended. A message that corrects, adds to or repeats an open typed ask replaces it: the older ask is closed with the note `replaced by a newer message`, and the new message's own ask runs instead.

A round shows in the chat, the side panel and the portal as one dim line, `Frank is going on with: … (round N)`, or `Frank is going on with the finish plan (round N)` for a plan round. The expand key, or a click in the portal, opens the round's full text. It is not stored as a message you typed. The `json` hand-over block that ends a round's reply shows as one line too, and opens to readable text instead of JSON: the chat's wording is in [tui.md](tui.md), and the portal's is `Frank finished: …`, `Frank has more to do: …` or `Frank is waiting on you: …`.

A new message you type while any round runs goes first: the round is cut where it stands (its ask stays open, not stopped), and the message is queued on the chat and answered as the rest of that turn. No round starts until that turn has ended; then the oldest open ask that is not waiting on you runs again. A new message you type answers or replaces an open or paused typed ask when it answers its question or corrects, adds to or repeats it: the older ask is closed, with the note `answered by a newer message` or `replaced by a newer message`, and is never started again. The decision model judges whether a message is related, so with `decision.enabled` off, or when the model gives no answer, only an exact repeat is matched and every other message is its own ask. An exact repeat also raises that ask to the front and counts it (`asked 2×`). A repeat in other words is counted too. Once the message is labelled, after the reply path, the decision model is asked whether it repeats one of the live asks, offering only those the archive's own repeat label points at. When it says yes and gives that pick a probability of at least `decision.repeatRaiseAt` (default 0.9), the daemon counts the repeat on its next tick with that chat idle and moves the earlier ask up, never above the message you just typed; the count itself merges, reopens and closes nothing. Words another live ask has already counted as an exact repeat are not counted a second time as a reword. With the decision model off, unsure, under that probability or not answering, nothing is counted. An unrelated message never joins, keeps open or reopens an ask; a paused ask still wakes when you write. A waiting ask is never joined or closed by an unrelated message: only its inbox answer reopens it. Open asks run newest first, one round at a time; a closed ask (Done or Blocked) leaves the live list in the session, which records only the ask that changed on each write. The loop makes no model call while the chat's agents or jobs run, while the ask waits on you, while `frank daemon pause` is on, and while any quota window of the model's accounts is at 100%. In that last case it goes on at the window's reset time. A round that fails at the provider with no reply and no tool work rests a minute; after three failures in a row the ask is Paused until the allowance is back or you write, with one line said to you, and with no timed retry of its own. It works only on what you asked for: it does not touch todo items you did not ask for. It runs for registered roots only, never for agents, print runs or other chats. A chat with an open or waiting ask, or a paused ask waiting on an allowance reset, stays loaded while it is idle, so its next round is not lost.

The live asks of every loaded root chat (open, waiting or paused) are listed in the Work tab's ASKS block, newest first, each with its phase, its chat and how many times you asked, and with a count per phase (`1 open · 2 waiting`), so asks that rest while agents run stay in sight whichever chat is in use. On the portal home only a waiting ask (its question is in your inbox) sits under NEEDS YOU; an ask Frank is still working on (open or paused) is listed in its own ASKS section of the home page instead.

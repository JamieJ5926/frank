# Proxy: `frank proxy`

`frank proxy` serves an OpenAI-style chat API on this machine, so a client that speaks that API can send completions through one of your catalog rows or accounts chains. It is a page about one command. The settings are in [settings.md](settings.md#proxy).

## What it is

Status: exists
Owner: `frank-model-proxy` (`crates/frank-model-proxy/src/proxy.rs`, `crates/frank-model-proxy/src/proxy/openai.rs`); the command is `frank-cli` (`crates/frank-cli/src/commands/proxy.rs`)

`frank proxy` runs in the foreground and stays until you stop it. It binds `proxy.listen`, which is `127.0.0.1:8318` by default. A non-loopback address is refused at startup.

| route | answers |
|---|---|
| `GET /healthz` | `ok` |
| `GET /v1/models` | the ids in `proxy.models`, or the upstream's own id when that list is empty |
| `POST /v1/chat/completions` | one completion. With `"stream": true` the reply is a server-sent event stream; otherwise it is one JSON object |
| `GET /_frank/proxy/rows` | the recent calls, for `frank proxy --rows`. It answers only a request that sends the instance header from `proxy-rows.endpoint` in the agent directory, and gives 404 otherwise |

Any other method on these paths gets 405. Any other path gets 404.

Only calls a client sends to this listener go through it. Frank's own model calls do not use it. Every completion runs on `proxy.upstream`. The `model` field in the request body is echoed back in the reply and is never used to pick a route.

## What a call carries

Status: exists
Owner: `frank-model-proxy` (`crates/frank-model-proxy/src/proxy/openai.rs`), `frank-ai` (`crates/frank-ai/src/openai_completions/mod.rs`, `crates/frank-ai/src/endpoint.rs`)

The first version of the proxy was a text-only listener for outside clients, so it read only the text of messages and dropped tools, images, thinking and usage. A Frank chat needs those, so a call now carries them both ways:

- **Tools.** Tool definitions (`tools`, each with `type: "function"`) reach the upstream row. Its tool calls come back as `tool_calls`, and the `tool` results your client sends are passed on.
- **Images.** A user message's `image_url` part reaches the model when its URL is a `data:` URL.
- **Thinking.** Thinking text streams as `reasoning_content`. A signed or redacted thinking block is sent once, after the reply, in `reasoning_details` with `"format": "frank-proxy-v1"`. Send that array back unchanged on the same assistant message, and the upstream gets its own thinking again. The array also records the effort a reply was made with, as a `reasoning.effort` entry, so changing the thinking level later keeps the prompt cache.
- **Effort.** `reasoning_effort` sets the thinking level of the call, and `none` asks for no thinking (a Claude row with `adaptiveThinking` then runs at low effort). When the request does not send it, the proxy uses `defaultThinkingLevel` from its own settings. The request's `model` never changes the model: a different model is used only when `proxy.upstream` is a chain and a refused call moves to the chain's next step ([When an account refuses a call](#when-an-account-refuses-a-call)).
- **Usage.** The reply's `usage` object carries the upstream's counts, including cache reads and cache writes. In a stream it is sent only when the request sets `stream_options.include_usage`.
- **Conversation.** The `x-session-id` header, or else `prompt_cache_key` in the body, names the conversation. The proxy keeps one conversation on one account and its prompt cache.

## Set it up

Status: exists
Owner: `frank-settings::proxy` (`proxy.upstream`)

`proxy.upstream` is empty by default. `frank proxy` refuses to start until it names either a catalog row, written `provider/id`, or a `[chains.<name>]` table in `accounts.toml`. A name that is both a chain and a row is refused too.

```sh
frank config set proxy.upstream=PROVIDER/ID
```

`PROVIDER/ID` is a catalog row, one that `frank model list` prints. `frank config show` prints the value and where it came from. The other `proxy.*` keys have defaults and are listed in [settings.md](settings.md#proxy).

## Limits

Status: exists
Owner: `frank-model-proxy` (`crates/frank-model-proxy/src/proxy/openai.rs`, `crates/frank-model-proxy/src/proxy.rs`)

- **No authentication.** Any process that can connect to the loopback port can spend the accounts behind `proxy.upstream`. That includes other users' processes on the same machine.
- **Recent calls are in memory.** The proxy keeps the newest 200 calls for `frank proxy --rows`. The list is lost when the process exits.
- **Content-Length bodies only.** A request with `Transfer-Encoding: chunked` or no `Content-Length` gets 411. A request head over `proxy.headLimit` gets its connection closed with no reply, and a body over `proxy.bodyLimit` gets 413.
- **One choice only.** A request with `n` other than 1 gets 400.
- **Image results move.** An image a tool returned reaches the model as a user message right after the tool result, not inside it.
- **Error flags are not sent.** A failed tool's error flag is not sent, only its text.
- **`tool_choice` is ignored.**
- **Only `function` tools are accepted.** Any other tool type gets 400.
- **Only `data:` image URLs are accepted.** Any other image URL gets 400.
- **Plain thinking is kept only on `openai-completions` rows.** A `reasoning_content` sent back without `reasoning_details` is kept only when the upstream row's `api` is `openai-completions`. Thinking another model made is dropped.

## Run it by hand

Status: exists
Owner: `frank-cli` (`crates/frank-cli/src/commands/proxy.rs`)

Nothing starts the proxy for you. It runs only while you run `frank proxy` in a terminal, and it stops when you press Ctrl-C or stop its job. No daemon or service starts it.

## When an account refuses a call

Status: exists
Owner: `frank-model-proxy` (`crates/frank-model-proxy/src/proxy.rs`), `frank-ai` (`crates/frank-ai/src/accounts.rs`, `advance_used`)

When `proxy.upstream` names a row with more than one account, a refused call is sent again inside the same request, on the next usable account of that row, with the same model. The client sees one reply. A request is sent at most as many times as the row has usable accounts.

- Sent again: a quota refusal (402, or a 429 such as `insufficient_quota`), a rate limit (429), a server error (5xx), a provider timeout status such as 408, 424 or 425. Not when the provider answered `x-should-retry: false`: that refusal ends the request on every account.
- Not sent again: a 400; a 401 or 403 (that request fails, and the next request uses another account); a failure after the reply has started; a call whose client has closed its connection; a dropped link and a first-token timeout (neither moves to another account of the row).
- The resend never changes the model. The catalog row stays the same (provider and id). When the upstream is a chain whose next step is another model, the refused request fails and the next request follows the chain as before.
- When every account refuses, the client gets the last refusal: 502 for a JSON reply, an error frame for an SSE stream.

A turn makes several calls to the model, one for each round of tool use. When one of them is sent again, the tools already run in that turn are not run again, because their results are in the request that is sent again. A tool call reaches the client only from the reply that is finally served.

`frank proxy --rows` lists one row per call sent. Two refusals and a reply are three rows: the two refused calls first, each with its error, then the served one. The STATUS column is computed per call: 502 for a failed JSON call, 200 for an SSE call.

## Use it from a Frank chat

Status: exists
Owner: `frank-cli` (`crates/frank-cli/src/commands/proxy.rs`), `frank-chat` (`crates/frank-chat/src/commands/attach.rs`)

A Frank chat can run on the proxy through a catalog row that points at the listener. The proxy ignores the model id in the request, so the id and the name are yours to choose. Use the same row, with the same provider and id, on every machine that runs the chat. The proxy asks for no key, so the credential command prints any word.

```toml
[[models]]
id = "PROXY-MODEL-ID"
name = "Frank proxy"
api = "openai-completions"
provider = "PROXY-PROVIDER"
baseUrl = "http://127.0.0.1:8318/v1"
reasoning = true
input = ["text", "image"]
contextWindow = 200000
maxTokens = 32000
sessionHeader = "x-session-id"
supportsStore = false
credentialCommand = ["printf", "none"]
[models.thinkingLevelMap]
low = "low"
medium = "medium"
high = "high"
xhigh = "xhigh"
max = "max"
[models.cost]
```

`contextWindow`, `maxTokens` and `input` must match the upstream row. `sessionHeader` sends the conversation id described in [What a call carries](#what-a-call-carries).

A reasoning row must list `max` in its `thinkingLevelMap`, and the commands that write rows refuse one that does not. The map is what the chat sends: a level's value is sent as `reasoning_effort`, and a level the map does not list sends no `reasoning_effort` and is not offered (`supported_levels`, `crates/frank-ai/src/catalog.rs`). So this map offers low through max, and `xhigh` and `max` go to the proxy under their own names. `off` is not listed, so the chat never sends it.

Tools run on the machine where the chat runs, not on the proxy's machine. The proxy relays the model's calls and their results; the chat runs the tools itself.

## Use it from another machine

Status: exists
Owner: `frank-cli` (`crates/frank-cli/src/commands/proxy.rs`), `frank-chat` (`crates/frank-chat/src/commands/attach.rs`)

The listener binds loopback only, so a second machine reaches it through an SSH forward. HOST is the machine that runs `frank proxy`.

1. On HOST, set the upstream and start the proxy:

```sh
frank config set proxy.upstream=PROVIDER/ID
frank proxy
```

2. On the second machine, open the forward and leave it running:

```sh
ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=30 -L 8318:127.0.0.1:8318 HOST
```

`ExitOnForwardFailure=yes` makes ssh exit when the port cannot be forwarded, instead of running without the forward. `ServerAliveInterval=30` makes ssh probe the link every 30 seconds, so a dropped link shows up sooner.

If port 8318 is already taken on the second machine, forward another local port, `-L 9318:127.0.0.1:8318`, and set the row's `baseUrl` to `http://127.0.0.1:9318/v1`.

3. Check the forward from the second machine. It prints `ok`:

```sh
curl -s http://127.0.0.1:8318/healthz
```

4. Add the row from [Use it from a Frank chat](#use-it-from-a-frank-chat) to `models.toml` in the second machine's agent folder, with the `baseUrl` port from step 2.

5. Start the chat on that row:

```sh
frank --model PROXY-PROVIDER/PROXY-MODEL-ID
```

6. To stop, press Ctrl-C in the ssh window.

If the forward drops, the call fails with a connection error. Restart the ssh command from step 2 and send the message again.

A chat that is already running can move instead: type `/attach MACHINE` in it to move it, with its history, and `/attach local` to bring it home ([sessions.md](sessions.md), Moving a chat to another machine). When the target's `[machines]` row sets `relaySocket`, the [moved chat's calls](#a-moved-chats-calls) go back to the key holder through the same relay that lanes use. You do not need the SSH forward above.

Copying the session `.jsonl` to the same directory name under the other agent folder's sessions and running `frank --session ID` there also works.

## Moving work to another machine

Status: exists
Owner: `frank-daemon` (`crates/frank-daemon/src/lanes/runtime/move_lane.rs`), `frank-runtime` (`crates/frank-runtime/src/relay.rs`)

`frank lane move LANE MACHINE` moves a running lane to another machine. It does not move a root chat; `/attach MACHINE` does ([sessions.md](sessions.md), Moving a chat to another machine). The moved lane's model calls do not go through this listener, so they need neither a running `frank proxy` nor `proxy.upstream`.

A moved chat and a moved lane use the same relay when the target's `[machines]` row sets `relaySocket`. The fallback to the target's own row is for lanes, not for a [moved chat](#a-moved-chats-calls). For a lane:

- If the row has a `relaySocket`, the target gets the key holder's model rows in `relay.toml`. Its calls go back to the home machine through the relay (`RelayProvider` in `crates/frank-ai/src/relay.rs`, and the key holder's `RelayServer` in `crates/frank-runtime/src/relay.rs`). On the target, a relayed row keeps the target's own row for the same model as its fallback, so the route moves to that row after `accounts.fallbackAfter` (default 2) consecutive 5xx, transport or timeout failures or once `retry.maxRetries` (default 3) is spent, whichever comes first (`crates/frank-ai/src/catalog.rs`, `fallback`). See [daemon.md](daemon.md#relayed-rows-and-the-peers-own-row).
- Without a `relaySocket`, the target calls providers with its own catalog and the logins shipped to it.

`frank lane move` refuses these before it stops the lane, so the lane keeps running. The main ones:

- the lane is not running, is a background job, or is still being placed or moved;
- the lane already runs on another machine, or `MACHINE` is this machine;
- the lane shares its parent's checkout or has no worktree of its own;
- the lane has running child lanes;
- the lane is on a detached HEAD, has uncommitted work (untracked files count), or its git state cannot be read. Commit first;
- the lane has no saved brief;
- the machine does not answer, or there is no room for one more lane.

The full list is in [lanes.md](lanes.md#moving-a-lane-to-another-machine).

## A moved chat's calls

Status: exists
Owner: `frank-daemon` (`crates/frank-daemon/src/lanes/runtime/move_lane.rs`), `frank-runtime` (`crates/frank-runtime/src/relay.rs`), `frank-cli` (`crates/frank-cli/src/commands/proxy.rs`)

`/attach MACHINE` moves a root chat with its [history](sessions.md#moving-a-chat-to-another-machine). When the target's `[machines]` row sets `relaySocket`, `/attach MACHINE` first sends the key holder's relay rows to the target. These are the same rows that lanes use, with no credential in them. Model calls go back to the key holder through the same relay socket as a lane's calls, so the target needs no key or login of its own. When an account refuses a call, the key holder tries the next account as it does at home. `/attach MACHINE` refuses before moving the chat when the key holder cannot serve the carried model over the relay or the target cannot take the relay rows.

The chat keeps its model, thinking level, tools, images and prompt cache. The session file carries the conversation key and the thinking-level entries. If the key holder is off or unreachable, the chat says so in one plain sentence once per outage. Once the holder is unreachable and the retries are spent, the pending turn waits up to `retry.outageWaitSecs`, probing the relay every `retry.outageProbeMs`, and goes on by itself when the link is back. The chat does not switch models or use the target's own paid keys. If `relay.toml` drops the chat's model row, the chat keeps its previous relayed route and a warning says so; it does not take the target's own row for that model.

Without `relaySocket`, the chat uses the target's own catalog and logins.

For a lane moved with `frank lane move` to a machine with `relaySocket`, the lane's model calls reach this machine through the relay. This machine's daemon writes each call to its metrics index with the session, the lane and the machine that made it, and `frank proxy --rows` lists it with the peer's name under `MACHINE`. Under `LANE` it lists the id `frank lane list` shows on this machine when this machine holds a row for the lane, which is how a lane moved here from this machine is named; otherwise it lists the peer's own lane id; `-` when no lane made the call. Three side calls of a lane still print `-` under `LANE`, because they do not stamp the lane id on their request: the lane report check (`crates/frank-tools-lanes/src/judge.rs`), the `find` query judge (`crates/frank-tools-web/src/semantic.rs`) and `web_search` (`crates/frank-tools-web/src/web_search.rs`). These calls do not pass through the `frank proxy` listener, so they need no running proxy. They are kept only when metrics are on (`metrics.enabled`).

A lane move does not carry the conversation. The successor gets the lane's original brief, its playbook, its deliverable and its approval mode, and a continuation note that names the old lane's last reply (`none` when there was none). Its checkout starts at the commit that holds the old lane's work.

## Check it once

Status: exists
Owner: `frank-cli` (`crates/frank-cli/src/commands/proxy.rs`)

This sequence starts the proxy, checks it, sends one completion, lists the call and stops the proxy. Use a row you have set up, and the default port unless you changed `proxy.listen`.

```sh
frank config set proxy.upstream=PROVIDER/ID
frank proxy &
sleep 1
curl -s http://127.0.0.1:8318/healthz
curl -s http://127.0.0.1:8318/v1/models
curl -s http://127.0.0.1:8318/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"any","messages":[{"role":"user","content":"Reply with one word."}]}'
frank proxy --rows
kill %1
```

What you should see: `ok` from `/healthz`, a JSON list with one model from `/v1/models`, and one `chat.completion` object from the completion. `frank proxy --rows` lists that call. A call sent again after a refusal adds a row (see [When an account refuses a call](#when-an-account-refuses-a-call)). Its columns, in print order, are `TIME (UTC)` (`HH:MM:SS`), `PROVIDER`, `MODEL`, `MACHINE`, `LANE`, `STATUS`, `LATENCY (ms)`, `TOKENS` and `ERROR`. Rows are sorted oldest first. A call this proxy made prints `-` under `MACHINE` and `LANE`. A call a peer machine made through this machine's relay prints that machine's name and its lane. A cell with no value prints `-`. Relayed calls are listed even when no proxy is running; the command then exits 1 with `frank: no running proxy answered` only when no proxy answers and there are no relayed calls. `kill %1` stops the proxy started in the same shell.

If `curl` reports that the connection was refused, the proxy has not bound yet. Wait a moment and run that line again. If `frank proxy` exits at once, its message names the setting to fix. If the proxy could not write `proxy-rows.endpoint`, it reports that on its own stderr, and `frank proxy --rows` then answers `no running proxy answered` unless this machine has relayed calls to list.

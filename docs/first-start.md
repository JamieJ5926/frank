# First start

Frank needs a model before it can answer. The first time you run `frank` with nobody signed in, it opens a screen that asks who should answer you. This page says when that screen opens, what each line does, and what Frank saves.

## When the screen opens

The screen opens when bare `frank` starts and no account is signed in and the chosen model has no key. It does not open with `--model`, with `--session`, `--continue` or `--fork`, or in safe mode. With nobody signed in, bare `--resume` opens it when the current project has no resumable session; with a stored session it opens the picker instead. A signed-in person never sees it. Esc on the list, Ctrl-C or Ctrl-D leaves it. SIGTERM ends it too, as it ends the chat: the terminal is restored and `frank` exits 0. A Claude keychain login on this computer counts as signed in only when the chosen model reads it and its credential resolves to a usable, unexpired token: then the screen does not open and its provider stays on. An expired or unreadable keychain entry does not count, so the screen opens.

## The lines

Each line is one way to get an answer. Lines the screen finds on this machine come first.

| line | how it signs in |
| --- | --- |
| Claude | Browser sign-in. |
| Claude with a key | A key you type, or the key found in `ANTHROPIC_API_KEY`. |
| ChatGPT | Browser sign-in. |
| xAI | A code: Frank shows a code and a page address, you enter the code there. A key found in `XAI_API_KEY` is taken with Enter. |
| OpenAI | A key you type or a key found in `OPENAI_API_KEY`. |
| Gemini | A key you type or a key found in `GEMINI_API_KEY`. |
| OpenRouter | A key you type or a key found in `OPENROUTER_API_KEY`. |
| DeepSeek | A key you type or a key found in `DEEPSEEK_API_KEY`. |
| Vercel AI Gateway | A key you type or a key found in `VERCEL_AI_GATEWAY_API_KEY`. |
| A model on this computer | A local server answering on this machine: Ollama, LM Studio or llama.cpp. |

A local server whose model list answers with a chat model is shown as running, and Enter asks it the test reply. When the server answers but lists no chat model, the line says so (`Ollama is running, but lists no chat model; load one first`), and pressing Enter asks you to load or pull a model before trying again. When the model the server lists has no row in the catalog, the first try adds a row for it to `models.toml` in the agent directory and saves `defaultModel` as `<provider>/<model>`.

A key already in the environment shows as found, with the variable's name beside the line. Press Enter on it to take it. Frank reads the variable where it is and does not copy the key anywhere. On the Claude lines the found mark sits on `Claude with a key`, not on `Claude`.

## When the browser cannot reach this computer

A browser sign-in (Claude, ChatGPT) waits for the browser to send the answer back to this computer. On a machine with no local browser it never does. Instead, after you sign in, the browser shows a page that cannot load. Copy its whole address, paste it on the screen and press Enter. A paste that is not the answer shows a short message and the screen keeps waiting. The provider may also show a code instead of a page; paste that code the same way. The chat's `/login` takes the same paste while it waits.

The Claude keychain login has no line of its own. The Claude rows use it, and any other saved Claude login, before a saved `anthropic` key, so a login wins over a key. Frank cannot renew the keychain login: it stops working within hours, when its token expires. Once the login credential is expired or unreadable, it no longer keeps its provider on or suppresses the first-start screen.

## The test reply

Before Frank saves a typed key, it asks the model for one short real reply. The reply costs a fraction of a cent. A key the provider refuses is not saved. A failure says in plain words what to do, on the same screen, and you can try again.

When the reply comes back, the normal chat opens. It shows the reply and one line, `What do you want?`.

## What is saved

- `defaultModel` in the global `settings.toml` of the agent directory, which is `~/.frank/agent/settings.toml` unless `FRANK_CODING_AGENT_DIR` names another folder. The chosen model is saved there on every success path.
- A typed key goes through the same save as `frank login`: the key is written to the system key store (the macOS Keychain on a Mac), under the service `frank`, and a row for it is added to `accounts.toml` in the agent directory. See [cli-subcommands.md](cli-subcommands.md) for `frank login`.
- A Claude browser sign-in is stored under the account `anthropic`, unless that name already holds another account's login; then it is stored under the account's email name. A Claude key is stored under `anthropic` too, and a new key replaces the key already there. The shipped Claude model rows use a login first (a saved Claude login, then the Claude keychain login) and a saved `anthropic` key only when no login works. A Claude key goes in the `x-api-key` header with no subscription headers; the subscription headers go only with a login. After a `/login anthropic` or `frank login anthropic` that finishes while a saved Claude key exists, the Claude rows that list that key use the new login, and one line says so, naming `--account <key-label>` (to use the key on a print or json run; the interactive chat ignores `--account`).

A typed key and `defaultModel` are not saved when a try fails. A browser or code sign-in that finished stays signed in, even when the reply after it fails.

## The default model on each line

Each line's model is the `defaultModel` of its `[[providers]]` row in `assets/config/models.toml`. The screen shows it on the line after the sign-in words; the local line shows none because local models are discovered at first start. The row also carries the two fields the screen uses:

- `title`: the name a person knows the provider by. A row with a `title` is listed on the first-start screen.
- `keyPage`: the web page where a person gets a key. The screen shows it beside a key line.

## A machine with no key store

If the system key store is not available, a typed key cannot be saved there, and a pasted key is refused with a message that says so. Set the variable instead, and Frank finds it: `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, `XAI_API_KEY`, `DEEPSEEK_API_KEY` or `VERCEL_AI_GATEWAY_API_KEY`. For another provider the catalog lists, or to name the variable yourself, run `frank login <provider> --key-env VAR` after setting it: it adds the account, which reads the variable on each call and stores nothing, and, for a provider with a default model, makes that model's row draw on the account, so chat works. For a provider the catalog does not list, run `frank provider add <name> --base-url URL --key-env VAR` instead: it writes the provider descriptor and the account row and stores no key. A chat or lane the daemon runs reads the variable from the daemon's environment, so on a headless server start the daemon with it set (see [daemon.md](daemon.md#starting-it-over-ssh)). A key the provider refuses is an error: nothing is saved, and the command exits 1. For a provider with no default model, if no row was fetched, `frank login` prints `frank config models add <model-id> --provider <provider> --api <api>` with the provider, protocol and any endpoint override filled in. Replace `<model-id>` with a chat model your key can use. Run `frank`: when no default is usable, chat takes the first enabled row with a resolved account. See [cli-subcommands.md](cli-subcommands.md).

## A first reply with no account (scripted model)

The scripted provider answers from a script you give it, with no network, so a run can show a reply before any account is set up. It is on in the default build, and its model is `scripted/scripted-1`. The chat's `/model` list shows the scripted models only when `FRANK_SCRIPTED_REPLIES` or `FRANK_SCRIPTED_REPLIES_FILE` is set.

`FRANK_SCRIPTED_REPLIES` holds the script: a JSON array with one assistant message per request. Request `n` takes reply `n`. Each message has the shape of an `AssistantMessage` (`crates/frank-ai-scripted/src/lib.rs`, and `AssistantMessage` in `crates/frank-types/src/lib.rs`): `content` with one `{"type":"text","text":...}` block, `api`, `provider`, `model`, `usage`, `stopReason` and `timestamp`. A longer script can go in a file named by `FRANK_SCRIPTED_REPLIES_FILE`, which holds the same JSON and wins over the variable.

```sh
export FRANK_SCRIPTED_REPLIES='[{"content":[{"type":"text","text":"Hello from a scripted reply."}],"api":"scripted","provider":"scripted","model":"scripted-1","usage":{"input":1,"output":1,"totalTokens":2},"stopReason":"stop","timestamp":1}]'
frank -p --model scripted/scripted-1 "hello"
```

The reply counter belongs to the running daemon, not to one chat: every request any chat or helper sends the scripted model takes the next reply, and the script is read once, on the first scripted request, not when the daemon starts. A second chat, or a helper, therefore takes the reply after the last one used. To start the script again, run `frank daemon stop`, then `frank daemon start`, then `frank --model scripted/scripted-1` once more. Bare `frank` passes no model, so a user with no account gets the provider screen instead of the scripted reply.

A helper started from a scripted chat needs its own scripted model. A `task` item with no `model` takes its seat's model, which has no account on a new machine, and the helper fails with `no credential`. Name the model on the item:

```json
{"tasks":[{"agent":"explorer","repo":"/abs/path/inside/the/chat/folder","model":"scripted/scripted-1","name":"FindX","task":"..."}]}
```

The `repo` should be inside the folder the chat runs in. A `repo` outside it makes the chat ask for approval first (`[y] approve`). A single item is refused as `do it inline` when `task.inlineMaxBytes` is above `0` and its brief is at most that many bytes (see [tools.md](tools.md#task)).

## Runs without the screen

Print mode (`frank -p`) and the other runs with no screen do not ask. With no model named and nobody signed in, they stop with this message. It names the default model's provider first, then the other providers you can sign in to. `frank -p` then exits 1.

```text
no credential: run `frank login anthropic` or set ANTHROPIC_API_KEY; other providers: chatgpt, openai, google, ... (`frank login` lists them)
```

When you named a model whose provider has no credential, the message names that provider's catalog id and its credential environment variable, and then the other providers the same way. With no default model at all, it reads `no credential: run `frank login <provider>` with one of ...` and lists every provider you can sign in to.

If the provider's catalog row has no `credentialEnv` (for example, `chatgpt`), the `or set ...` part is omitted. See [settings.md](settings.md#models). When the provider refuses the key you give `frank login`, that is an error too: nothing is saved, and the command exits 1.

`frank -p` never starts a child agent with the profile it ships with: that `print` profile denies the `task` tool (`assets/profiles/print/profile.toml`; see [print-flags.md](print-flags.md#profile)). To see two agents, start a chat with `frank` and ask it to hand part of the work to another agent. The chat's root agent starts the child with its `task` tool ([tools.md](tools.md#task), [lanes.md](lanes.md)). `frank lane list`, run in another terminal, lists the child. The chat itself is not a lane, so it has no row there. These steps are documented on those pages; they were not run for this page.

A child started without its own model uses its seat's row in `[modelRoles]` ([lanes.md](lanes.md#who-may-set-a-model)), so you need an account for that model too. A seat with no row runs on your default model. The shipped settings have no rows.

A print run that changed something also gets the second look (`hooks.resultCheck`), which works with no browser on the computer; see [configuration.md](configuration.md#the-second-look-at-finished-work-hooksresultcheck).

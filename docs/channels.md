# Channels

The channel program `frank-chan` runs one channel account against the daemon. Each adapter is its own
crate; the program picks one by the account's `channel` key.

| Program | Crate | What it does | Owner row |
|---|---|---|---|
| `frank-chan` | `crates/frank-chan` | Parses `--stdio`, `--account <id>`, `--dir <daemon dir>`, `--version` and `--help`; loads the account row from `chan.accounts`; picks the adapter; connects to the daemon socket for that account | `owners/frank-chan.md` |

Exit codes: 2 for bad arguments, 1 for a run error, 0 otherwise. `--version` prints the build stamp
that `crates/frank-chan/build.rs` computes (the commit short sha, with `-dirty` when the tree has
uncommitted changes) and the landing version. The version uses the workspace major and minor
numbers; the patch counts `origin`'s `land/*` tags that point at the built commit or one of its
ancestors. Annotated tags count by their peeled target. A tag found only in the local checkout, or a
tag on an unrelated branch, does not count when `origin` answers. The build slot forwards the count
for the source commit, not the remote snapshot's synthetic commit, and does not push tags.

A nonblank `FRANK_VERSION` overrides the version after trimming; a whitespace-only value does not.
Public source cuts use their recorded `crates/frank-cli/landings.txt` without contacting `origin`.
Without `origin`, a source checkout counts its own reachable tags, or uses zero when it has none.
If `origin` cannot be reached, the build warns and uses the local reachable count; that offline count
can differ from the authoritative one. A plain incremental Cargo build does not notice changes made
only to remote refs until the stamp build script reruns.

## Channel state directory

The state files under `<agent dir>/<chan.dir>` are named `<channel>-<account>-*.json`, with the
account id encoded. A directory that already holds `.json` or `.lock` files but no `.encoding` marker
is refused, because it may hold state written under the old raw names. Move any raw-named file out,
then create `.encoding` in that directory containing `file-part-1`. A marker with other content is
refused too. Nothing is migrated or renamed automatically.

## Undelivered replies

The reply of a turn is written to `<channel>-<account>-replies.json` in the channel state directory
before it is sent. It is cleared after the send works. If the send fails, the sender is told nothing.
At the next start of that account the reply is sent again, with this line first:

```
[recovered reply, may be a repeat]
```

A resend happens only at a start, never while the program keeps running.

Delivery is at least once. A reply can arrive twice after a crash between the send and the clear. A
long reply that failed after some of its parts is sent again whole.

Set these keys on the `[chan.accounts.<id>]` row:

| Key | Default | Meaning |
|---|---|---|
| `replyMaxResends` | 5 | Times a kept reply is sent again; at least 1 |
| `replyMaxAgeSecs` | 86400 | Seconds a kept reply stays due; at least 1 |

At either limit the reply is dropped at that start and one line is logged.

Telegram hands a message out again after a crash. Its turn does not run again while its reply is still
in the file, waiting or already recovered.

Not covered:

- A crash before the turn finishes. The webhook has already answered 202, so that message is lost.
  Telegram delivers it again and the turn runs again.
- A crash after the reply is cleared and before Telegram's offset is written, or a message handed out
  again after its reply was dropped at a limit. The turn runs again.
- A reply the channel never accepts, such as one over Slack's length limit. It is tried at each start
  until a limit drops it.
- Error lines, rate-limit notices and pairing codes. They are not kept.

## Slack account file

The per-channel file for a Slack account is `<agent dir>/<chan.dir>/slack-<account>.toml`. Keys are
camelCase and unknown keys are an error.

| Key | Required | Default | Meaning |
|---|---|---|---|
| `apiBase` | yes | none | The Web API base URL |
| `reconnectMs` | yes | none | Wait before the socket is opened again |
| `requestTimeoutSecs` | no | 8 | Bounds the websocket connect and each Web API request |
| `socketIdleSecs` | no | none (no idle deadline) | Seconds with no frame before the socket is abandoned; at least 1 when set |
| `retryAfterMaxSecs` | no | none (a `Retry-After` answer waits the reconnect time, as in the old program) | Longest `Retry-After` wait honoured; at least 1 when set |
| `envelopeWindow` | no | none (no de-duplication) | How many recent envelope ids are remembered, so a resent envelope is not delivered twice; at least 1 when set |

An absent optional key is the old program's behaviour: nothing bounds that part. A key set to `0`
is refused when the adapter is built, naming the key.

## Obsidian account file

An account whose `channel` is `obsidian` (`crates/frank-chan-obsidian`) talks to Frank through one
note. Run it with `frank-chan --account <id>`. The account row needs `credential`, as every row does;
the adapter uses no token and never runs it, but `frank chan doctor` does, so give an argv that exits
0. The sender id is `obsidian`, so admit it:

```toml
[chan.accounts.notes]
channel = "obsidian"
credential = ["true"]
dmPolicy = "allowlist"
allowFrom = ["obsidian"]
```

With the default `dmPolicy` (`pairing`) the first prompt is answered with a pairing code in the note.

The per-channel file is `<agent dir>/<chan.dir>/obsidian-<account>.toml`. Keys are camelCase and
unknown keys are an error.

| Key | Required | Default | Meaning |
|---|---|---|---|
| `notePath` | yes | none | Absolute path of the note, inside the vault or anywhere else |
| `prefix` | no | `frank: ` | A line that starts with this is a prompt. Empty, or starting with `>`, is refused |
| `pollMs` | no | 500 | Milliseconds between reads of the note; 0 is refused |

A prompt is taken when its line ends in a newline. It reaches the router as a direct message in a
thread named after the note file. When the note does not end in a newline, the adapter ends that
last line first.

The reply is appended to the end of the note after a blank line as an HTML comment line carrying the
fingerprint of the prompt text it answers, followed by the reply as a blockquote, each line starting
with `>`. Obsidian hides the comment in preview:

```markdown
<!-- frank-chan-reply 0123456789abcdef -->
> reply line
```

The router hands the adapter's message id back as the reply's `reply_to`, so `send` knows the prompt
fingerprint to write in the mark. A reply with no known prompt gets `none` in the mark instead. The
mark is the only record that a prompt was answered; the adapter no longer guesses an answer from a
blockquote. Reply lines are quoted, and a mark line is never a prompt line, so reply text that
itself contains a prompt line is not read back as a prompt.

The offset file `obsidian-<account>.offset`, beside the account file, holds the byte offset after the
last line read and the fingerprint of the bytes before it. On a first start the lines already in the
note are not replayed. A restart that finds a prompt in flight at the crash answers it again. If the
note is edited above the cursor or replaced with shorter text, reading restarts at the top of the
note; on such a restart a mark answers only a prompt line that stands before it, so a prompt asked
again below an old reply block runs while a prompt followed by a blockquote the user wrote is not
mistaken for an answered one. Lines appended after a matching cursor are always run. A saved offset
whose prefix fingerprint still matches is accepted even mid-line, and the rest of that line is
skipped rather than restarting from the top. A poll that finds the note missing leaves the saved
state alone, so restoring the note runs nothing again.

## Deviations from the old program

- Slack acks follow delivery: an envelope is acked after its message reaches the sink. The old program
  acked when it read the envelope. The delivery-first order was added after the lift.
- Project trust is always off in `frank-chan`: this tree has no stored trust decisions, so the project
  settings file is never read. The old setup's notice that the project file is not applied because the run is untrusted (`crates/frank-runtime/src/runtime/setup.rs#read_in`, where v3 queues it on the run's warnings) is not printed.
- The profile `[settings]` patches and the setup checks of the old program are not applied (see the
  `read_settings` comment in `crates/frank-chan/src/main.rs`).
- The daemon-wire limits `rpc.recordMaxBytes` (67108864) and `rpc.callTimeoutSecs` (30) are fixed at
  their old defaults. No `rpc` group is registered in `frank-settings` under `crates/`, so frank-chan
  reads neither key, and it does not read the `[rpc]` table that `frank-panel` reads.

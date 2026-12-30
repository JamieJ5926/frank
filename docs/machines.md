# Other machines

Status: exists
Owner: `frank-daemon-control` (`host`, `host/machines.rs`, `host/peer_text.rs`), `frank-rpc::remote`, `frank-daemon` (peer supervisors, mirror and peer-lane poll), `frank-lane-commands` (`lane_cmd`)

A lane can run on another machine that you can reach over ssh. The machine you start Frank on keeps the roster and reports; the other machine runs the lane, its model calls, tools and worktree, and holds its provider credentials.

The steps below are for a second Linux or macOS machine set up from the public clone: the two machines have the same Frank build, you install Frank on both, and a plain repo checkout exists on both. They are the steps this page was tested with.

## On the second machine

1. **Install Frank and start its daemon.** Follow [Install](install.md) from a clone of Frank on that machine, then start the daemon and keep its socket path:

   ```sh
   frank daemon start
   frank daemon status
   ```

   `frank daemon status` prints the `socket` line, for example `/home/you/.frank/agent/daemon/daemon.sock`. Use the exact path printed there as the machine's socket. `frank lane` never starts a daemon itself; the second machine's daemon must be running to answer the first machine.

2. **Sign in or arrange a model credential.** A lane placed on the second machine resolves credentials there. Shared logins you have on the first machine are sent to it before a placed lane starts, or you can sign in on the second machine with `frank login`. For a try with no account, use the scripted model: write a reply file on the second machine ([format](first-start.md#a-first-reply-with-no-account-scripted-model)) and start its daemon with the variable that names it. The daemon reads the file once, at the first scripted request:

   ```sh
   frank daemon stop
   FRANK_SCRIPTED_REPLIES_FILE=/home/you/replies.json frank daemon start
   ```

3. **Have a checkout of the repository.** Clone the project on the second machine and add a `[repos]` row in its global `settings.toml` (`~/.frank/agent/settings.toml` unless `FRANK_CODING_AGENT_DIR` names another folder). The key is the origin URL as the first machine's `git remote get-url origin` prints it; the https, ssh and scp forms of one repository match each other. The value is the absolute path of the checkout on the second machine:

   ```toml
   [repos]
   "git@github.com:you/project.git" = "/home/you/project"
   ```

   A placed spawn that finds no row for the repository is refused with `repo_unmapped`, and `frank host status` on the first machine prints `repo NOT mapped on peer`. The row is read live, so an edit counts on the next spawn with no restart.

## On this machine

1. **Set up key-based ssh to the second machine.** Frank's daemon runs `ssh` with `BatchMode=yes` and `StrictHostKeyChecking=yes`: it cannot answer a password prompt, and the second machine's host key must already be in your `known_hosts`. The usual one-time setup is:

   ```sh
   ssh-keygen -t ed25519 -N "" -f ~/.ssh/id_ed25519     # once, if you have no key
   ssh-copy-id you@box                                    # or add ~/.ssh/id_ed25519.pub by hand
   ssh -o BatchMode=yes you@box true                      # must succeed without a prompt
   ```

   The ssh destination is passed to `ssh` as written, so `you@box` and an alias from `~/.ssh/config` both work. The `known_hosts` entry is for the same destination string.

2. **Add the machine.** Pass a name (ASCII letters, digits, `-` and `_`), the ssh destination and the socket path from the second machine's `frank daemon status`:

   ```sh
   frank host add box --ssh you@box --socket /home/you/.frank/agent/daemon/daemon.sock --slots 2
   ```

   `--slots` is the most lanes the machine runs at once (default 1). This writes a `[machines.box]` row to this machine's global `settings.toml`. The daemon follows edits to `[machines]` without a restart. `frank host rm box` removes the row.

3. **Check the machine.** Run this where your daemon is running:

   ```sh
   frank host status
   ```

   The machine's row shows its forward, load and reachability. Under it, status prints the peer daemon's build, whether it can resolve a credential for your default model, whether this directory's origin repository is mapped on the peer, and free disk space:

   ```text
   machine box ssh you@box lane slots 2 build slots 2 forward up pid 3860 since ... reachable cpu 4.71/core mem 37% gpu -
     daemon answering (build <sha>)
     credentials ok (default model): anthropic/claude-haiku-5-5
     repo mapped on peer: /home/you/project
     disk free 42 GiB
   ```

   `disk free` reads `build.remote.workDir` when it is set, and the peer's home directory when it is empty. `frank host status --json` prints the same fields as one object, including `machines` and `balance`.

   A fresh machine with no sign-in reports `credentials BROKEN` until a provider is signed in or switched on there. A peer that answers another build, has no daemon, or lacks `gh`, `git` or a working `python3` is named on its line. Run `frank host status` from the repository you want to use so it can report the repo mapping.

## Running a job on it

Run `frank lane spawn` from a clean checkout of the project on this machine, and name the machine with `--machine`. `--machine` starts the lane from the commit `HEAD` names in that directory, so it conflicts with `--cwd`, `--repo` and `--base`.

```sh
cd ~/project
frank lane spawn --machine box --task 'Say hello'
```

For the no-account try, add `--model scripted/scripted-1`; the answer is the line in the second machine's reply file.

`frank lane spawn` prints the new lane's id. Wait for it and read its result:

```sh
frank lane wait --timeout 300 <lane>
frank lane show <lane> --report
```

`frank lane list` shows the lane's `host` column, its state and its link state. The job runs on the second machine, and its transcript and worktree stay there.

## Losing the connection

The connection to the second machine is an ssh stream-local forward that this machine's daemon keeps up. If it breaks, the lane keeps running on the second machine and the lane's link reads `unreachable`, with a retry count that backs off. When the connection comes back the forward reconnects and the next poll marks the lane `live` again; a lane that settles while the link is down still sends its result when the connection returns.

After `remote.unreachableGrace` seconds without an answer (120 by default), the lane row becomes `failed` with an error that starts `unreachable:` and names the second machine. The lane is not cancelled there: check its rows on the second machine, and when it is back, `frank lane fetch <lane>` fetches its branch. The `[machines]` row can still be removed while the machine is away with `frank host rm box`.

## Updating the machinery

A second machine updates the same way as this one: `git pull && tools/install.sh` in its clone (after a `--prebuilt` install, [run that again with newer binaries](install.md#updating-a---prebuilt-install)), then `frank daemon reload` or `frank daemon restart` there. `frank host update` can also install this build and send this machine's shared agent files over ssh, when `update.buildScript` and `update.installScript` are set; see [`frank host update`](update.md#frank-host-update). It refuses before touching the peer when `update.buildScript` is empty.

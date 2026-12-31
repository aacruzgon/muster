# Muster without Rex

Rex is Muster's first-class launcher: `rex-agent spawn --task` and `--next`, renewal from the workers' hooks, release the moment a worker dies, the Codex watcher, `fanout`, the `status` task column and the `rex` push adapter ([rex-agent integration](rex-agent-integration.md)). But no guarantee depends on Rex, on Tailscale or on any one host ([ADR 0007](decisions/0007-muster-outside-this-setup.md)). Without them you lose convenience, not correctness: claims stay atomic, leases still expire and revive, every notice still waits in its recipient's inbox, and every exit code means what it says.

This guide is for running Muster without them: on one machine, in any terminal, with Claude Code, Codex or any other program. The quick start uses `local` mode. The later sections describe `muster run` (C4) and the launcher variables (K12). [Roadmap](roadmap.md#phase-3-rex-agent-integration)

## A quick start on one machine

On a Mac with Apple silicon, [`deploy/install-local-mac.sh`](../deploy/install-local-mac.sh) does all of this, with no sudo, as LaunchAgents of your user: see the [macOS quick start](quickstart-macos.md). By hand, on any machine:

One Linux or macOS machine, with SurrealDB, `musterd` and `muster` on it, no Rex and no Tailscale. `musterd` runs in `local` mode: it listens on `127.0.0.1` (or a Unix socket), and the machine token keeps out every other user on the machine ([Security](security.md#peer-check-modes)). The estimate of what it needs, made on 2026-12-31 from a live Linux server's measurements, is for Linux at least 2 GB of RAM plus 1 to 2 GB of swap, 2 cores and an SSD with 10 GB free ([what a server needs](operations.md#what-a-server-needs-at-todays-size)).

1. **Install** SurrealDB 4.0.1, the version Muster pins ([Versioning](versioning.md)), and the `muster` and `musterd` binaries, in `~/.local/bin` or anywhere on your `PATH`.
2. **Write the passwords** as the deployment does ([Security](security.md#surrealdb-credentials)): `~/.config/muster/musterd.pass`, `admin.pass` and `backup.pass`, each a long random string, mode 600, in a directory only you can enter, and the root password in `/etc/muster/root.pass` (mode 600, owned by root). A single-user machine can keep the root password in that directory instead and name it to `define-users` with `--root-password-file` (step 6), with no sudo anywhere.
3. **Start SurrealDB on loopback**, with the same capability flags as the deployment's unit, the same bounds on its memory on the data path ([Operations](operations.md#services-on-the-pc); left alone, SurrealKV's block cache takes half the machine's memory less 1 GiB), and its root user from the environment, never `--pass` on the command line:

   ```sh
   mkdir -p ~/.local/share/muster
   SURREAL_USER=root SURREAL_PASS="$(sudo cat /etc/muster/root.pass)" \
     surreal start --bind 127.0.0.1:8000 --no-defaults \
       --deny-net --deny-scripting --deny-arbitrary-query=guest,record \
       --deny-http=mcp,graphql,gql,key,signup,api,bucket \
       "surrealkv://$HOME/.local/share/muster/surreal?block_cache_capacity=134217728&max_memtable_size=67108864"
   ```

4. **Make the machine token.** Choose a name for the machine (`laptop` here); the CLI reads the token, and the server keeps only its SHA-256, in lowercase hexadecimal ([Security](security.md#who-can-reach-what)):

   ```sh
   umask 077
   mkdir -p ~/.config/muster ~/.local/state/musterd
   openssl rand -hex 32 | tr -d '\n' > ~/.config/muster/token
   printf '[machines]\nlaptop = "%s"\n' "$(shasum -a 256 < ~/.config/muster/token | cut -d' ' -f1)" \
     > ~/.local/state/musterd/machine-tokens.toml
   ```

5. **Configure `musterd`**, in `~/.config/muster/musterd.toml` ([Operations](operations.md#configuration)), before anything runs it, since `musterd admin` reads it too:

   ```toml
   peer_check = "local"
   bind = "127.0.0.1:7070"
   database_url = "ws://127.0.0.1:8000"
   database_user = "musterd"
   ```

6. **Set up the database once:** `musterd admin define-users`, then `musterd admin migrate`, as for the deployment ([Operations](operations.md#install-and-update)).
7. **Start `musterd`** with its password, which it reads from `$CREDENTIALS_DIRECTORY/musterd.pass` ([Operations](operations.md#configuration)): `CREDENTIALS_DIRECTORY=~/.config/muster musterd serve`. To keep it running, give the same command to the machine's service manager, a systemd user unit or a launchd agent; the deployment's units are examples ([Operations](operations.md#services-on-the-pc)), and only three of their settings are there for Rex ([Operations](operations.md#deployment-and-operations)).
8. **Configure the CLI**, in `~/.config/muster/config.toml`:

   ```toml
   server = "http://127.0.0.1:7070"
   machine = "laptop"
   ```

9. **Check it:** `muster status`, then `muster project add demo --name Demo` and `muster create "First task" --project demo`.

To keep other users on the machine from reaching the API at all, add `socket = "~/.local/state/musterd/api/musterd.sock"` to `musterd.toml` and point `server` at that path, or use the socket alone ([Topology](topology.md#peer-check-modes)). To reach this server from a second machine without Tailscale, use `token` mode behind your own VPN or a TLS reverse proxy ([Security](security.md#peer-check-modes)).

## Claiming and renewing by hand

Any agent, or you, can hold a task with nothing but the CLI. Name the agent, claim, and keep the claim's token where the CLI finds it ([CLI and API](cli-and-api.md#commands)):

```sh
export MUSTER_AGENT=build-1
muster claim uwb-17 --json
```

The `token` in the answer is the claim token. Put it in the environment, in place of `TOKEN`:

```sh
export MUSTER_TASK=uwb-17 MUSTER_TOKEN=TOKEN
```

While you work, renew the lease before it runs out, every 5 minutes for a 15-minute lease, and leave notes:

```sh
muster renew uwb-17
muster note uwb-17 --kind progress < progress.md
```

When the work is done, close the task with your report:

```sh
muster close uwb-17 --report - < report.md
```

Instead of closing it, you can give it back with `muster release uwb-17`, or block it with `muster block uwb-17 --on person --reason "..."`.

A claim that isn't renewed expires at the end of its lease and the task returns to ready. A renewal after that revives the claim if nobody took the task meanwhile; if somebody did, it is exit 4, lease lost, and the agent stops ([Concurrency](concurrency.md#leases)).

## `muster run`

`muster run` is the terminal-neutral `rex-agent spawn --task`: it claims a task, runs one command with the claim, renews the lease on a timer while the command runs, and closes, blocks or releases the task the moment the command exits ([CLI and API](cli-and-api.md#muster-run) has the full rules):

```sh
# an interactive Claude Code session on the task; the task is released when you quit, closed if you add --close-on-success
muster run --task uwb-17 --agent build-1 -- claude

# a script: exit 0 closes the task, exit 3 blocks it, anything else releases it
muster run --next --project uwb --agent build-2 --close-on-success --block-on 3 -- ./do-the-work.sh
```

The command gets `MUSTER_AGENT`, `MUSTER_TASK`, `MUSTER_TOKEN` and `MUSTER_PROJECT`, so its own `muster` calls act as the holder, and `MUSTER_REPORT`, a file whose text becomes the report or note when it exits. If the command dies, its task is released at once, as `rex-agent` would; only if `muster run` itself dies does the task wait for its lease to expire.

## Claude Code hooks

A Claude Code session started under `muster run` needs no hooks to keep its lease. One that holds a task some other way, claimed by hand with `MUSTER_TASK` and `MUSTER_TOKEN` exported before Claude Code starts, can renew from Claude Code's own hooks, as `rex-agent`'s hooks do for its workers. A small script keeps the renewals to at most one a minute, since `PostToolUse` runs after every tool call that succeeds (with no matcher, it matches every tool), and always exits 0: a `Stop` hook that exits 2 keeps Claude from stopping, and a `UserPromptSubmit` hook that exits 2 rejects the prompt ([Claude Code hooks](https://code.claude.com/docs/en/hooks)). On a prompt it also tells Claude when the renewal failed, since a `UserPromptSubmit` hook's output is added to Claude's context:

```sh
#!/bin/sh
# ~/.claude/hooks/muster-renew: renew this session's lease, at most once a minute
[ -n "$MUSTER_TASK" ] || exit 0
stamp="${TMPDIR:-/tmp}/muster-renew-$(id -u)-$MUSTER_TASK"
[ -n "$(find "$stamp" -mmin -1 2>/dev/null)" ] && exit 0
touch "$stamp"
muster renew "$MUSTER_TASK" >/dev/null 2>&1 && exit 0
code=$?
[ "$1" = prompt ] && echo "muster: renewing $MUSTER_TASK failed with exit $code; exit 4 means the lease is lost: stop work on the task and report."
exit 0
```

```json
{
  "hooks": {
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "~/.claude/hooks/muster-renew prompt" }] }],
    "PostToolUse": [{ "hooks": [{ "type": "command", "command": "~/.claude/hooks/muster-renew" }] }],
    "Stop": [{ "hooks": [{ "type": "command", "command": "~/.claude/hooks/muster-renew" }] }]
  }
}
```

Hooks fire only while Claude works: a session that waits for a prompt for longer than its lease lets the lease expire, and the next prompt's renewal revives it if nobody took the task meanwhile, or gets exit 4 if somebody did ([Concurrency](concurrency.md#leases)). `muster run`'s timer has no such gap. A hook times out after 30 seconds on `UserPromptSubmit` and 600 on the others, well past `muster renew`'s 5-second deadline.

For the inbox, so that the session's notices reach it on every prompt, add the recipe in [Notices](notices.md#for-claude-code-in-any-terminal) beside these.

## Codex without Rex

Codex's read-only sandbox has no network, and its workspace-write sandbox has it only with `sandbox_workspace_write.network_access = true`; a Codex session on the app-server daemon (`codex --remote`) also runs its commands with the daemon's environment, not the `MUSTER_*` variables of the terminal it was started from. Without Rex there is no watcher to act for it ([rex-agent integration](rex-agent-integration.md#spawning-from-a-task)), so it needs one of two things:

- **Network access to the server**, from a sandbox policy that allows it, and the `MUSTER_*` variables in its commands' environment (in-process they are the terminal's; on the daemon, `[shell_environment_policy.set]` in the project's `.codex/config.toml`, mode 600, gives them). Then it runs `muster` like any agent.
- **A wrapper that acts for it**, outside the sandbox. `muster run` is one: it claims, renews and records the exit for the command, and Codex's `--output-last-message` can write the last message into the report file:

  ```sh
  muster run --task uwb-17 --agent codex-1 -- \
    sh -c 'codex exec --output-last-message "$MUSTER_REPORT" "$(muster show "$MUSTER_TASK")"'
  ```

  The wrapper sees only how `codex exec` exited, not whether the work is done, so without `--close-on-success` the task is released with Codex's last message as a `report` note, for an orchestrator to read and close. It doesn't relay notices into the session, as the Rex watcher does.

## What is lost without Rex

- **A dead worker's task returns when its lease expires**, up to the lease's length (15 minutes by default), instead of at once. Under `muster run` it returns at once when the command dies; only an agent that no launcher watches, or a `muster run` that dies itself, waits for the lease.
- **No fan-out.** `rex-agent fanout` keeps several workers busy from a project's ready tasks; without it, start each `muster run` yourself, or loop over `muster run --next`.
- **No task column.** `rex-agent status` and `peers` show each worker's task, and the Rex agent picker its title; without them, `muster list --status in_progress` shows who holds what.
- **No `rex` push or automatic subscription.** Run `muster watch` as the agent that should hear about project changes. Read its inbox with `muster inbox`, fetch through the API or a prompt hook, or select a server-configured destination with `muster push webhook:<name>`. Webhooks can send directly to a program that accepts Muster's signed JSON, a Slack or Discord channel, or a phone subscribed to an ntfy topic. Each webhook can filter kinds or urgency and set quiet hours. [Notices](notices.md#push-adapters), [Configuration](operations.md#configuration).
- **No brief built from the task.** The command reads its task with `muster show "$MUSTER_TASK"`.
- **No Codex watcher**, and so no `DONE` and `BLOCKED` markers and no relayed inbox ([above](#codex-without-rex)).

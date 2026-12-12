# Alpha notes

Muster is in alpha: it runs this repository's own work every day, on two machines, but you are among its first users outside that setup. Thank you for trying it. This page says what works, what doesn't yet, what to try and how to tell us about a problem. To install, follow the [macOS quick start](quickstart-macos.md).

## What works

- **The task queue.** Projects, tasks with priorities, kinds and labels, dependencies between tasks (`muster link`), the ready queue, notes and reports, search, and the history of every change ([CLI and API](cli-and-api.md)).
- **Atomic claims as leases.** Two agents can never hold one task; a claim that isn't renewed expires and the task returns to ready; a late renewal revives it if nobody took it meanwhile, and otherwise answers exit 4, "lease lost" ([Concurrency](concurrency.md#leases)). These are tested against a real SurrealDB under fault injection ([Testing](testing.md)).
- **`muster run`**, which runs any agent or script on a task and records how it ended ([Muster without Rex](without-rex.md#muster-run)), and **`rex-agent`** for Rex users ([rex-agent integration](rex-agent-integration.md)).
- **Notices**: the holder hears about its own task, anyone can `muster watch` a project, and every notice waits in an inbox; webhooks to Slack, Discord, ntfy or your own program ([Notices](notices.md)).
- **Health**: `muster doctor`'s checks, `/metrics`, and health notices from the server ([Operations](operations.md#health-and-observability)).
- **Backups** every hour, each checked by restoring it into a throwaway server ([Backup and recovery](backup-and-recovery.md)).
- **`muster-ui`**, a read-only view in a Rex or kitty-graphics pane, and PNGs ([The UI app](ui/README.md)).

## Known limits

- **One machine.** The quick start's server listens on `127.0.0.1` in `local` mode, so only this Mac reaches it. Several machines work (this repository's own deployment uses two, over Tailscale; `token` mode suits your own VPN or a TLS proxy), but they aren't part of this alpha's install, and are untested outside that deployment ([Topology](topology.md#peer-check-modes)).
- **No per-person sharing.** The trust boundary is the machine: everything on your Mac that runs as you, and has your token, is trusted as your machine, and agent names are taken at their word ([Security](security.md)). Accounts, roles and sharing a server between people come with Phase 4's security model, not before.
- **The API and the CLI's JSON are stable since Gate 3,** when `/v1` shipped as a stable contract ([Versioning](versioning.md#cli-and-server-compatibility)). `/v1` only grows, and a breaking change would ship as `/v2` beside it, so scripts that read `--json` shouldn't need updating after a `git pull`. The database's schema only moves forward, through `musterd admin migrate`, which the install script runs for you.
- **No MCP server.** Agents use the `muster` CLI (and the `muster` skill tells Claude Code how); there is no MCP tool interface yet.
- **No release binaries.** You build from source, and upgrade with `git pull` and the install script ([Upgrade](quickstart-macos.md#upgrade)).
- **macOS on Apple silicon** for the scripted install. Linux works by hand ([Muster without Rex](without-rex.md#a-quick-start-on-one-machine)); Intel Macs would need another SurrealDB build.
- **Unencrypted local backups.** They stay on the Mac, beside the database; there is no copy off the machine unless you set one up ([Unencrypted backups](../deploy/backup/README.md#unencrypted-backups-on-one-machine)).
- **The docs describe this repository's deployment too**: a Debian PC, Tailscale, a P7 drive. Where a page says "this deployment's", it is ours, not something you need.

## What to try

1. **The quick start** to the end: one task closed by a script, one by Claude Code (or your agent of choice).
2. **A real project.** Break a piece of real work into tasks with dependencies (`muster link`), and let two or three agents take them with `muster run --next` in separate terminals, or `rex-agent` in Rex. Watch with `muster-ui` or `muster list`.
3. **Failure on purpose.** Quit an agent halfway, kill a `muster run` with `kill -9`, reboot the Mac: tasks should come back to ready (at once, or after the 15-minute lease), and nothing should be held twice.
4. **Notices.** `muster watch --project demo` as yourself, then read `muster inbox` while agents work; or point a webhook at your phone through ntfy ([Push adapters](notices.md#push-adapters)).
5. **A restore** from an hourly backup, by the [quick start's recipe](quickstart-macos.md#backups-and-restore), on a project you can afford to lose.
6. **An upgrade** after we tell you something changed: `git pull`, then the install script.

What we most want to hear: anything that held a task twice, lost a task, or lost a write; anything confusing in the install or the docs; anything an agent did with Muster that surprised you; and what you missed.

## Reporting a bug

Open an issue on [aacruzgon/muster](https://github.com/aacruzgon/muster/issues/new/choose) with the **Alpha bug report** template. It asks for:

- what you did, what you expected and what happened, with the exact commands;
- `muster status` and `muster doctor`;
- the versions: `muster --version`, `musterd --version`, `git -C ~/src/muster rev-parse --short HEAD`, `sw_vers -productVersion`, and your agent's;
- the end of the logs in `~/Library/Logs/muster/` if the server misbehaved.

**Never paste a secret**: not `~/.config/muster/token`, not a `*.pass` file, not a claim token (`MUSTER_TOKEN`, or the `token` in `muster claim --json`). `muster doctor` and the logs don't print them; check anything else you paste. For a question rather than a bug, a plain issue is fine.

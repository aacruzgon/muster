# Known limits

What Muster doesn't do, or does only with some work of yours, and [how to report a bug](#reporting-a-bug). To install it, follow the [macOS quick start](quickstart-macos.md), or [set it up by hand](without-rex.md#a-quick-start-on-one-machine) on Linux.

## Installing and running it

- **You build it from source.** There are no release binaries. You upgrade with `git pull` and the install script ([Upgrade](quickstart-macos.md#upgrade)).
- **The scripted install is for one Mac with Apple silicon.** On Linux you set up the server by hand. An Intel Mac would need another SurrealDB build than the one the script pins. Windows isn't supported, as a server or as a client.
- **One machine, unless you set up more.** The quick start's server listens on `127.0.0.1`, so only that Mac reaches it. To share a server between machines, use `tailscale` mode, or `token` mode behind your own VPN or a TLS proxy ([Topology](topology.md#peer-check-modes)). The setup this repository's own work runs on uses `tailscale` mode; `token` mode has had no such daily use.
- **The server has to be reachable.** The CLI keeps no local copy: while `musterd` is down, commands fail with exit 6. A claim whose lease runs out meanwhile can still be renewed if nobody has taken the task ([Concurrency](concurrency.md#leases)).
- **Upgrades only go forward.** `musterd admin migrate` changes the database's schema and can't change it back. To return to an older version, restore the export it takes first ([Versioning](versioning.md#schema-migrations)).
- **Local backups aren't encrypted.** The quick start's hourly backups stay on the Mac, beside the database. There is no copy off the machine unless you set one up ([Unencrypted backups](../deploy/backup/README.md#unencrypted-backups-on-one-machine)).

## Using it

- **It is for one person and their agents.** There are no accounts or roles. Whatever runs as you on a machine with a token is trusted as that machine, and agent names are taken at their word ([Security](security.md)).
- **Tasks can't be deleted,** only closed. Never put a secret in a task, a note or a report.
- **No MCP server.** Agents use the `muster` CLI, and the `muster` skill tells Claude Code how.
- **Codex's sandbox usually has no network,** so Codex can't call `muster` from inside it. Let `muster run` act for it, or allow it network access ([Codex without Rex](without-rex.md#codex-without-rex)).
- **No sync with GitHub, Jira or other trackers.** `musterd` calls none of them. You can import a Beads file or a Markdown plan once ([CLI and API](cli-and-api.md#importing-from-beads-or-a-plan)).
- **The UI only watches.** `muster-ui` can mark the notices in your own inbox read, and changes nothing else: you create, claim and close tasks with the CLI. It runs in a terminal; there is no web interface ([The UI app](ui/README.md#what-it-cant-show-yet)).

## Reading these docs

**Some pages describe the setup this repository's own work runs on:** a server on a PC, a Mac, Tailscale and an external drive for backups. Where a page says "this deployment", it means that setup, not something you need.

## Reporting a bug

**Report a security problem privately,** never in an issue: [Security policy](../SECURITY.md). For any other bug, [open an issue](https://github.com/aacruzgon/muster/issues/new/choose) with the **Bug report** template. It asks for:

- what you did, what you expected and what happened, with the exact commands;
- the output of `muster status` and `muster doctor`;
- the versions: `muster --version`, `musterd --version`, the commit you built (`git rev-parse --short HEAD` in your checkout), your operating system's and your agent's;
- how you installed it;
- the end of the server's logs, if it misbehaved: in `~/Library/Logs/muster/` after the quick start, or wherever your service manager keeps them.

**Issues are public, so check what you paste.** Leave out every secret: `~/.config/muster/token`, any `*.pass` file, and claim tokens (`MUSTER_TOKEN`, or the `token` in the output of `muster claim --json`). `muster doctor` and the logs don't print them, but they can hold host names, user names, home paths and addresses: write [placeholders](development/privacy.md#placeholders) instead.

A question is welcome as a plain issue.

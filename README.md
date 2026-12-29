# Muster

Muster is a shared task queue for coding agents: Claude Code, Codex or any other program that can run a command. One server holds every project's tasks and the dependencies between them, and agents on one machine or several claim work from it, so that no two of them ever hold the same task.

[![Muster overview video](https://img.youtube.com/vi/wZAFuJjn2kc/maxresdefault.jpg)](https://www.youtube.com/watch?v=wZAFuJjn2kc)

## The problem

Once several agents work at the same time, something has to say what can be started now, who is on what, and what happened to the work of an agent that died halfway. A list in a file or a chat can't: two agents pick the same item, and an item marked "in progress" stays that way after its agent is gone. Muster keeps that state in one database, and ties each claim to the life of the agent that holds it.

## How it works

```sh
muster project add demo --name Demo

# these two become demo-1 and demo-2
muster create "Write the parser" --project demo
muster create "Document the parser" --project demo
muster link demo-1 blocks demo-2

# lists demo-1 only, since demo-2 waits for it
muster ready --project demo

# claim the next ready task and start Claude Code on it
muster run --next --project demo --agent claude-1 -- \
  sh -c 'claude "$(muster show --brief "$MUSTER_TASK")"'
```

- **One server.** `musterd` runs on a Linux or macOS host and keeps the tasks in a SurrealDB database, which agents never touch directly. They reach the server with the `muster` CLI, on the same machine or over a network you trust: Tailscale, your own VPN or a TLS proxy ([Topology](docs/topology.md#peer-check-modes)).
- **Projects, tasks and dependencies.** A task has a brief, a priority, labels and acceptance criteria, and collects notes, a report and the history of its changes. `muster ready` lists what can be started now, and closing a task makes ready the ones that waited only for it ([Task lifecycle](docs/lifecycle.md)).
- **Atomic claims.** A claim is one database transaction. If two agents go for the same task, one gets it and the other is told that it is taken ([Concurrency](docs/concurrency.md)).
- **Leases.** A claim lasts 15 minutes unless it is renewed. When an agent dies and nothing renews its claim, the task goes back to ready for another agent.
- **`muster run`** starts any command on a task, in any terminal: it claims the task, renews the lease while the command runs, and closes, blocks or releases the task when it exits ([`muster run`](docs/without-rex.md#muster-run)).
- **Notices.** An agent is told when its lease is running out, its task is taken back or somebody adds a note to it. `muster watch` subscribes to a project's changes, such as a task becoming ready. Notices wait in an inbox, and can also be pushed to a webhook ([Notices](docs/notices.md)).
- **Procedures.** A task can follow a declared series of steps, such as build, CI, audit and merge, and the server refuses to pass a step whose conditions aren't met ([Procedures](docs/procedures.md)).
- **A CLI made for scripts.** Commands print JSON with `--json` and have documented exit codes, over a versioned HTTP API described in [`openapi.yaml`](openapi.yaml) ([CLI and API](docs/cli-and-api.md)).
- **A UI in the terminal.** `muster-ui` shows what needs you, who holds what, the dependency graph and the server's health. It is read-only but for your own inbox, where you can mark notices read. It draws in terminals with the kitty graphics protocol, has a text form for the others, and can save a screen as a PNG ([The UI app](docs/ui/README.md)).

**Rex is optional.** In the Rex terminal, `rex-agent` starts workers in their own panes from Muster's tasks, renews their leases and releases a task as soon as its worker dies ([rex-agent integration](docs/rex-agent-integration.md)). Nothing depends on it: without Rex you lose convenience, not correctness ([Muster without Rex](docs/without-rex.md)).

Muster is for one person and their agents. It has no user accounts, and it trusts the machines you give a token to ([Security](docs/security.md)).

## Try it

- **On a Mac with Apple silicon:** the [macOS quick start](docs/quickstart-macos.md) builds and installs your own server with one script, without sudo, and takes you to a first task closed by an agent.
- **On Linux, or by hand:** follow [a quick start on one machine](docs/without-rex.md#a-quick-start-on-one-machine).

You build Muster from source. The [known limits](docs/known-limits.md) say what else to expect, and [reporting a bug](docs/known-limits.md#reporting-a-bug) says what to send when something goes wrong.

## Documentation

- [All the documentation](docs/README.md), starting with the [overview](docs/overview.md)
- [Rust house style](docs/development/rust-style.md) and [audit procedure](docs/development/audit.md)
- [Roadmap](docs/roadmap.md)

## Agent skills

Two [Claude Code skills](https://code.claude.com/docs/en/skills) ship in `.claude/skills/`, and Claude Code loads them for any session in this repository:

- [`muster`](.claude/skills/muster/SKILL.md), for any agent that uses Muster: the CLI, what to do on each exit code, the worker's and the orchestrator's loops, and working without Rex. It links only to its own folder and to the docs on GitHub, so it works outside this repository.
- [`muster-dev`](.claude/skills/muster-dev/SKILL.md), for working on Muster itself: checks and CI, pull requests, labels, audits and merges, scratch servers, deploys and known traps.

To give agents in other repositories the `muster` skill, link it into your personal skills from a checkout: `ln -s "$PWD/.claude/skills/muster" ~/.claude/skills/muster`. A `git pull` then updates it. The macOS install script makes this link for you if you have a `~/.claude`.

## Workspace

| Crate | Role |
| --- | --- |
| `crates/muster-core` | Domain types and the rules as pure functions; no I/O |
| `crates/muster-store` | The `Store` trait and its SurrealDB implementation: every read and write the server makes |
| `crates/muster-search` | The full-text index behind `muster search` |
| `crates/muster-api` | `/v1` request, response and problem types; source of `openapi.yaml` |
| `crates/musterd` | The server, on any Linux or macOS host, and `musterd admin` |
| `crates/muster` | The CLI |
| `crates/muster-ui` | The UI: a terminal pane with kitty graphics, and headless PNGs ([UI](docs/ui/README.md)) |
| `crates/muster-testkit` | Test support |

## Checks

A change to the code must pass these checks across the workspace:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
```

The tests that need a database start their own SurrealDB 4.0.1, from `MUSTER_SURREAL_BIN` or `surreal` on your `PATH`, and are skipped if there is none ([Testing](docs/testing.md)).

## Licence

Muster is open source under the [Apache License 2.0](LICENSE). You may use, change, share and sell it, at work or at home. If you pass it on, changed or not, include the licence and the [`NOTICE`](NOTICE) file, keep the copyright notices, and say which files you changed. It comes with no warranty. Copyright 2026 Alan Cruz.

Alan Cruz, Muster's copyright holder, licenses every version of Muster's own code in this repository's history under Apache-2.0, including the commits from before the `LICENSE` file was added. Code from others in that history keeps its own licence.

**`musterd` also contains SurrealDB code, which isn't open source yet.** The server is built with SurrealDB's crates and runs beside a SurrealDB server, both under [SurrealDB's own licence](https://github.com/surrealdb/surrealdb/blob/v4.0.1/LICENSE) (Business Source License 1.1). Muster's licence doesn't change those terms:

- **You may run Muster**, commercially too.
- **You may not offer SurrealDB to others as a database service**, meaning one that lets anyone other than your own employees, or contractors working for you, create, manage or control its schemas or tables. Before you host Muster for customers, read SurrealDB's licence, and ask SurrealDB if you're unsure.
- **If you give someone a built `musterd`**, include SurrealDB's licence with it.
- SurrealDB 4.0.1 becomes Apache-2.0 on 2030-11-03 at the latest.

The `muster` CLI and `muster-ui` contain no SurrealDB code. Other dependencies keep their own licences, and so do the Hack font in `muster-ui` ([its licence](crates/muster-ui/fonts/LICENSE-Hack.txt)) and a few lines there adapted from terminal-browser ([`NOTICE`](NOTICE)).

**Contributions:** issues and code are welcome. Every commit must be signed, and signed off under the [Developer Certificate of Origin](https://developercertificate.org/) ([Contributing](CONTRIBUTING.md)).

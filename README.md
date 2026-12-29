# Muster

A shared task queue for coding agents (Claude Code, Codex or any other) on one machine or several. One SurrealDB server holds every project's tasks and the dependencies between them; agents on any machine claim work atomically; claims are leases, kept alive by whatever runs the agent. `rex-agent` gives the deepest integration, but nothing depends on Rex, on Tailscale or on any one host: without them you lose convenience, not correctness ([Muster without Rex](docs/without-rex.md)).

This repository's own deployment runs the server on a Debian PC, with agents on it and on a Mac, joined by Tailscale; the docs label its details as this deployment's.

**Status: alpha.** Muster runs this repository's own work every day: the server, the CLI, leases, `muster run` and `rex-agent`, notices and webhooks, health checks and hourly backups that are restored to check them, and a read-only UI. Gates 1, 2 and 3 have passed (claims proven atomic against the real server, fault injection, a restore by hand, three workers across both machines, a run on one machine with no Rex), and the `/v1` API is stable since Gate 3; Phase 4, scale and convenience, comes next. See the [development roadmap](docs/roadmap.md).

**Try it on your Mac:** the [macOS quick start](docs/quickstart-macos.md) installs your own server with one script, no sudo, no Tailscale and no Rex, and takes you to a first task closed by an agent. Read the [alpha notes](docs/alpha.md) for what works, the known limits and how to report a bug.

- [Documentation](docs/README.md), starting with the [overview](docs/overview.md)
- [Rust house style](docs/development/rust-style.md) and [audit procedure](docs/development/audit.md)

## Agent skills

Two [Claude Code skills](https://code.claude.com/docs/en/skills) ship in `.claude/skills/`, and Claude Code loads them for any session in this repository:

- [`muster`](.claude/skills/muster/SKILL.md), for any agent that uses Muster: the CLI, what to do on each exit code, the worker's and the orchestrator's loops, and working without Rex. It links only to its own folder and to the docs on GitHub, so it works outside this repository.
- [`muster-dev`](.claude/skills/muster-dev/SKILL.md), for working on Muster itself: checks and CI, pull requests, labels, audits and merges, scratch servers, deploys and known traps.

To give agents in other repositories the `muster` skill, link it into your personal skills from a checkout: `ln -s "$PWD/.claude/skills/muster" ~/.claude/skills/muster`. A `git pull` then updates it.

## Workspace

| Crate | Role |
| --- | --- |
| `crates/muster-core` | Domain types and the rules as pure functions; no I/O |
| `crates/muster-store` | The `Store` trait; the SurrealDB implementation lands in Phase 1 |
| `crates/muster-api` | `/v1` request, response and problem types; source of `openapi.yaml` |
| `crates/musterd` | The server, on any Linux or macOS host (in this deployment, the Debian PC), and `musterd admin` |
| `crates/muster` | The CLI |
| `crates/muster-ui` | The read-only UI: a Rex pane with kitty graphics, and headless PNGs ([UI](docs/ui/README.md)) |
| `crates/muster-testkit` | Test support |

## Checks

CI runs these workspace-wide checks on every pull request; on the Mac, run only `cargo fmt` and targeted tests ([What runs where](docs/development/pull-requests.md#what-runs-where)).

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
```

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

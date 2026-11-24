# 0001. Build our own tracker on SurrealDB, hosted on the Debian PC

- **Status:** accepted
- **Date:** 2026-11-23

We build our own tracker on SurrealDB, served from the Debian PC. That was decided on 2026-11-23, after comparing four existing tools against the setup below.

## What exists today

- **`rex-agent`** (`~/.local/bin/rex-agent`, Python) runs Claude Code and Codex workers in Rex tabs. It pushes their reports to the orchestrator's inbox, carries messages between agents with `tell`, and reaches the other machine with `HOST:NAME` addresses over SSH.
- **Two machines.** The Mac (`mac`, a laptop that sleeps) and the Debian PC (`debian`, a desktop that never sleeps: suspend is masked, 62 GB RAM, 700 GB free). Both are on Tailscale with SSH keys in both directions.
- **The Samsung P7**, a 1 TB APFS SSD attached to the Mac. It holds build caches and worktrees. Linux can't write APFS, so it can't move to the PC.
- **`progress`** shows one session's checklist in the status line. Nothing holds work that outlives a session or is shared between agents.

## Alternatives considered

| Option | Language | Storage | Why not |
| --- | --- | --- | --- |
| [Beads](https://github.com/gastownhall/beads) (`bd`) | Go | Dolt | Installs hooks and AGENTS.md into every repo by default; Dolt schema migrations must be coordinated across machines; no tie to worker lifecycles |
| [beads\_rust](https://github.com/Dicklesworthstone/beads_rust) (`br`) | Rust | FrankenSQLite + JSONL | License rider withholds rights from OpenAI and Anthropic and covers running it in automated pipelines; young engine that corrupted data under concurrent writers in August 2026; one database per machine, so claims aren't atomic across machines |
| Fork `br` onto [Turso](https://github.com/tursodatabase/turso) | Rust | Turso (embedded) | Turso is still a local file, so sharing across machines needs Turso Cloud or a server anyway; the fork keeps the license rider and rewrites `br`'s storage core |
| [Backlog.md](https://github.com/MrLesk/Backlog.md) | TypeScript | Markdown files | Readable, but no atomic claims; files merged through git |

## Why SurrealDB

- **The dependency graph is native.** A blocker is a typed edge (`RELATE a->blocks->b`), and readiness is a graph query, not a join over an edges table.
- **One server serves both machines.** Claims are atomic because there is exactly one copy of the data.
- **Change feeds list every committed change in commit order**, so notices need no polling and pick up where they stopped after a restart.
- **Rust-native.** The same SDK runs embedded in tests and against the server in production.
- **Schema changes can carry data along.** In 4.0, a named `ALTER FIELD … MIGRATE EXISTING ROWS` runs once: re-running it does nothing, and reusing its name with another transform is an error (4.0.1's language tests, checked at Gate A), so a schema file can be re-applied safely. A field an index reads can't be migrated until the index is removed ([Versioning](../versioning.md#schema-migrations)).

The cost is upkeep. SurrealDB shipped 3.0 and 4.0 in the same year, and you've accepted maintaining Muster as it moves. Its license is BSL 1.1 (no offering it as a hosted database service), and 4.0 becomes Apache 2.0 on 2030-11-03. Personal use is unaffected.

## Why the Debian PC hosts it

The PC never sleeps and already runs boot-time services (the Rex login server). Hosting on the Mac would take the queue away from Debian agents whenever the lid closes. Hosting on the P7 would add unplugging, which can corrupt a database mid-write. The P7's role is the backup target.

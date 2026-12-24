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

Muster is source-available under the [Business Source License 1.1](LICENSE) (BUSL-1.1), with an Additional Use Grant that allows free production use in the cases below. It isn't open source yet: each version becomes [Apache-2.0](https://www.apache.org/licenses/LICENSE-2.0) on its Change Date, four years after that version was first made public.

**Free:**

- **personal use**, and **teaching and academic research** at a recognised school, college or university, at any size;
- **organisations under all three limits**, counting the whole corporate group: fewer than 50 people, less than US$5 million in annual revenue, and less than US$5 million in total equity funding. AI agents don't count as people. Non-profits and public bodies follow the same limits, with their income or budget counted as revenue;
- **a 60-day evaluation**, once, for any other organisation;
- **non-production use**, by anyone: trying Muster with sample tasks, or working on Muster itself. Using it on real work is production use, software development and testing included.

**You need a commercial licence:**

- for production use, internal use included, once your organisation reaches any one of those limits. You have 90 days to buy one or stop;
- at any size, to offer Muster to others as a hosted service, or to sell it or a product built on it.

**To get one,** contact the licensor, Alan Cruz: _[contact address, to be filled in before publication]_.

This is a summary; if it and [`LICENSE`](LICENSE) differ, `LICENSE` applies. Dependencies keep their own licences: `musterd` contains SurrealDB's crates, which are under [SurrealDB's own BUSL-1.1 terms](https://github.com/surrealdb/surrealdb/blob/v4.0.1/LICENSE).

**Contributions:** issues are welcome, but code contributions aren't accepted for now ([Contributing](CONTRIBUTING.md)).

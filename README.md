# Muster

A shared task queue for coding agents (Claude Code, Codex or any other) on one machine or several. One SurrealDB server holds every project's tasks and the dependencies between them; agents on any machine claim work atomically; claims are leases, kept alive by whatever runs the agent. `rex-agent` gives the deepest integration, but nothing depends on Rex, on Tailscale or on any one host: without them you lose convenience, not correctness ([Muster without Rex](docs/without-rex.md)).

This repository's own deployment runs the server on a Debian PC, with agents on it and on a Mac, joined by Tailscale; the docs label its details as this deployment's.

**Status:** design and contracts declared, Gate A's doc-audit findings applied (a re-audit closes the gate), nothing runs yet. See the [development roadmap](docs/roadmap.md).

- [Documentation](docs/README.md), starting with the [overview](docs/overview.md)
- [Rust house style](docs/development/rust-style.md) and [audit procedure](docs/development/audit.md)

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

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
```

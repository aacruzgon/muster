# Muster

A shared task queue for coding agents (Claude Code and Codex) working across two machines. One SurrealDB server holds every project's tasks and the dependencies between them; agents on either machine claim work atomically; claims are leases tied to the life of a `rex-agent` worker.

**Status:** design and contracts declared, Gate A's doc-audit findings applied (a re-audit closes the gate), nothing runs yet. See the [development roadmap](docs/roadmap.md).

- [Documentation](docs/README.md), starting with the [overview](docs/overview.md)
- [Rust house style](docs/development/rust-style.md) and [audit procedure](docs/development/audit.md)

## Workspace

| Crate | Role |
| --- | --- |
| `crates/muster-core` | Domain types and the rules as pure functions; no I/O |
| `crates/muster-store` | The `Store` trait; the SurrealDB implementation lands in Phase 1 |
| `crates/muster-api` | `/v1` request, response and problem types; source of `openapi.yaml` |
| `crates/musterd` | The server on the Debian PC, and `musterd admin` |
| `crates/muster` | The CLI |
| `crates/muster-testkit` | Test support |

## Checks

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
```

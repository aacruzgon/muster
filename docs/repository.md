# Repository layout and implementation stack

One Rust workspace in a new private repository, `~/Github/muster`. Its build output goes to the P7 through the existing build-dir setup. The rule that keeps upkeep cheap: only `muster-store` depends on the `surrealdb` crate.

```text
muster/
├─ crates/
│  ├─ muster-core/      domain: types, lifecycle, readiness, brief template; no I/O
│  ├─ muster-store/     the Store trait and its SurrealDB implementation; migrations
│  ├─ muster-api/       request and response types shared by server and CLI
│  ├─ muster-search/    the full-text search index musterd keeps (tantivy)
│  ├─ musterd/          HTTP server, reaper, notifier, peer check (tailscale, local, token); `musterd admin`
│  ├─ muster/           the CLI
│  ├─ muster-ui/        the read-only UI: a Rex pane with kitty graphics, and PNGs
│  └─ muster-testkit/   starts SurrealDB, the fault proxy and fake workers for tests
├─ schema/migrations/   0001_init.surql, ...
├─ procedures/          this repository's own procedure, the PR lifecycle, and its audit's body
├─ tools/               scripts for the repository's own use: rex-agent, merge-pr, the backlog loader
├─ deploy/              this deployment's systemd units, backup scripts and launchd plists (the P7 copy, and musterd on the fallback host), the launcher of the Mac jobs that use an external disk, config examples, the Rex palette actions
├─ docs/                the design, ADRs (decisions/), development/ (house style, audits, pull requests)
├─ .github/             CI workflow, pull request template, Dependabot
├─ AGENTS.md, CLAUDE.md the rules every agent follows (CLAUDE.md imports AGENTS.md); .claude/skills/ holds the muster and muster-dev skills
├─ LICENSE, NOTICE      Apache-2.0, and the notices that go with it; CONTRIBUTING.md has the rules for contributions
├─ deny.toml            cargo deny: licences, advisories, sources
└─ xtask/               build, deploy, release
```

| Crate | Depends on | Key libraries |
| --- | --- | --- |
| `muster-core` | nothing in the workspace | `serde`, `thiserror`, `jiff` (time) |
| `muster-store` | `muster-core` | `surrealdb` (exact version), `tokio` |
| `muster-api` | `muster-core` | `serde`, `serde_json`, `utoipa` 6 (writes `openapi.yaml`, OpenAPI 3.2.0) |
| `muster-search` | `muster-core` | `tantivy` 0.27 (no default features), `regex` and `rust-stemmers` (SurrealDB's analyzer, step for step: [Search index](search-index.md)) |
| `musterd` | `core`, `store`, `api` | `clap`, `tokio`, `axum`, `tower`, `tracing` with JSON logs, `metrics` and its Prometheus exporter, `pulldown-cmark` (the Markdown plans `import` reads) |
| `muster` (CLI) | `core`, `api` | `clap`, `ureq` (blocking HTTP, no async runtime, so it starts in under 20 ms: N9) |
| `muster-ui` | `core`, `api`, and `muster` as a library for its client and config | `ratatui-core` (the cell grid), `vello_cpu` (pixels), `skrifa` and `png` (headless PNGs), `rustix` (raw mode, the pane's size), `signal-hook` (SIGTERM, SIGHUP, SIGINT and SIGWINCH without `unsafe`), `pulldown-cmark` (the Markdown in tasks, notes and reports), `unicode-segmentation` (text measured by grapheme, as the cell grid writes it), `toml` (its own `ui.toml`) |
| `muster-testkit` | all | `proptest`, `insta` for snapshots, a small TCP fault proxy |

## Choices behind the layout

- **`muster-core` holds every rule.** The state machine, readiness and lease logic are pure functions, tested without a database. `musterd` asks the store for data, asks the core what is allowed, and writes the result in one transaction.
- **The `Store` trait is narrow**, with methods such as `claim`, `ready` and `link`, not general queries. Swapping or upgrading the engine means reimplementing one trait, and the same test suite checks the result.
- **The CLI never links SurrealDB.** It speaks only `muster-api` over HTTP, which keeps it small and fast, and unaffected by SurrealDB's protocol changes. Administration that needs the store is `musterd admin`, on the server's host.
- **`rex-agent` stays Python** and calls the `muster` CLI with `--json`, as it calls `rex` today. It is one launcher among others: `muster run` is the terminal-neutral one, in the CLI ([CLI and API](cli-and-api.md#muster-run)).
- **Two platforms.** Every crate builds for Linux and macOS, `musterd` included, so the server runs on either; Windows is out of scope ([Overview](overview.md#non-goals)).
- **Toolchain.** Rust 2024 edition, with a stable toolchain (1.99.1) pinned in `rust-toolchain.toml`, and the lints of the [house style](development/rust-style.md), and `cargo deny` checking licenses and advisories in CI ([pull requests and CI](development/pull-requests.md)). SurrealDB's BSL is recorded there as an accepted exception.
- **The docs** were split from the original design document into `docs/` when the repository was created, and are kept there alongside the code.

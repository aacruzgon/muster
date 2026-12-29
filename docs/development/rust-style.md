# Rust house style

These rules apply to every crate in the workspace. Reviews and audits check them ([audit procedure](audit.md)), and CI checks the parts a tool can see.

They are adapted from the house style of `uwb-positioning` (its roadmap's "Library rules" and rules 13–35, 2026-10-29), which grew out of real audit findings. The rule numbers there are given as *(uwb N)*. Rules about `no_std`, embedded targets, FiRa wire codes and Swift don't apply to Muster and were left out.

## Structure

1. **Dependencies point one way.** `muster-core` depends on no workspace crate and does no I/O. `muster-store`, `muster-api` and `muster-search` (the search index, [Search index](../search-index.md)) depend on `muster-core`. `musterd` depends on all three; the CLI (`muster`) depends on `muster-core` and `muster-api`, never on `muster-store`, so the binary it ships doesn't link the store or SurrealDB. Its tests may reach the store through one dev-dependency, `muster-testkit`, which depends on `muster-store`, to run against T0's in-memory `MemStore` ([roadmap](../roadmap.md#phase-1-server-and-cli-core)). `muster-ui` depends on the CLI's library (`muster`) for its client and config, and so on the same two, never on `muster-store`. In the normal graph (`[dependencies]` and `[build-dependencies]`) only `musterd` and `muster-testkit` depend on `muster-store`, and `muster-testkit` is only ever a dev-dependency. The test that holds what `muster-ui` reads against a real server (`crates/muster-ui/tests/musterd.rs`) takes `musterd`, `muster-store` and `muster-testkit` as dev-dependencies, outside the normal graph. Only `muster-store` names the `surrealdb` crate ([ADR 0001](../decisions/0001-build-own-tracker-on-surrealdb.md), N8). *(uwb 1)*
2. **Lints are one workspace table.** `Cargo.toml` sets rustc `unsafe_code = "forbid"`, `missing_docs`, `unreachable_pub` and `missing_debug_implementations`, and clippy `pedantic`, `use_self`, `allow_attributes` and `allow_attributes_without_reason`; every crate has `[lints] workspace = true`. A lint is silenced in code with `#[expect(lint, reason = "...")]`, never `#[allow]`, so a suppression that stops firing is reported. Unlike uwb-positioning, the table is shared: Muster's crates ship together and are never moved out. *(uwb 7, 14)*
3. **Library crate roots** (`muster-core`, `muster-store`, `muster-api`) start with `#![doc = include_str!("../README.md")]`, so each README's example is a doctest. *(uwb 13)*
4. **No `unsafe`.** Forbidden in every crate. A need for it is a design discussion, not a local `expect`. *(uwb 19, stricter)*

## Types

5. **Identifiers are newtypes**, parsed once at the boundary: `TaskId`, `ProjectKey`, `TaskNumber`, `Machine`, `AgentId`, `ClaimToken`, `ClaimEpoch`, `IdempotencyKey`. A bare `String` or `u32` never crosses a crate's public API where one of these is meant. *(uwb 16, 33)*
6. **Misuse is a compile error.** *(uwb 18)*
    - `#[must_use]` on any value whose drop loses information: decisions, outcomes, builders, granted claims.
    - No `bool` parameters: use an enum (`ClaimMode::Fresh` / `TakeOverExpired`, not `takeover: bool`). Three-way states are enums.
    - Fields tied by an invariant are private or modelled in the type: a task's status and claim, an outcome and the closed status.
    - Public enums that will grow are `#[non_exhaustive]`.
7. **Rules live in `muster-core` as sans-IO functions.** The lifecycle, readiness, lease renewal, the reaper's decision and the notifier's batching are pure functions: facts and `now` in, a decision out, tested without a database. `musterd` and the store only fetch the facts and apply the decision in one transaction. Core never reads a clock. *(uwb 18, 32)*
8. **Time.** Instants are `jiff::Timestamp`, durations `jiff::SignedDuration`. Every timestamp that matters comes from `musterd`'s clock ([Concurrency](../concurrency.md)); clients never send one that is trusted. The one exception is a task's `created_at` and `updated_at`, which the database's clock sets (`VALUE time::now()` in the schema; [Data model](../data-model.md)), as the `Store` trait's "Whose clock" records; `MemStore`'s clock stands in for it. Both clocks are the one PC's.
9. **Closed string sets are strict serde enums.** Status, kind, outcome, link kind, note kind, event verb: an unknown value is an error. `#[serde(other)]` only for a set another party owns. *(uwb 30)*
10. **No sentinels for none.** Absence is an `Option` or a variant, never `0`, `""`, `u32::MAX` or a far-future time. *(uwb 31)*
11. **No narrowing `as`.** Use `T::try_from(x)` with an error, `From` to widen. A failed conversion is never papered over with a substitute value; saturation only where it is the specified meaning, through a named helper. *(uwb 17)*
12. **One name per concept.** One public type name per concept across the workspace, and never a dependency's type name for a different thing (no `Transaction`, `Record` or `Response` of our own beside surrealdb's or axum's). *(uwb 16, 34)*

## Errors

13. **Errors carry meaning, not text.** *(uwb 15)*
    - Library errors implement `core::error::Error` (with `thiserror`). Public error enums are `#[non_exhaustive]`.
    - Variants carry meaning, never free text: no `Invalid(String)` reason. A structural error is an enum of the rules a value breaks, so callers and tests match on it. Fields holding data (an id, a name) are fine.
    - A wrapped error keeps its source (`#[source]`, or `#[error(transparent)]` for a pure forward), never flattened into a string.
    - `Display` is lowercase, has no trailing punctuation and doesn't repeat its source.
    - A library error says what went wrong, never which command fixes it. The CLI adds that, and binaries use `anyhow`'s `.context()`.
14. **One place maps errors to exit codes and HTTP statuses:** `muster_core::ExitCode` and its mapping in `muster-api`. The CLI's exit codes are part of the contract ([CLI and API](../cli-and-api.md)).

## Async and I/O

15. **Async traits.** A trait whose methods return `impl Future<Output = T> + Send` is implemented with `async fn`, so work runs when the future is polled. The CLI is synchronous (`ureq`), owns no runtime and starts in under 20 ms (N9). *(uwb 20)*
16. **Command lines and text.** Ids appear in their human form (`uwb-17`, `mac:w-build-3`); durations take humantime text (`15m`) and are named for what they bound (`--lease`, `--timeout`), not their unit. A value has one spelling. *(uwb 21)*

## Tests

17. **Tests prove what they claim.** A negative test asserts that the stimulus arrived and was judged bad; "nothing happened" alone never passes. A race test asserts that the contenders really overlapped (each reached its commit) before asserting one winner. *(uwb 22)* **Real time proves nothing on a loaded machine**, which only ever makes a test slower: "at once" or "not at the next poll" is shown by order (what had and hadn't happened by then), by a stopped clock (`tokio::time::pause`, or the notifier tests' `StoppedClock`), or by a wrong path that takes minutes where the right one takes none. A limit on real time in a test ends a hang, a minute or more, and proves nothing else: a wrong path that ends inside it still passes, so a test of an interval or a deadline needs one of those three as well; where the time is the requirement itself (N9's 20 ms), the fastest of many tries is judged.
18. **Claims are tested at their edges.** N1 (no double claims) is tested at maximum contention, with the shortest lease, at the expiry instant (`lease_until == now`), and across a release in between. Average cases hide the bugs. *(uwb 27)*
19. **Goldens have one writer.** `openapi.yaml` and the CLI's `--json` outputs are golden files written by one generator and checked byte for byte; `rex-agent`'s tests parse the same goldens, so a renamed field fails a test on both sides. *(uwb 25, 35)*

## Commits

20. **One concern per commit**, in the form `feat(core): ...`, `fix(store): ...`, `test(musterd): ...`, `docs: ...`. Docs go in their own commit; a schema migration goes in its own commit. Bodies say what changed and why. **No AI attribution** in commits or PRs. *(uwb 11)*
21. **No personal or setup details** in code, tests, goldens, fixtures, commits or pull requests. A host, a user, an address or a home path in one is [a placeholder](privacy.md#placeholders).

## Checks

CI runs these on every pull request that changes anything Rust reads ([which paths](pull-requests.md#what-a-pull-request-without-rust-runs)), the tests through cargo-nextest and then `cargo test --doc` ([the test step](pull-requests.md#the-test-step)). On the Mac, run only `cargo fmt --all --check` and targeted `-p` tests of what you changed, under `mac-cargo-lock`; heavier work that CI can't do runs on the PC ([What runs where](pull-requests.md#what-runs-where)).

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
```

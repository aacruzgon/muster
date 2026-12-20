# Verus formal verification trial on Muster's lease rules

Trial of [Verus](https://github.com/verus-lang/verus) (SMT-based formal verification for Rust, backed by Z3) on Muster's lease decision functions ([`crates/muster-core/src/lease.rs`](../../crates/muster-core/src/lease.rs) and [`crates/muster-core/src/readiness.rs`](../../crates/muster-core/src/readiness.rs)), conducted on 2026-12-20 on macOS 27.2.1 (arm64) against `muster-core` without modifying any existing crate.

## Decision (2026-12-20)

**Dropped the trial crate (`crates/muster-verified`) and restored `Cargo.lock`; kept this report.** Do not adopt Verus into `muster-core`, and do not add a Verus job to CI.

Verus proved all four target lease properties cleanly (`137 verified, 0 errors`) for the trial's Verus port, and property-based equivalence tests found no disagreement between that port and `muster-core`. Adopting Verus into `muster-core` or maintaining a parallel mirror crate is still a poor trade for Muster today:

1. **The runtime boundary tax is high for ~600 lines of simple pure Rust.** `muster-core` uses `jiff::Timestamp` (nanosecond precision), `jiff::SignedDuration`, `String`-backed `AgentId` and `ClaimToken`, and `serde`. Calling `muster-verified` from `muster-core` would require translating every call across opaque integer IDs (requiring per-call interning or collision assumptions) and converting timestamps (either widening to `i128` nanoseconds or truncating sub-millisecond timestamps to `i64` milliseconds).
2. **Dual-toolchain and pre-release pin churn.** Verus `release/0.2026.12.13.c2ee748` pins Rust `1.100.1` and `vstd = "=0.0.0-2026-12-13-1030"`, while Muster pins Rust `1.99.1` ([`rust-toolchain.toml`](../../rust-toolchain.toml)). Every Verus upgrade tracks a new pinned `rustc` and pre-release `vstd` stamp, and sharing `target/` across the two toolchains invalidates Cargo caches unless Verus runs with a separate `--target-dir`.
3. **Muster's real risk surface is outside Verus's reach.** The pure lease functions in `muster-core` are already small, straightforward, property-tested, and covered by `nightly.yml`'s weekly `cargo-mutants` shard. The subtle bugs Muster actually faces live in SurrealQL queries, snapshot-isolation write-skew `rev` bumps, async reaper/notifier coordination, and SurrealDB SDK session handling — none of which Verus can verify.

**Alternative considered (keep as a side check):** `crates/muster-verified` could have been kept as a side check: [`tests/equivalence.rs`](https://github.com/aacruzgon/muster/blob/1fdb3470f41c124e844680df6a8222bcd451143e/crates/muster-verified/tests/equivalence.rs) ran in normal `cargo test` (catching any drift in `muster-core` immediately), `cargo deny` passed with zero exceptions, and direct `verus --crate-type=lib crates/muster-verified/src/lib.rs` verified all 137 items in 1.54 s using the prebuilt `vstd.vir`. Revisit Verus only if a future state machine — such as [ADR 0010](../decisions/0010-procedures.md)'s procedure step-graph evaluator — grows complex enough that exhaustive and property testing leave real blind spots.

### Re-running the archived trial crate

The trial crate and its proptest equivalence suite remain in git history at commit [`1fdb3470`](https://github.com/aacruzgon/muster/commit/1fdb3470f41c124e844680df6a8222bcd451143e) (preserved through the merge of this pull request). First install Verus `0.2026.12.13.c2ee748` and Rust `1.100.1` and put both on `PATH` (see [Install steps](#install-steps)), then check out a detached worktree and run under `mac-cargo-lock` on the Mac:

```sh
git worktree add --detach /tmp/muster-verus-trial 1fdb3470f41c124e844680df6a8222bcd451143e
cd /tmp/muster-verus-trial
PATH="$HOME/.local/share/verus/0.2026.12.13.c2ee748:$HOME/.cargo/bin:$PATH" \
  ~/.local/bin/mac-cargo-lock cargo verus verify -p muster-verified
PATH="$HOME/.cargo/bin:$PATH" \
  ~/.local/bin/mac-cargo-lock cargo test -p muster-verified --locked
```

Remove the worktree afterwards with `git worktree remove /tmp/muster-verus-trial`.

## Install steps

Pinned release tested: `release/0.2026.12.13.c2ee748` (commit `c2ee7483d80a0141c54b29955b53c1b4f8774bf6`, bundled Z3 4.16.0, required Rust toolchain `1.100.1`, matching crate `vstd = "=0.0.0-2026-12-13-1030"`).

### macOS (arm64)

Confirmed working on macOS 27.2.1 (`arm64`) using the release's `arm64-macos` asset (no `sudo`, no Homebrew):

```sh
VERUS_VER="0.2026.12.13.c2ee748"
VERUS_SHA256="cd4dadc450ecead8bc9b52a7e14f8da43d9d38d4fc57f157a23fc06a08afa6e3"
VERUS_DIR="$HOME/.local/share/verus/$VERUS_VER"

gh release download "release/$VERUS_VER" --repo verus-lang/verus \
  --pattern "verus-$VERUS_VER-arm64-macos.zip" --dir /tmp --clobber
echo "$VERUS_SHA256  /tmp/verus-$VERUS_VER-arm64-macos.zip" | shasum -a 256 -c -

mkdir -p "$VERUS_DIR"
unzip -q -o "/tmp/verus-$VERUS_VER-arm64-macos.zip" -d /tmp/verus-extract
cp -Rp /tmp/verus-extract/verus-arm64-macos/. "$VERUS_DIR/"
rm -rf /tmp/verus-extract "/tmp/verus-$VERUS_VER-arm64-macos.zip"

# Removes com.apple.quarantine only from binaries inside $VERUS_DIR.
bash "$VERUS_DIR/macos_allow_gatekeeper.sh"

# Install the exact Rust toolchain Verus links against.
"$HOME/.cargo/bin/rustup" toolchain install 1.100.1-aarch64-apple-darwin

# Verify installation.
PATH="$VERUS_DIR:$HOME/.cargo/bin:$PATH" verus --version
```

The archive contains `verus`, `cargo-verus`, `rust_verify`, `z3`, `vstd.vir`, `libvstd.rlib`, `libverus_builtin.rlib`, the proc-macro dylibs, `version.json`, and `macos_allow_gatekeeper.sh`.

> **macOS PATH note:** Put `$HOME/.cargo/bin` ahead of `/opt/homebrew/bin` so Cargo honors `rust-toolchain.toml` (`1.99.1`) for normal builds instead of picking up Homebrew's `cargo`. `cargo-verus` overrides `RUSTUP_TOOLCHAIN` internally to `1.100.1-aarch64-apple-darwin` when invoked.

### Debian (x86\_64) and CI

The same release ships a prebuilt Linux x86\_64 archive, suitable for the Debian PC and self-hosted CI runners (matching the checksum-verified install pattern in [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml)):

```sh
VERUS_VER="0.2026.12.13.c2ee748"
VERUS_SHA256="89abcab3d7c28414c3f6b8a438e67a5d1f45d4432e67a6f565130be60d76e865"
VERUS_DIR="$HOME/.local/share/verus/$VERUS_VER"

curl -fsSL --retry 5 --retry-all-errors -o /tmp/verus.zip \
  "https://github.com/verus-lang/verus/releases/download/release/$VERUS_VER/verus-$VERUS_VER-x86-linux.zip"
echo "$VERUS_SHA256  /tmp/verus.zip" | sha256sum --check --strict

mkdir -p "$VERUS_DIR"
unzip -q -o /tmp/verus.zip -d /tmp/verus-extract
cp -Rp /tmp/verus-extract/verus-x86-linux/. "$VERUS_DIR/"
rm -rf /tmp/verus-extract /tmp/verus.zip

rustup toolchain install 1.100.1-x86_64-unknown-linux-gnu --profile minimal
PATH="$VERUS_DIR:$HOME/.cargo/bin:$PATH" verus --version
```

If added to CI later, run Verus in its own `--target-dir` (separate from the `1.99.1` workspace build folder) or run `verus --crate-type=lib crates/muster-verified/src/lib.rs` directly against the bundled `vstd.vir` (see [Verification time](#verification-time)).

## What was proved and what was assumed

### Target functions ported

All five requested lease rules (plus their supporting pure functions) were ported into `verus! { }` in `crates/muster-verified` (preserved at commit [`1fdb3470`](https://github.com/aacruzgon/muster/tree/1fdb3470f41c124e844680df6a8222bcd451143e/crates/muster-verified)):

- [`types.rs`](https://github.com/aacruzgon/muster/blob/1fdb3470f41c124e844680df6a8222bcd451143e/crates/muster-verified/src/types.rs): opaque `AgentId(u64)`, `ClaimToken(u64)`, `ClaimEpoch(u32)`, `TimestampMs(i64)`, `DurationMs(i64)`, `Status`, `TaskKind`, `Outcome`, `ClaimMode`, `Action`, `RuleViolation`, `Claim`, `LastClaim`, `TaskSnapshot`, and `transition`.
- [`readiness.rs`](https://github.com/aacruzgon/muster/blob/1fdb3470f41c124e844680df6a8222bcd451143e/crates/muster-verified/src/readiness.rs): `ReadinessFacts`, `NotReady`, `Readiness`, and `assess` (loop-invariant proof of blocker count).
- [`lease.rs`](https://github.com/aacruzgon/muster/blob/1fdb3470f41c124e844680df6a8222bcd451143e/crates/muster-verified/src/lease.rs): `check_holder`, `decide_renewal`, `decide_holder_action`, `decide_claim`, `decide_expiry`, and `decide_expire_all`.
- [`proofs.rs`](https://github.com/aacruzgon/muster/blob/1fdb3470f41c124e844680df6a8222bcd451143e/crates/muster-verified/src/proofs.rs): multi-step relational proof lemmas (`#[cfg(verus_only)]`).

Every executable function in the port proved exact equality with a pure `open spec fn` mirror (`ensures out == spec_...(...)`), so all multi-step lemmas proved over the spec functions held directly for the port's executable Rust code.

### Properties proved

Verus proved all four requested properties for the trial's Verus port (`u64` IDs/tokens, `i64` milliseconds); agreement between that port and `muster-core` was checked by tests (8 proptests × 512 cases plus 1 deterministic boundary test, finding no discrepancies), not proved:

| Property | Where proved (in the port) | What is established |
| --- | --- | --- |
| 1. Claim never granted while another agent's lease is live | `decide_claim` `ensures`; `lemma_claim_never_granted_while_another_lease_live`; `lemma_take_only_when_unheld_or_other_expired` | Given `facts.well_formed()` (`(status == InProgress) == claim.is_some()`), whenever `claim == Some(c)` with `c.agent != claimant` and `now < c.lease_until`, `decide_claim` always returns `Refuse(NotReady::Claimed { lease_until: c.lease_until })`. `Take` only occurs on `Open` (fresh) or `InProgress` with an *expired* lease held by another agent. |
| 2. Renewal never moves `lease_until` earlier, and only the holder with the current token renews | `decide_renewal` `ensures`; `lemma_renewal_monotonic_and_holder_only`; `lemma_wrong_token_cannot_renew_held_task` | Every `Extend { until }` requires `task.claim == Some(c)` with `c.token == token`, `until >= c.lease_until`, and `until >= now + policy.lease` (even if `policy.lease` is short or non-positive). Every `Revive { until, last_claim }` requires `claim.is_none()`, `last_claim.is_none()` afterwards, `readiness == Ready(_)`, and `task.last_claim == Some(l)` with `l.token == token`, `l.ended == Expired`, and `l.epoch == task.claim_epoch`. Any wrong token on a held task gets `Lost(HeldByAnother)`. |
| 3. Stale or wrong token is always refused (holder actions, renewal, close) | `lemma_stale_or_wrong_token_always_refused`; `lemma_expired_unclaimable_refused_for_renew_close_block`; `lemma_released_or_forced_token_is_dead_forever`; `lemma_takeover_invalidates_old_token` | Whenever `token_is_stale_or_wrong(token, task)` (wrong live token, released `last_claim`, mismatched `last_claim` token or epoch, or no claim/last claim), `check_holder` returns `Lost(_)`, `decide_renewal` returns `Lost(_)`, and `decide_holder_action` returns `Err(HolderRefusal::LeaseLost(_))` for **every** `HolderAction` (`Renew`, `Release`, `Close(_)`, `Block`) — never `Ok` and never `Rule`. Multi-step lemmas also prove that releasing, closing/blocking, `--force` (even after unblock/reopen), or a takeover with a new token and higher epoch permanently invalidates the old token. When an expired claim's task is `NotReady`, renewal, close, and block are refused with `LeaseLost` (only `Release` is still allowed, by design in [lifecycle](../lifecycle.md), to kill the expired token). |
| 4. Expiry only fires when the lease has passed, and never ends a renewed or replaced claim | `decide_expiry` `ensures`; `lemma_expiry_only_when_lease_passed`; `lemma_expiry_never_ends_renewed_claim`; `lemma_expiry_never_ends_replaced_or_ended_claim` | `decide_expiry(task, now)` returns `Expire { to: Open, holder: c.agent, last_claim: LastClaim::of(c, Expired) }` **if and only if** `task.status == InProgress`, `task.claim == Some(c)`, and `now >= c.lease_until`; otherwise it returns `Keep`. Multi-step lemmas prove `decide_expiry` returns `Keep` after any `Extend`/`Revive` reaching strictly past `now_reaper`, after any claim-ending action (`claim == None`), and after replacement by any new claim whose lease is live at `now_reaper`. |

### Explicit assumptions and subtleties surfaced by Verus

- **Zero `external_body`, zero `assume_specification`, zero `admit()` / `assume()`** anywhere in the trial crate.
- **Preconditions made explicit by Verus** (verdicts checked against `origin/main` at commit `4f16fa41`):
  1. **`ReadinessFacts::well_formed()`:** In `muster-core`, `ReadinessFacts` exposes `status` and `claim` as independent public fields, and `assess` matches `(Status::Open, _) => ClaimMode::Fresh` without inspecting `claim`. Property 1 therefore requires `facts.well_formed()` (`(status == InProgress) == claim.is_some()`). **Verdict on `origin/main` — not reachable:** `TaskState` is a single enum tying status and claim together ([`task.rs`](../../crates/muster-core/src/task.rs), `TaskState`, lines 243–272), `TryFrom<TaskRecord> for Task` rejects status/claim mismatches with `InvariantViolation::StatusAndClaim` ([`task.rs`](../../crates/muster-core/src/task.rs), lines 655–669), and the store loads and writes the task inside one transaction.
  2. **Timestamp arithmetic bounds:** `decide_renewal` requires `i64::MIN <= now.0 + policy.lease.0 <= i64::MAX`. **Verdict on `origin/main` — not reachable:** `Lease::new` bounds durations to 1 s–24 h ([`lease.rs`](../../crates/muster-core/src/lease.rs), `Lease::MIN`..`Lease::new`, lines 72–88) and `now` comes from `musterd`'s clock. Worth noting as an implementation asymmetry: the claim take path computes the lease end with the checked helper `later` ([`claim.rs`](../../crates/muster-store/src/claim.rs), lines 773–776, called at line 398), whereas `decide_renewal` uses unchecked `+` ([`lease.rs`](../../crates/muster-core/src/lease.rs), line 265).
  3. **Expiry without an epoch pin:** `decide_expiry(task, now)` inspects the current claim's `lease_until` rather than pinning an expected epoch from an earlier reaper scan. If claim A expired and was replaced by claim B whose *own* short lease also passed before `now`, `decide_expiry` expires claim B (naming B's agent and epoch); as long as B's lease is live (`now < B.lease_until`), `decide_expiry` returns `Keep`. **Verdict on `origin/main` — by design, safe:** `expire_leases` reads, decides, and writes inside one per-task transaction ([`claim.rs`](../../crates/muster-store/src/claim.rs), `expire_leases`, lines 260–303; per-task transaction at lines 276–288), and a replacement claim that is already past its own `lease_until` really has expired.
  4. **Trusted representation boundary:** The proofs operated on `u64` opaque IDs/tokens and `i64` Unix milliseconds rather than `String` and `jiff::Timestamp`. Agreement with `muster-core` was tested, not proved, by [`tests/equivalence.rs`](https://github.com/aacruzgon/muster/blob/1fdb3470f41c124e844680df6a8222bcd451143e/crates/muster-verified/tests/equivalence.rs) (8 proptests × 512 cases = 4,096 random cases plus deterministic boundary tests at `lease_until - 1 ms`, `lease_until`, and `lease_until + 1 ms`). Note that `jiff::Timestamp` has nanosecond resolution, so a real integration would need `i128` nanoseconds rather than `i64` milliseconds to avoid truncation.

## Measurements

### Code lines vs proof lines

Non-blank, non-comment lines in `crates/muster-verified/src/` (at commit `1fdb3470`) compared with the corresponding non-test code in `muster-core`:

| File | Exec lines | Spec + proof lines | Total non-comment lines |
| --- | ---: | ---: | ---: |
| `crates/muster-verified/src/lib.rs` | 14 | 19 | 33 |
| `crates/muster-verified/src/types.rs` | 159 | 79 | 238 |
| `crates/muster-verified/src/readiness.rs` | 87 | 89 | 176 |
| `crates/muster-verified/src/lease.rs` | 386 | 291 | 677 |
| `crates/muster-verified/src/proofs.rs` | 0 | 433 | 433 |
| **Total `muster-verified` (`src/`)** | **646** | **911** | **1,557** |

- **Proof-to-code ratio:** 1.41× overall (`911 / 646`), or 0.74× (`478 / 646`) for inline specs and function contracts without the standalone multi-step lemmas in `proofs.rs`.
- **Reference size in `muster-core` (non-test, non-comment):** `lease.rs` (431) + `readiness.rs` (89) + `lifecycle.rs` (88) = 608 lines.
- **Equivalence test suite (`tests/equivalence.rs`):** 915 total lines (converters, proptest strategies, 8 property tests, and 1 boundary test).

### Verification time

Measured on the Mac (Apple Silicon, arm64) with `mac-cargo-lock` (`CARGO_BUILD_JOBS=6`) using a clean `--target-dir` for cold runs:

| Command | Mode | Wall time | Cargo / Verus reported time | Obligations verified |
| --- | --- | ---: | ---: | --- |
| `cargo verus verify -p muster-verified` | Cold (fresh target dir) | 29.94 s | 25.70 s | 2,408 (`vstd`) + 137 (`muster-verified`) |
| `cargo verus verify -p muster-verified` | Warm (no-op re-run) | 25.61 s | 20.46 s | 2,408 (`vstd`) + 137 (`muster-verified`) |
| `cargo verus verify -p muster-verified` | Warm (`touch lease.rs`) | 22.33 s | 19.94 s | 2,408 (`vstd`) + 137 (`muster-verified`) |
| `cargo verus focus -p muster-verified` | Cold (fresh target dir) | 24.57 s | 16.86 s | 137 (`muster-verified`) |
| `cargo verus focus -p muster-verified` | Warm (`touch lease.rs`) | 18.52 s | 15.36 s | 137 (`muster-verified`) |
| `verus --crate-type=lib crates/muster-verified/src/lib.rs --time` | Direct (uses prebuilt `vstd.vir`) | **1.54 s** | 1.40 s (SMT: **0.22 s**) | 137 (`muster-verified`) |

**Key finding:** `cargo verus verify` re-verifies all 2,408 obligations of `vstd` from crates.io source on every invocation (~20–25 s even warm). `cargo verus focus` skips verifying `vstd`'s proofs but still compiles `vstd` to VIR (~15 s warm). Invoking `verus` directly against the release's prebuilt `vstd.vir` verifies `muster-verified` in 1.54 s (only 221 ms in Z3).

### Checks under both toolchains (at commit `1fdb3470`)

All checks below passed locally on the Mac against the trial crate before it was dropped (in CI on `1fdb3470`, `deny`, `links`, and `openapi` passed while `check` was cancelled when the drop commit was pushed):

- Verus toolchain (`1.100.1-aarch64-apple-darwin`): `cargo verus verify -p muster-verified` → `verification results:: 137 verified, 0 errors` (plus `vstd`'s `2408 verified, 0 errors`).
- Muster toolchain (`1.99.1-aarch64-apple-darwin`):
  - `mac-cargo-lock cargo build --workspace` → pass
  - `mac-cargo-lock cargo test -p muster-verified --locked` → 9/9 tests pass (8 proptests × 512 cases + deterministic boundary test)
  - `mac-cargo-lock cargo clippy -p muster-verified --all-targets --locked -- -D warnings` → pass (0 warnings)
  - `cargo fmt --all --check` → pass
  - `RUSTDOCFLAGS="-D warnings" mac-cargo-lock cargo doc -p muster-verified --no-deps --locked` → pass
  - `cargo deny check` → `advisories ok, bans ok, licenses ok, sources ok` (added 8 MIT-licensed crates to `Cargo.lock`: `vstd`, `verus_builtin`, `verus_builtin_macros`, `verus_state_machines_macros`, `verus_syn`, `verus_prettyplease`, `synstructure`, `convert_case`; zero `deny.toml` exceptions needed).

## Friction points

1. **Edition 2024 vs `verus_syn` and `clippy::pedantic`:**
   - Setting `edition.workspace = true` (Rust 2024) works in Verus, and lifetime elision (`impl ReadinessFacts<'_>`) works.
   - However, Verus rejects Rust 2024 **let-chains** (`if let Some(x) = opt && cond`) with `error: Verus does not currently support 'let' expressions in conditions`. Meanwhile, Rust 1.99's `clippy::collapsible_if` (under `-D warnings`) demands collapsing nested `if let` + `if` into a let-chain. The clean workaround that satisfies both is a guarded `match` (`match opt { Some(x) if cond => ..., _ => {} }`).
   - Explicit `match` on `Option` triggers `clippy::manual_map`, whereas `Option::map` with a closure requires extra closure specs in Verus; one `#[expect(clippy::manual_map, reason = "...")]` was needed.
2. **Toolchain mismatch (`1.99.1` vs `1.100.1`):**
   - Verus requires an exact `rustc` (`1.100.1`) that differs from Muster's pinned `1.99.1`, and `vstd` is pinned to a date-stamped pre-release (`=0.0.0-2026-12-13-1030`). Every Verus bump requires updating both the installed binary/toolchain and `Cargo.toml`/`Cargo.lock` in lockstep.
   - Running `cargo verus` against the default `target/` directory shares it with `1.99.1` builds unless `--target-dir` is set.
3. **`jiff`, `String`, `serde`, and derived `PartialEq`:**
   - Third-party types (`jiff::Timestamp`, `jiff::SignedDuration`, `serde`) cannot be verified directly without writing `assume_specification` shims, so code inside `verus!` stays on plain integers and small `Copy` structs.
   - Inside `verus!`, `#[derive(PartialEq, Eq)]` is opaque to Z3 unless you also declare structural equality specs (`Structural` / `PartialEqSpec`) or compare primitive `.0` fields and match enum variants directly. The failure mode is a generic `postcondition not satisfied` at the return site rather than a message mentioning uninterpreted `PartialEq::eq`, which takes experience to recognize.
4. **Workspace lints and `rustfmt`:**
   - `verus!` auto-generates spec accessor methods on `pub enum` without doc comments, firing workspace `missing_docs` (silenced under `verus_only` via `#![cfg_attr(verus_only, expect(missing_docs, ...))]`).
   - `HolderDecision` has `last_claim: Option<LastClaim>` on two variants and `last_claim: LastClaim` on two others (mirroring `muster_core::HolderDecision`), which emits a Verus-only `inconsistent_fields` warning that cannot be silenced cleanly without violating Muster's `allow_attributes = "warn"` lint ([`rust-style.md`](../development/rust-style.md)).
   - Keeping `[lints] workspace = true` required a 3-line `build.rs` emitting `cargo::rustc-check-cfg=cfg(verus_only)` so `unexpected_cfgs` stays clean without editing the root `Cargo.toml`.
   - `rustfmt` skips everything inside `verus! { ... }` macro blocks; formatting proof code would require a separate `cargo verus fmt` check.
5. **Diagnostics and quantifier triggers:**
   - Quantifiers inside `ensures` without an obvious SMT trigger fail with `could not automatically infer triggers` (easily resolved by lifting universally quantified variables into lemma parameters, or adding `#[trigger]`). Verus also prints verbose "automatically chose triggers" notes by default unless `--triggers-mode silent` is passed.

## What Verus cannot cover

Verus only verifies synchronous, pure Rust logic inside `verus!`. In Muster, the hardest correctness guarantees live outside `muster-core`:

- **SurrealQL queries and transaction boundaries (`crates/muster-store`):** Whether [`claim.rs`](../../crates/muster-store/src/claim.rs) actually binds `$claim_token`, checks `.check()` on every statement, cancels on any error, bumps `rev` on every dependant/child/counter to prevent snapshot-isolation write skew ([Concurrency](../concurrency.md#leases)), and writes the `last_claim` that `muster-core` returned.
- **SurrealDB engine semantics:** Commit-time conflict detection, SurrealKV visibility lag, `SHOW CHANGES` reply-size limits, and token session expiration/renewal.
- **Async orchestration and I/O (`crates/musterd`):** The periodic reaper loop ([`reaper.rs`](../../crates/musterd/src/reaper.rs)), change-feed notifier cursor tracking, HTTP request timeouts, idempotency-key replay, and wall-clock monotonicity guards.
- **End-to-end client/launcher behavior:** `muster` CLI retry behavior, `rex-agent` lease renewal hooks, and multi-machine peer checks.

Those layers still depend on Muster's existing real-SurrealDB race tests, fault-proxy tests, and weekly mutation-test shards.

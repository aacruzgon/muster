# Audit procedure

Every change of substance is audited by an agent that didn't write it, before it merges. Audits run as `rex-agent` workers, usually the `deep` role (Opus, high effort), each in its own worktree. **Auditors are always Claude workers, never Codex or agy workers.** The procedure is adapted from the crate audits in `uwb-positioning` (2026-10-26 onward), which caught real bugs that the author's own checks had passed.

## Code audits

The brief names the scope (`git diff main...<branch>`), the working copy, the docs that specify the change, and the author's report. The auditor:

1. **Trusts nothing it hasn't checked.** Not the README, comments, test names, the author's report or earlier audits. It derives what the code should do from the docs in `docs/` and the ADRs, then compares.
2. **Checks every result** and records it. It reads CI's results for the head it audits, which cover the four commands in [Rust house style](rust-style.md#checks). On the Mac it runs only `cargo fmt` and targeted tests of what changed under `mac-cargo-lock`, with the concurrency tests for anything touching claims, leases or links ([Testing](../testing.md)). When the audit needs heavier work that CI can't do, such as a migration on a copy of real data or a load run, it runs it on the PC, on scratch ports and directories, at low priority, never against the live server ([What runs where](pull-requests.md#what-runs-where)).
3. **Reads every changed line** for:
    - correctness against the docs: the lifecycle table, the claim steps, the write-skew rules, renewal after expiry, the exit codes;
    - time: whose clock, boundary instants (`lease_until == now`), durations vs instants;
    - transactions: does every rule's write touch the record that makes conflicting transactions conflict ([Concurrency](../concurrency.md))?
    - panics: indexing, `unwrap`, `expect` on input, overflow;
    - API soundness: invalid input rejected with a typed error, never silent garbage;
    - the [house style](rust-style.md), rule by rule.
4. **Checks the tests.** Do they test what their names say? Are the bounds tight enough to catch a real bug? Does a race test prove that the race happened (rule 17)?
5. **Writes new tests** for what is uncovered: edge cases, adversarial inputs, and a property test with a fixed seed where a rule holds for all inputs.
6. **Mutation-tests by hand.** Break a key line (flip a comparison, drop an epoch bump, skip a `rev` write), confirm a test fails, restore.
7. **Fixes clear-cut bugs** on its own branch, each with a test that fails before and passes after. Judgment calls (design, API shape, tuning) are listed for the user, not changed.
8. **Commits by concern** ([house style rule 20](rust-style.md#commits)): `fix(<crate>): ...`, `test(<crate>): ...`, pushed to the pull request's branch. It doesn't merge, push to `main` or touch other crates' code beyond its scope.
9. **Reports on the pull request** and sets the `audit` status on the head it audited: `success` if no must-fix finding remains, `failure` otherwise ([pull requests and CI](pull-requests.md#the-audit-status)). Any later push needs a re-audit. Only the auditor sets the status, never the orchestrator, which merges by [the merge rule](pull-requests.md#the-merge-rule).

## Doc audits

For changes to `docs/` alone, or before a phase starts. The auditor checks:

- **Consistency across documents.** The same rule stated the same way everywhere: statuses, transitions, exit codes, paths, ports, users, counts, which machine runs what.
- **Docs against the ADRs.** A decision record and the docs that follow from it agree; a doc that contradicts an accepted ADR is a finding against the doc, unless the ADR is wrong.
- **Docs against the code.** Type and variant names, commands and flags in the docs exist in the code with the same meaning.
- **External claims.** SurrealDB, systemd, Tailscale, launchd, OpenAPI or crate behaviour is checked against primary sources (release notes, source code at the pinned tag, official docs). Each claim is reported as verified, contradicted or unverifiable.
- **Gaps** a builder would have to guess at.

Doc auditors don't edit the docs; they report. The orchestrator applies the findings.

## Rules for every audit

- Read-only unless the brief says to fix on a branch. Never touch the live database on the PC.
- Don't rename the Rex session, never `pkill` or `killall`.
- No Rex workers (`rex-agent spawn`) and no workflows. One subagent at a time is allowed, for example to read documentation or search widely. The `rex-agent` hooks enforce both.
- No AI attribution in commits.

## Report

The final message, under about 900 words:

- a findings table: `file:line`, severity (**must-fix**, **should-fix** or **note**), what is wrong and why, and fixed or left;
- the checks before and after;
- the new tests and what they caught;
- the judgment calls for the user;
- which claims in the docs hold, and which external claims were verified;
- the branch and commit hashes, if any.

A fix round gets a short re-audit: rerun each finding's reproduction against the fixed branch and say for each whether it is fixed, partly fixed or not fixed.

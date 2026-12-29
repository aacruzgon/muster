# 0011. CI results reach Muster as evidence from a reporter; a webhook is an optional second source

- **Status:** proposed on 2026-12-29. The user decided the two phases that day, and then where the reporter runs; the other choices listed under [Decisions for the user](../ci-events.md#decisions-for-the-user) wait for an answer. Nothing here is built
- **Date:** 2026-12-29

## Context

A run of the `pr` procedure waits at its `ci` step until somebody reports what GitHub says ([Procedures](../procedures.md#external-checks)). Today that is the orchestrator, which polls `gh pr checks`, and workers poll too. The gates and notices that should follow a result already exist. Only the reporter is missing, and [ADR 0010](0010-procedures.md) reserved its name, `muster report github`.

Two things changed since. GitHub's CLI can now wait for a pull request's events instead of polling (`gh event listen`, a preview). And the user pointed out that ADR 0010 was wrong to say a webhook would make `musterd` hold GitHub credentials: it needs only a shared secret, to verify signatures.

## Decision

[CI results as events](../ci-events.md) is the full design.

1. **Phase 1 is a client: `muster report github`.** One long-lived process per project, on the server's host, beside `musterd` and apart from it, with a fine-grained GitHub token that can only read this repository's pull requests and Actions. It watches the pull requests of live runs, reads GitHub after each event, and reports to the run as any client does: `step pass`, `step fail` or `step head`. `musterd` still never talks to GitHub.
2. **An event is only a reason to look.** The reporter never acts on what an event says. It reads the pull request's present state and judges that, so a lost, repeated or late event can't cause a wrong report. A slow sweep of every watched pull request finds what the events missed, so the preview can fail or go away and only speed is lost.
3. **The definition names the required checks,** in a new optional field of a `check` step, `checks`. `musterd` stores the names and gives them no meaning. A named check that hasn't reported is pending, never passed.
4. **The notices that exist carry the news.** `step` tells the orchestrator, and `sent_back` or `ready` starts the fix. One rule is added: a holder is also sent `step` when its run passes a `check` step.
5. **Phase 2 is optional, and only sketched: `muster-hook`,** a small process of its own that receives GitHub's webhooks and holds the webhook's secret, but neither a machine token nor GitHub credentials. The same reporter would read what it verified, as another source. `musterd` gets no new listener and no code about any forge. It needs [a full design](../ci-events.md#phase-2-the-webhook-a-sketch) before anybody builds it.

## Consequences

- An orchestrator that subscribes to `step` stops polling for CI, and a worker that passed `build` may stop, as the procedure meant.
- `musterd` changes in three small, additive ways: the `checks` field, the holder's `step` notice, and a doctor check that says when an expected reporter has gone quiet while a run waits for it. There is no migration. But once a definition names `checks`, `musterd` can't go back to a binary that doesn't know the field ([Deploying it, and going back](../ci-events.md#deploying-it-and-going-back)).
- A run whose definition names no `checks` is left to whoever reports today. Live runs pin their version, so the reporter takes over with the first run of the new version.
- Results are recorded while the Mac sleeps, since the reporter is where `musterd` is. Notices to the Mac's agents wait in their inboxes.
- The server's host holds one more credential. It is read-only and for one repository, and it expires, so somebody has to renew it.
- The reporter reads workflow runs and their jobs, because GitHub doesn't let a fine-grained token call the Checks API.
- Phase 2 would put one small process on the internet. That exposure is its real cost, and the reason that it is separate and optional.
- Muster still records what a reporter said, not the truth. GitHub's ruleset stays the gate that a merge can't pass around ([Security](../ci-events.md#security)).

## Alternatives considered

- **An inbound webhook in `musterd`.** It needs no credentials, but the server that holds every task would parse requests from the internet, and would learn one forge's format, against [ADR 0007](0007-muster-outside-this-setup.md)'s neutrality.
- **`musterd` polls GitHub.** On a private repository this does need credentials, and it puts forge code in the server.
- **The reporter on the Mac, with `gh`'s own sign-in.** It needs no new credential, and this record first recommended it. But results would wait while the Mac sleeps, and that sign-in can push and merge.
- **Only a poll, by one process.** The sweep alone would be correct, and simpler. Events make it prompt without asking GitHub every minute. The design keeps the poll as its base, so dropping the events later costs nothing.
- **Read the required checks from GitHub's ruleset.** `gh pr checks --required` leaves out a required check that hasn't reported, and exits 0. On 2026-12-29 it did so for a pull request whose `check-macos` was still to come. The ruleset also requires `audit`, which comes after `ci` in the run.
- **Name the checks in the reporter's own configuration.** Then a run's gate would depend on a file on one machine, not on the version it pinned.
- **A step of the CI workflow reports to Muster.** It would need a secret in GitHub Actions and a server that Actions can reach, and a branch could change what it reports.
- **A new notice kind for CI.** `step`, `sent_back` and `ready` already say each thing that somebody has to act on.

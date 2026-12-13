# 0008. Latency against N2 and N3, metrics for quiet failures, and `health` notices

- **Status:** accepted
- **Date:** 2026-11-26

## Context

`musterd` logs one JSON line per request and answers `/healthz` and `/readyz` (D1). `/metrics` and `muster doctor` were designed for O2, with a list of counters and a table of checks, but:

- **N2 and N3 were measured only at Gate 1 and in the load test.** Nothing said whether the running server still met them.
- **Several failures were silent.** A stalled notifier, a reaper that stopped, store calls hitting their deadline, a process near its memory share, or an export that stopped being made would show only when someone ran `muster doctor`, or not at all.
- **A check that failed told no one.** `muster doctor` answered when asked; nothing reported a failure on its own.

## Decision

Decided by the user on 2026-11-26. [Operations](../operations.md#health-and-observability) is the full description.

1. **Per-command latency histograms** in `/metrics`, measured in `musterd` around each request, with bucket edges at 50 ms and 100 ms. `muster doctor` warns when `ready`'s or `show`'s p95 over the last hour is above 50 ms (N2), or `claim`'s or `close`'s above 100 ms (N3). The server's number is a lower bound: N2's "from either machine" includes the network.
2. **Metrics for quiet failures,** each with a doctor check: the notifier's lag from a commit's versionstamp to its notice in the inbox, and how far its cursor is behind; unread inbox depth per agent, with its labels bounded; the reaper's last successful pass; store calls that hit the 2-second deadline; each process's memory against its N9 share; and the ages of the last export and of the last passed restore test.
3. **Alerting through notices.** A check that changes level becomes a `health` notice, a new subscriber kind with no task, delivered by the inbox and the push adapters like any notice ([Notices](../notices.md#health-notices)).
4. **Not added:** a Prometheus server or Grafana on the PC, since memory and disk there are already over-committed (`/metrics` stays the standard text format, so anyone can scrape it); and OpenTelemetry or distributed tracing, since with one server and one database the request ids in the logs answer the same questions.
5. **A UI is a Phase 4 open item** ([Roadmap](../roadmap.md#phase-4-scale-and-convenience)): first a native Rust graphical app drawing in a Rex pane through kitty graphics, after a spike; as the fallback an AppKit or SwiftUI app on the Mac beside Rex; and a web UI served by `musterd` only if other people need one.
6. **After the audit,** also decided on 2026-11-26:
   - **Restarts:** `muster doctor` warns when `musterd` or `muster-surreal` restarted itself within the hour, from systemd's `NRestarts` and `ExecMainStartTimestamp`, and names an out-of-memory kill from the journal ([Operations](../operations.md#restarts)). Under systemd only.
   - **Push failures:** a warn when over 10% of a webhook's pushes failed in the hour, with at least 10 pushes; `rex` targets aren't checked.
   - **The notifier's lag** isn't judged on fewer than 20 notices in the hour.
   - **No watchdog outside `musterd`** for now; it is revisited at Gate 3 ([Roadmap](../roadmap.md#phase-3-rex-agent-integration)). Revisited on 2026-12-12: the user added one, a timer on another machine that runs `muster doctor` ([Operations](../operations.md#the-watchdog)).

Where the user left a detail open, these were chosen, as the simplest consistent options:

- **The hour's p95 comes from a window in `musterd`:** a copy of every counter and histogram once a minute, kept 61 minutes, so `muster doctor` needn't read `/metrics` twice an hour apart. The threshold is judged exactly at the bucket edge; under 100 requests in the hour, a check doesn't judge.
- **The timer runs in `musterd`,** every 60 seconds, not as a systemd or launchd timer running `muster doctor`, so it works under any service manager or none ([ADR 0007](0007-muster-outside-this-setup.md)).
- **Warn and fail both send a notice,** on a change of level only, and recovery sends one. Levels are kept in memory, so a restart sends one notice for each check that isn't `ok`.
- **Who hears:** every agent whose subscription names `health` (`muster watch --notice health`), whatever the subscription's project, once per agent; `rex-agent spawn` doesn't subscribe the orchestrator, and `muster doctor` warns while nobody subscribes.

## Consequences

- F19, failures are reported and not only queryable, and N2 and N3 are measured live ([Requirements](../requirements.md)).
- `NoticeKind` gains `health`, and a notice's task becomes optional, with a health payload; K11, not yet built, declares it, and R4's `0003_notices.surql` defines it, so `/v1` has it when it ships at Gate 3. `notice_once` can't cover a notice with no task, and doesn't need to: the timer sends each change once ([Data model](../data-model.md#the-notices-migration)).
- `DoctorCheck` gains the new checks (K14), a growing set, so no client breaks.
- O2 builds the metrics, the hour window and the checks whose sources exist in Phase 2; O3, after R4, builds the notifier's and the inboxes' metrics and the health timer ([Roadmap](../roadmap.md#phase-3-rex-agent-integration)).
- A `musterd` that is down sends nothing; agents meet it as exit 6 within 3 seconds (N7), and `muster doctor` on the server's host names the cause. Since 2026-12-12 an opt-in [watchdog](../operations.md#the-watchdog) on another machine tells the user.

## Alternatives considered

- **`muster doctor` keeps no history and reads `/metrics` twice.** An hour's p95 would take an hour to answer.
- **A systemd or launchd timer running `muster doctor`.** One unit per service manager, and a machine token for the CLI on the server's host; `musterd` already has every number.
- **Fail only.** Most quiet failures are warns (latency, lag, deadline hits, unread inboxes), so they would stay quiet.
- **A notice on every pass while a check isn't `ok`.** Sixty notices an hour for one slow disk; a change of level says the same once.
- **A Prometheus server and Grafana beside Muster.** See above: the PC's memory is committed, and the text format lets them run anywhere else.

## Updates

- **2026-12-08** The user added p99 doctor checks for request latency and notifier lag. The notifier lag's p99 needs at least 100 notices in the hour; its p95 keeps the 20 above. [Operations](../operations.md#health-and-observability)

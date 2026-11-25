# Risks and open questions

The largest risk is the storage engine itself. SurrealKV became the only on-disk engine in 4.0's standard binary when RocksDB was removed (TiKV lives on as a separate `surreal-tikv` binary), so it has less mileage than the rest of the stack. Verified hourly exports and the narrow `Store` trait are the answer to it.

| Risk | Impact | Mitigation |
| --- | --- | --- |
| A SurrealKV bug corrupts the database | Lost or wrong task state | Exports checked by `restore-test` every hour; the nightly fault tests; restore runbook |
| A bug in `musterd` sends a schema statement: the editor role it signs in as can redefine or drop any table, `task` with its records included | The schema or every task lost or rewritten | No `DEFINE`, `ALTER` or `REMOVE` in the store's queries, checked by a test; the schema checked against the binary at startup and by `muster doctor`; database guards for tasks and events; the hourly export as the recovery ([Security](security.md#surrealdb-credentials)) |
| A SurrealDB release changes behaviour Muster relies on | Upgrade breaks claims or queries | Pinned versions; CI runs the suite on the newest release nightly; upgrades only by the procedure in [Versioning](versioning.md) |
| The PC is down for a long time | No agent can claim work | Manual fallback to the Mac from the last export ([Topology](topology.md)) |
| Mac sleep expires leases and work gets done twice | Wasted agent time | Old holders may revive an untaken expired lease; a worker told "lease lost" stops at once |
| A change becomes visible later than the notifier's overlap, or the PC's clock steps forward by more than it | A notice is never sent (the task state is unaffected) | The 5-second overlap is about nine times the worst lateness P0.4 saw; R4 measures it on the PC's disk; `muster ready` is the source of truth ([ADR 0004](decisions/0004-notifications-from-the-change-feed.md)) |
| The PC's clock steps back and SurrealDB restarts before it catches up | New commits get versionstamps below ones already delivered, and their notices would be skipped | `musterd` refuses writes until the clock passes the newest stamp; SurrealDB starts after time sync. The notifier repeats the check on every poll, so a SurrealDB restart that the SDK reconnects through without `musterd` noticing is a risk only within one poll of the step |
| oasdiff misses a breaking change inside a stream item's schema (its issue #1167) | `rex-agent` or a script breaks on a `/v1/stream` change | A byte-for-byte snapshot of the stream item's schemas until #1167 is fixed |
| Agents close tasks without meeting the acceptance criteria | Bad work marked done | The brief makes the criteria explicit; optional review step (open question 4) |
| SurrealDB's license changes for the worse | Can't take new versions | Stay on the last good version; the JSONL export and the `Store` trait allow a move to PostgreSQL |
| Muster grows into a project-management suite | Upkeep beyond what you want to maintain | The non-goals in the [Overview](overview.md); new features must serve an agent workflow |

## Open questions

- [ ] 1\. **Name.** "Muster" is a working name. The repository exists now, but nothing depends on the name yet, so changing it costs only a rename of the repository, the crates and the binaries.
- [ ] 2\. **Sudo steps on the PC.** You run: `loginctl enable-linger acruzgon` (off today, [P0.7](spikes/p0-7.md)), creating the `muster` system user, `/opt/muster`, `/var/lib/muster` and `/etc/muster/root.pass`, and installing `muster-surreal.service` with its wrapper ([Operations](operations.md#install-and-update)). One step is by hand in the Tailscale admin console instead: disabling key expiry for the PC and the Mac, whose keys expire on 2027-04-04.
- [ ] 3\. **Codex and the network.** Could Codex workers be allowed network access to the PC alone, so they run `muster` directly instead of through the watcher's `DONE` and `BLOCKED` markers?
- [ ] 4\. **Review before close.** Should some projects require the orchestrator to approve a close (`close --needs-review`, and a `review` status), or do workers close their own tasks everywhere?
- [ ] 5\. **First projects.** Which project goes first? Candidates: uwb-positioning, the greenfield server roadmap, MacCU's handoff list. Each has a markdown plan to import.
- [ ] 6\. **Default lease.** 15 minutes, renewed every 5. Renewal after expiry covers most Mac sleeps; is a longer default for Mac workers still worth having?
- [x] 7\. **Phase 0 checks against SurrealDB 4.0.1.** Closed at Gate 0 (2026-11-24): each spike ran its check, was audited, and the design changes it forced are applied ([Roadmap](roadmap.md#phase-0-spikes)).
  - [P0.1](spikes/p0-1.md), array record ids: hold, and a project is one key range; a range has no order, so every id-ordered read says `ORDER BY id`, and tasks are never deleted, never `UPSERT`ed, and numbered by integers only ([Data model](data-model.md)).
  - [P0.2](spikes/p0-2.md), two `FULLTEXT` indexes: hold; the sketch's `note` was created schemaless, so it is declared first, and `muster search` refuses empty text and ranks its hits ([CLI and API](cli-and-api.md#search)).
  - [P0.3](spikes/p0-3.md), export as a viewer and restore as root: hold; export and import name an `http://` endpoint, an import needs the owner or root, and the restore defines all three users ([Backup](backup-and-recovery.md)).
  - [P0.4](spikes/p0-4.md), `CHANGEFEED` from a saved cursor + 1: the cursor holds, but a lower versionstamp can become visible after a higher one, so the notifier re-reads an overlap and drops stamps it has delivered, and `musterd` refuses writes while the clock is behind the feed ([ADR 0004](decisions/0004-notifications-from-the-change-feed.md)).
  - [P0.5](spikes/p0-5.md), commit conflicts under 20 writers through the SDK: one winner in 400 of 400; the store classifies conflicts by kind, checks every statement and uses token sessions ([Concurrency](concurrency.md#how-muster-store-talks-to-surrealdb)).
  - [P0.6](spikes/p0-6.md), the whole sketch and named migrations: the sketch loaded once but not twice, so it is now `IF NOT EXISTS` throughout and declares every table; migrations need `FALLBACK`, a restated `ASSERT`, the index removed first, and a wait for `guaranteed` ([Versioning](versioning.md#schema-migrations)); an import skips the schema's checks, so `verify` makes them.
  - [P0.7](spikes/p0-7.md), `LoadCredential=` in a user unit: works; `ProtectHome=yes` hides the credential and the admin socket, so `musterd` uses `ProtectHome=read-only` and `StateDirectory=musterd` ([Operations](operations.md#services-on-the-pc)).
  - [P0.8](spikes/p0-8.md), WhoIs as non-root: works; a peer is matched by `ComputedName` and the owner's user ID, and a 404 is a refusal ([Security](security.md#who-can-reach-what)). It also found that both node keys expire on 2027-04-04, so key expiry is turned off by hand.
  - [P0.9](spikes/p0-9.md), `IP_FREEBIND` before Tailscale is up: works as a normal user; the address is checked against `100.64.0.0/10`, and the Mac retries only on `EADDRNOTAVAIL` ([Topology](topology.md#addresses-and-ports)).

  The capability flags ([Security](security.md)) were already checked against the 4.0.1 source.
- [ ] 8\. **Deferred from v1 (Gate A).** Epics that close themselves when their last subtask closes (`--auto-close`), and a per-project limit on tasks in progress. Both are Phase 4 open items ([Roadmap](roadmap.md#phase-4-scale-and-convenience)).
- [ ] 9\. **Long-closed tasks.** If growth ever calls for it ([N4](requirements.md#non-functional) counts every task ever created), keep them out of the search index (still shown by id), or archive them like events? It would be a deliberate change to "tasks are never deleted", decided then. A Phase 4 open item ([Roadmap](roadmap.md#phase-4-scale-and-convenience)).
- [ ] 10\. **Seven ideas from Jira and Linear** (approved by the user on 2026-11-24 as open items). Each is a contract change to decide in Phase 4 ([Roadmap](roadmap.md#phase-4-scale-and-convenience)):
  - [ ] **Triage:** a task an agent creates starts as `proposed` until the orchestrator accepts it. Creating a task also gives duplicate hints: similar open or closed tasks, found by search.
  - [ ] **Routing:** a task's `requires:` tags (a machine or a capability), which `claim --next` honours (today `muster claim` with no id). `ready` also holds back a task whose file hints overlap those of a task in progress.
  - [ ] **`muster ask` and `muster answer`:** a worker asks a question on its task and the orchestrator answers it. The question shows as waiting.
  - [ ] **Owner and holder:** who asked for a task (the owner) is kept apart from who holds its lease (the holder), so notices go to the owner.
  - [ ] **Close gates:** closing a task can create its audit task automatically and require evidence. Decided: `musterd` never calls GitHub; the orchestrator records the evidence after a merge (`merge-when-valid.sh` runs `muster close <id> --evidence pr=<n>,merge=<sha>`), and Muster checks only the evidence's shape.
  - [ ] **A "no progress" notice,** separate from lease expiry: for a worker that renews its lease but records nothing for a set time.
  - [ ] **Budgets:** a time budget and a token budget per task, and the actual cost recorded at close.

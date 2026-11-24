# Risks and open questions

The largest risk is the storage engine itself. SurrealKV became 4.0's only on-disk engine when RocksDB was removed, so it has less mileage than the rest of the stack. Verified hourly exports and the narrow `Store` trait are the answer to it.

| Risk | Impact | Mitigation |
| --- | --- | --- |
| A SurrealKV bug corrupts the database | Lost or wrong task state | Exports checked by `restore-test` every hour; the nightly fault tests; restore runbook |
| A SurrealDB release changes behaviour Muster relies on | Upgrade breaks claims or queries | Pinned versions; CI runs the suite on the newest release nightly; upgrades only by the procedure in [Versioning](versioning.md) |
| The PC is down for a long time | No agent can claim work | Manual fallback to the Mac from the last export ([Topology](topology.md)) |
| Mac sleep expires leases and work gets done twice | Wasted agent time | Old holders may renew an untaken expired lease; a worker told "lease lost" stops at once |
| Agents close tasks without meeting the acceptance criteria | Bad work marked done | The brief makes the criteria explicit; optional review step (open question 4) |
| SurrealDB's license changes for the worse | Can't take new versions | Stay on the last good version; the JSONL export and the `Store` trait allow a move to PostgreSQL |
| Muster grows into a project-management suite | Upkeep beyond what you want to maintain | The non-goals in the [Overview](overview.md); new features must serve an agent workflow |

## Open questions

- [ ] 1\. **Name.** "Muster" is a working name. Changing it before the repository exists costs nothing.
- [ ] 2\. **Sudo steps on the PC.** You run: `loginctl enable-linger acruzgon`, creating the `muster` system user, `/opt/muster` and `/var/lib/muster`, and installing `muster-surreal.service`.
- [ ] 3\. **Codex and the network.** Could Codex workers be allowed network access to the PC alone, so they run `muster` directly instead of through the watcher's `DONE` and `BLOCKED` markers?
- [ ] 4\. **Review before close.** Should some projects require the orchestrator to approve a close (`close --needs-review`, and a `review` status), or do workers close their own tasks everywhere?
- [ ] 5\. **First projects.** Which project goes first? Candidates: uwb-positioning, the greenfield server roadmap, MacCU's handoff list. Each has a markdown plan to import.
- [ ] 6\. **Default lease.** 15 minutes, renewed every 5. Renewal after expiry covers most Mac sleeps; is a longer default for Mac workers still worth having?
- [ ] 7\. **Phase 0 checks against SurrealDB 4.0.1.** Each is a short spike, and a failure changes the design only locally:
  - the array record-id syntax for `task`;
  - a `FULLTEXT` index over two fields;
  - which role `surreal export` needs;
  - `CHANGEFEED` and `SHOW CHANGES` on SurrealKV, read from a saved cursor;
  - commit-conflict behaviour on a single record under 20 concurrent writers;
  - how a named `ALTER FIELD ... MIGRATE` behaves when the migration file runs again;
  - `LoadCredential=` in a systemd user unit on Debian 13;
  - Tailscale's WhoIs lookup from a non-root process;
  - binding the tailnet address with `IP_FREEBIND` before Tailscale is up.

  The capability flags ([Security](security.md)) were already checked against the 4.0.1 source.

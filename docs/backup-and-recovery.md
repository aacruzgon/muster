# Backup and recovery

There are two layers. Hourly encrypted exports on the PC undo a bad write within the hour. A nightly copy to the P7 survives the loss of the PC's disk. Each layer is restored and checked automatically, because an untested backup is a hope, not a backup.

| Layer | Where | When | Kept | Protects against |
| --- | --- | --- | --- | --- |
| Live database | PC, `/var/lib/muster/surreal` | continuous | — | Crashes and power loss (SurrealKV's log) |
| Hourly export | PC, `~/.local/share/muster/exports/` | every hour | 48 hourly, 30 daily | A bad write, a bug, a wrong bulk edit |
| Nightly copy | P7, `/Volumes/P7/backups/muster/` | daily, once the Mac is awake with the P7 attached | 90 daily, 12 monthly | The PC's disk dying, or the PC being rebuilt |

## How an export is made

1. `muster-backup.timer` runs `surreal export --users false` against `muster/main` as `muster_backup`, a database viewer: it can export but not write (the role export needs, checked against the 4.0.1 source). The users are left out: a viewer's export would write them with `PASSHASH '[REDACTED]'` and `PASSSCRAM '[REDACTED]'`, and 4.0.1's parser refuses a redacted SCRAM verifier, so the export couldn't be imported. A restore defines the users again instead.
2. `musterd admin restore-test` imports the plaintext export into an in-memory SurrealDB and runs `verify` ([Drills](#drills)).
3. The export is compressed with zstd and encrypted with age to the backup public key. Only the public key is on the PC.
4. A small manifest goes beside it: time, SurrealDB version, schema version, task and event counts, the restore test's result, and a SHA-256. `muster doctor` reads the manifests.
5. A `muster export` copy is made each day as well. It is encrypted the same way and kept beside the exports, so it reaches the P7 too. It isn't for restoring; it's a readable, tool-neutral copy, importable into Beads or anything else if Muster is ever abandoned.

## The copy to the P7

A launchd job on the Mac (`com.alancruz.muster-backup`) runs daily at 03:00 (`StartCalendarInterval`). launchd runs a missed calendar job at the next wake, and merges several missed runs into one, which suits a laptop. If the P7 isn't mounted, it tries again every hour (`StartInterval`), but launchd simply skips those runs while the Mac sleeps, and runs neither kind while it is off; `muster doctor`'s 26-hour warning covers both. Over SSH, it pulls the newest hourly export, the newest daily JSONL copy and any event archive not yet on the P7, and verifies each SHA-256 against its manifest. After a verified copy, and after each weekly drill, it writes a receipt back to the PC (`~/.local/state/muster/p7-receipt.json`), which is how `muster doctor` on either machine knows the copy's age. You install the plist yourself, as you did the Rex agent notifier's. The nightly copy needs no key, since it copies the encrypted files and checks their hashes.

## Restore

1. Stop `musterd` so nothing writes.
2. Decrypt the chosen export on the Mac with the key from the keychain, and copy it to the PC.
3. Stop `muster-surreal`, move `/var/lib/muster/surreal` aside (the unit's data directory is fixed), and start it again on the empty directory, which `StateDirectory=` recreates.
4. `surreal import` the export as root (the empty database has no users yet).
5. Define the users again as root, from their password files: `musterd admin define-users`. The export doesn't hold them, so without this step `musterd` and `muster_admin` can't sign in.
6. Run `musterd admin verify`: counts match the manifest, every edge points at an existing task, no task is `in_progress` without a claim.
7. Expire every claim with `musterd admin expire-all --direct`, which connects as `muster_admin` while `musterd` is still stopped, since no agent's lease survived the outage. Delete the notifier's cursor (`~/.local/state/muster/notifier-cursor`), since the new database's versionstamps start again, then start `musterd`. The claims end as expired, so workers that are still alive revive them by renewing, as after any expiry nobody took over.

Onto the Mac instead (fallback host, Topology): the same steps, with SurrealDB and `musterd` run from the Mac.

## Drills

Each drill runs where the key it needs is. The PC can't decrypt its own exports, since it holds only the public key.

- **On the PC, every export.** `musterd admin restore-test` imports the plaintext export into an in-memory SurrealDB and runs `verify`, before the export is encrypted. A failed check keeps the previous good export and makes `muster doctor` fail.
- **On the Mac, weekly.** The P7 job decrypts one copy with the keychain key (macOS asks once to allow that; choose Always Allow), runs the same test, and deletes the plaintext. `muster doctor` fails if this drill hasn't passed in 8 days.
- **By hand, quarterly.** The full restore above is rehearsed onto the Mac from the P7, and the date is recorded in the runbook.

## Event retention

Events are kept 365 days in the live database. A monthly job moves older events into a dated archive export, encrypted like the others and copied to the P7 by the nightly job, and then deletes them. It is the only thing that ever deletes events.

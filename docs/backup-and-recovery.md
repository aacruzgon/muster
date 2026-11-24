# Backup and recovery

There are two layers. Hourly encrypted exports on the PC undo a bad write within the hour. A nightly copy to the P7 survives the loss of the PC's disk. Each layer is restored and checked automatically, because an untested backup is a hope, not a backup.

| Layer | Where | When | Kept | Protects against |
| --- | --- | --- | --- | --- |
| Live database | PC, `/var/lib/muster/surreal` | continuous | — | Crashes and power loss (SurrealKV's log) |
| Hourly export | PC, `~/.local/share/muster/exports/` | every hour | 48 hourly, 30 daily | A bad write, a bug, a wrong bulk edit |
| Nightly copy | P7, `/Volumes/P7/backups/muster/` | daily, once the Mac is awake with the P7 attached | 90 daily, 12 monthly | The PC's disk dying, or the PC being rebuilt |

## How an export is made

1. `muster-backup.timer` runs `surreal export` against `muster/main` as a backup user that can export but not write. Phase 0 checks which 4.0 role that needs.
2. The export is compressed with zstd and encrypted with age to the backup public key. Only the public key is on the PC.
3. A small manifest goes beside it: time, SurrealDB version, schema version, task and event counts, and a SHA-256. `muster doctor` reads the manifests.
4. A `muster export --jsonl` copy is made each day as well. It is encrypted the same way and kept beside the exports, so it reaches the P7 too. It isn't for restoring; it's a readable, tool-neutral copy, importable into Beads or anything else if Muster is ever abandoned.

## The copy to the P7

A launchd job on the Mac (`com.alancruz.muster-backup`) runs daily at 03:00. launchd runs a missed job at the next wake, which suits a laptop. If the P7 isn't mounted, it tries again every hour. It pulls the newest hourly export over SSH and verifies its SHA-256 against the manifest. `muster doctor` warns after 26 hours with no copy on the P7. You install the plist yourself, as you did the Rex agent notifier's. The nightly copy needs no key, since it copies the encrypted file and checks its hash.

## Restore

1. Stop `musterd` so nothing writes.
2. Decrypt the chosen export on the Mac with the key from the keychain, and copy it to the PC.
3. Start SurrealDB on an empty data directory and `surreal import` the export.
4. Run `muster admin verify`: counts match the manifest, every edge points at an existing task, no task is `in_progress` without a claim.
5. Expire every claim with `muster admin expire-all --direct`, which connects to SurrealDB itself while `musterd` is still stopped, since no agent's lease survived the outage, then start `musterd`. Workers that are still alive renew as normal.

Onto the Mac instead (fallback host, Topology): the same steps, with SurrealDB and `musterd` run from the Mac.

## Drills

Each drill runs where the key it needs is. The PC can't decrypt its own exports, since it holds only the public key.

- **On the PC, every export.** `muster admin restore-test` imports the plaintext export into an in-memory SurrealDB and runs `verify`, before the export is encrypted. A failed check keeps the previous good export and makes `muster doctor` fail.
- **On the Mac, weekly.** The P7 job decrypts one copy with the keychain key (macOS asks once to allow that; choose Always Allow), runs the same test, and deletes the plaintext. `muster doctor` fails if this drill hasn't passed in 8 days.
- **By hand, quarterly.** The full restore above is rehearsed onto the Mac from the P7, and the date is recorded in the runbook.

## Event retention

Events are kept 365 days in the live database. A monthly job moves older events into a dated archive export, encrypted like the others and copied to the P7, and then deletes them. It is the only thing that ever deletes events.

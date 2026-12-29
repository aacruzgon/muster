# Hourly backups on the PC

`muster-backup` runs every hour from the user systemd timer `muster-backup.timer`
(`deploy/systemd/muster-backup.{service,timer}`). It implements the PC half of
[Backup and recovery](../../docs/backup-and-recovery.md):

1. Exports `muster/main` as `muster_backup` (database `VIEWER`) over loopback HTTP with
   `--users false`, and takes the export only if nothing changed during it: the `task` and
   `event` change feeds show no commit that became visible during the export, and the schema
   version and the task and event counts are the same before and after it. If the database
   changes during all 3 attempts, the job writes a manifest with no file and exits 5, "database
   busy, export not taken"
   ([exit statuses](../../docs/backup-and-recovery.md#a-run-that-doesnt-finish)).
2. Runs `musterd admin restore-test` against the plaintext export and its manifest, importing
   as root into a throwaway in-memory SurrealDB (`STRICT` included) and running `verify`.
   - If `restore-test` fails, previous good exports are untouched, the plaintext export is
     deleted, a failed manifest (`"restore_test": "failed"`) is written so `muster doctor`
     fails, and the job exits non-zero.
3. Compresses the plaintext export with `zstd`, encrypts it with `age` to the configured
   post-quantum public key, computes its SHA-256, and atomically writes `muster-<stamp>.surql.zst.age` and
   `muster-<stamp>.manifest.json` (both mode `0600`).
4. Once per UTC day, runs `muster export`, compresses with `zstd`, encrypts with `age`, and
   writes `muster-daily-<YYYYMMDD>.jsonl.zst.age` and `muster-daily-<YYYYMMDD>.manifest.json`.
5. Prunes managed backups by age: keeps every passed hourly export within
   `MUSTER_RETENTION_HOURLY` hours (default 48), the newest passed export per UTC day within
   `MUSTER_RETENTION_DAILY` days (default 30), and daily JSONL copies within
   `MUSTER_RETENTION_DAILY` days. Always keeps the newest passed export. Never touches
   `pre-migrate-*.surql`, event archives, directories or symlinks.

A run that hangs is stopped after 30 minutes and records the missed hour
([a run that doesn't finish](../../docs/backup-and-recovery.md#a-run-that-doesnt-finish)). So
does a manual run stopped with Ctrl-C or Ctrl-\\, or by closing its terminal
([stopping a run](../../docs/backup-and-recovery.md#stopping-a-run)).

## age 1.3.0 or later

Backups are encrypted to a post-quantum key (`age1pq1...`). **Every `age` that touches them must
be 1.3.0 or later**: the PC's, which encrypts, and the Mac's, which decrypts (`age-keygen` makes
such a key by default from 1.4.0, Homebrew's release). Debian 13's `age` package is 1.2.1, which
can't. Before it exports anything, each run checks that its `age` can encrypt to the configured
key, and fails with a message naming the version it found if it can't.

## Unencrypted backups on one machine

Encryption protects an export that leaves the machine. On a single-machine install
([`install-local-mac.sh`](../install-local-mac.sh), [the macOS quick start](../../docs/quickstart-macos.md)),
the exports stay in `~/.local/share/muster/exports`, mode `0700`, beside a database that the
same user can already read, so `backup.env` can say:

```sh
MUSTER_ENCRYPT=0
```

Then the job needs no `age`, no recipient and no `zstd`; `MUSTER_AGE_RECIPIENT` must be unset
(both together are refused, so neither setting is silently ignored). Steps 3 and 4 write
`muster-<stamp>.surql.gz` and `muster-daily-<YYYYMMDD>.jsonl.gz` with gzip from Python's
standard library, mode `0600`, and the manifests are the same. Retention treats them as it
treats the encrypted ones. To restore one, `gunzip -c muster-<stamp>.surql.gz > export.surql`
and follow [Restore](../../docs/backup-and-recovery.md#restore) from the import. Before copying
exports off the machine, turn encryption on: set `MUSTER_ENCRYPT=1` (or remove it) and
`MUSTER_AGE_RECIPIENT`, and install `age` 1.3.0 or later and `zstd`.

## Install on the PC

These steps run after O1 installs SurrealDB, `musterd`, `muster` and enables lingering:

1. Install `zstd` (requires sudo), and check that the PC's `age` is 1.3.0 or later:

   ```sh
   sudo apt-get update && sudo apt-get install -y zstd
   /opt/muster/age --version
   ```

   It must say `v1.3.0` or later. The PC's install puts it at `/opt/muster/age`, which the
   backup unit's `PATH` has and a login shell's doesn't.

   The backup key is post-quantum (`age1pq1…`), and only `age` 1.3.0 and later can encrypt to
   one. Debian 13's package is 1.2.1, which fails every backup ("couldn't start plugin: exec:
   "age-plugin-pq""), so don't install `age` from apt: the PC's install (roadmap task O1)
   provides a newer, pinned one. If `backup.env` sets `MUSTER_AGE_BIN`, check that one.

2. Generate the backup key pair **on the Mac** (never put the private key on the PC) and store
   the private key in the Mac's keychain (with a paper copy for disaster recovery). The Mac
   decrypts with Homebrew's `age`, which must be `v1.3.0` or later too:

   ```sh
   "$(brew --prefix)/bin/age" --version
   age-keygen -o backup.key
   ```

   `age-keygen` 1.4.0 makes a post-quantum key by default. The
   [runbook](../../docs/runbook.md#4-the-backup-key) has the keychain commands and the check of
   the PC's `age`, and installs the Mac's copy job.

3. On the PC, create the export directory, copy `backup.env`, install `muster-backup`, and
   install and enable the user systemd units (no sudo needed):

   ```sh
   mkdir -p -m 0700 ~/.local/share/muster/exports ~/.config/systemd/user
   install -m 0755 deploy/backup/muster-backup ~/.local/bin/muster-backup
   install -m 0755 deploy/backup/archive-events ~/.local/bin/archive-events
   install -m 0600 deploy/backup/backup.env.example ~/.config/muster/backup.env
   # Edit ~/.config/muster/backup.env and set MUSTER_AGE_RECIPIENT to the age1pq1... public key.
   install -m 0644 deploy/systemd/muster-backup.service ~/.config/systemd/user/muster-backup.service
   install -m 0644 deploy/systemd/muster-backup.timer ~/.config/systemd/user/muster-backup.timer
   install -m 0644 deploy/systemd/muster-archive.service ~/.config/systemd/user/muster-archive.service
   install -m 0644 deploy/systemd/muster-archive.timer ~/.config/systemd/user/muster-archive.timer
   systemctl --user daemon-reload
   systemctl --user enable --now muster-backup.timer muster-archive.timer
   ```

4. Verify one run by hand and check the journal:

   ```sh
   systemctl --user start muster-backup.service
   journalctl --user -u muster-backup.service -n 20 --no-pager
   ```

## Manifest formats

Hourly SurrealDB export (`muster-<YYYYMMDDTHHMMSSZ>.manifest.json`):

```json
{
  "file": "muster-20261209T180000Z.surql.zst.age",
  "kind": "surql",
  "events": 120,
  "restore_test": "passed",
  "schema_version": 2,
  "sha256": "...",
  "surrealdb_version": "4.0.1",
  "tasks": 42,
  "time": "2026-12-09T18:00:00Z"
}
```

An hour with no export, because the database stayed busy or the run was stopped (a stopped run's manifest has only the fields it had learnt by then):

```json
{
  "error": "database busy, export not taken: the database changed during all 3 attempts, the last time by 1 commit(s) to task or event in the change feed",
  "events": 123,
  "file": null,
  "kind": "surql",
  "restore_test": "not_run",
  "schema_version": 2,
  "sha256": null,
  "surrealdb_version": "4.0.1",
  "tasks": 42,
  "time": "2026-12-09T19:00:00Z"
}
```

Daily JSONL copy (`muster-daily-<YYYYMMDD>.manifest.json`):

```json
{
  "date": "2026-12-09",
  "file": "muster-daily-20261209.jsonl.zst.age",
  "kind": "jsonl",
  "records": 85,
  "sha256": "...",
  "time": "2026-12-09T18:00:00Z"
}
```

Monthly event archive (`archive-<YYYYMMDDTHHMMSSZ>.manifest.json`, written by `archive-events`
from `muster-archive.timer`):

```json
{
  "cutoff": "2025-12-09T02:00:00Z",
  "events": 120,
  "file": "archive-20261209T020000Z.jsonl.zst.age",
  "first_event_at": "2025-11-01T00:12:34Z",
  "kind": "event_archive",
  "last_event_at": "2025-12-08T23:59:59Z",
  "sha256": "...",
  "time": "2026-12-09T02:00:00Z"
}
```

An event too large for the archive job, saved by hand
([Event retention](../../docs/backup-and-recovery.md#event-retention)), is
`archive-event-<ID>.json.age` with `archive-event-<ID>.manifest.json`, which gives its `file` and
`sha256`, all that the copy to the P7 needs.

Monthly table compaction receipt (`compaction.json`, written by `archive-events` after
`ALTER TABLE task COMPACT; ALTER TABLE note COMPACT;`, read by `muster doctor`):

```json
{
  "duration_seconds": 62.14,
  "tables": ["task", "note"],
  "time": "2026-12-09T02:01:02Z"
}
```

When an attempt fails, is skipped or is stopped by a signal, `archive-events` preserves any
earlier successful `time`, `duration_seconds` and `tables` (or writes `"time": null` if no run
has succeeded yet) and adds `last_attempt` (`time`, `status`, `detail`) so `muster doctor`
warns immediately; the next successful compaction clears `last_attempt`. `archive-events` and `muster-backup` share
`.backup.lock` in `MUSTER_EXPORT_DIR` to serialize compaction with the hourly export
(`archive-events` retries the lock every 5 s for up to 10 minutes before skipping; if compaction
exceeds `MUSTER_COMPACT_TIMEOUT` or is stopped, SurrealDB finishes its in-flight compaction in
the background after the lock is released). Neither file is copied to the P7 or pruned by
retention.

## Tests

```sh
python3 -I -m unittest discover -s deploy/backup -p 'test_*.py' -v
```

Set `MUSTER_SURREAL_BIN`, `MUSTER_MUSTERD_BIN`, `MUSTER_AGE_BIN` and `MUSTER_AGE_KEYGEN_BIN`
(or have them on `PATH`), plus `MUSTER_REQUIRE_SURREAL=1` and `MUSTER_REQUIRE_AGE=1` to fail
instead of skipping the live integration cases. `age-keygen` must be 1.4.0 or later, since the
tests use the post-quantum key it makes by default. CI's `backup` job sets both and runs them on
Linux when a pull request changes the backup jobs or anything Rust reads, and macOS's `test` job
when it changes the latter
([what runs when](../../docs/development/pull-requests.md#what-a-pull-request-without-rust-runs)).

# Deployment and operations

`musterd` and SurrealDB are two processes on one server host, Linux or macOS, under whatever service manager it has (systemd or launchd). **This deployment** runs them on the Debian PC as two services: SurrealDB as a hardened system service, and `musterd` as a user service. `musterd` runs as your user (`acruzgon`) because its `rex` push adapter runs `rex-agent tell`, which needs your SSH keys and your Claude Code session sockets ([Notices](notices.md#push-adapters)). The webhook adapter and the inbox need neither, but `rex` stays the best-supported way to push a notice, so the user stays.

**What only the `rex` adapter needs.** Three of this deployment's settings are there for `rex-agent tell` alone: `musterd` running as `acruzgon`, no `PrivateTmp=`, and `ReadWritePaths=-%h/.claude/rex-agent` ([below](#services-on-the-pc)). A deployment that doesn't use the `rex` adapter (its agents read their inboxes, or push through webhooks) can tighten all three: run `musterd` as a dedicated user with no SSH keys and no Claude Code sessions, as `muster-surreal` runs as `muster`; set `PrivateTmp=yes`; and drop the `ReadWritePaths=` entry, so `musterd` writes nothing but its state and runtime directories. The rest of the hardening is unchanged. An agent there that sets `muster push rex` anyway gets a push that fails at each batch and is logged and counted; its notices still wait in its inbox ([Notices](notices.md#push-adapters)).

## Services on the PC

This deployment's units, whose files are in [`deploy/systemd/`](../deploy/systemd/) and which [`install-pc.sh`](../deploy/install-pc.sh) installs ([below](#install-and-update)). Another host keeps their substance (the pinned SurrealDB, the bounded memory, the credentials never on the command line, the schema check and exit 78, the restart policy) in its own service manager's terms.

| Unit | Kind | Runs as | Data and state |
| --- | --- | --- | --- |
| `muster-surreal.service` | system | dedicated user `muster` | `/var/lib/muster/surreal` (SurrealKV), on the internal NVMe |
| `musterd.service` | user, with lingering on | `acruzgon` | `~/.local/state/musterd/` (`StateDirectory=musterd`): the machine-token hashes (`machine-tokens.toml`), the notifier's cursor and the P7 job's receipts. Logs go to journald; idempotency records are `request` rows in SurrealDB |
| `muster-backup.timer` | user | `acruzgon` | Hourly exports in `~/.local/share/muster/exports/` ([Backup](backup-and-recovery.md)); it owns the exports, not `musterd` |

- **`muster-surreal`** pins the SurrealDB version: the binary sits at `/opt/muster/surreal-<version>` and the unit starts that exact path. It is hardened with `ProtectSystem=strict`, `ProtectHome=yes`, `NoNewPrivileges=yes` and `PrivateTmp=yes`, which suit a system unit with its own user. `ProtectSystem=strict` makes `/var/lib` read-only unless the unit names the directory, so it sets `StateDirectory=muster/surreal`, which creates `/var/lib/muster/surreal` owned by `User=muster` and is the only place it writes.
  - **It starts after time sync**: `Wants=time-sync.target` and `After=time-sync.target`, with `systemd-time-wait-sync.service` enabled, since the target alone doesn't wait for a sync. The PC runs systemd-timesyncd, and that wait unit is already enabled there (checked at Gate 0: `NTPSynchronized=yes`). Versionstamps are the wall clock, and a SurrealDB started on a clock that is behind would mint stamps below ones the notifier already delivered ([ADR 0004](decisions/0004-notifications-from-the-change-feed.md)). timesyncd slews small offsets and steps large ones; once the clock is synced, a forward step larger than the notifier's 5-second overlap, the case `musterd`'s clock guard can't see, takes a manual clock change or a long loss of sync. chrony with `makestep 1 3` would confine steps to boot, if that ever matters.
  - **Its stop has a deadline**: `TimeoutStopSec=30s`, then `SIGKILL` (`SendSIGKILL=yes`, systemd's default). P0.4 saw a graceful stop of 4.0.1 hang twice in about 30, after `Web server stopped. Bye!`, and a second `SIGTERM` didn't end it; its `SIGKILL` runs lost no acknowledged commit.
  - **Its restarts** wait 2 seconds (`RestartSec=2s`, as `musterd`'s), and `RestartPreventExitStatus=78` leaves it down when the wrapper refuses `root.pass` (missing from the credential, empty, not UTF-8, or holding a control character: exit 78, with the reason in the journal once), since a restart can't cure that. A `root.pass` missing from `/etc/muster` fails earlier, in systemd, with `243/CREDENTIALS`.
  - **It gives the initial root user on every start**, so a new data directory, at setup or in a restore, has a root to sign in as ([Security](security.md#surrealdb-credentials)). `LoadCredential=root.pass:/etc/muster/root.pass` copies the password file, which systemd reads as root, and `ExecStart=` runs a small wrapper, `/opt/muster/muster-surreal-start`, that sets `SURREAL_USER=root` and `SURREAL_PASS` from `$CREDENTIALS_DIRECTORY/root.pass` and `exec`s the pinned binary. The password is never on the command line. SurrealDB ignores the two once a root user exists.
  - **Its memory is bounded** (N9, [review Q6](reviews/surrealdb-docs.md#q6-surrealkvs-memory-defaults-and-n9)). Left alone, SurrealKV sizes its block cache to half the machine's memory less 1 GiB (30.4 GiB on the PC) and its memtable to 1 GiB. The unit sets `MemoryMax=768M` as the hard bound, and the two sizes explicitly on the data path, `?block_cache_capacity=134217728&max_memtable_size=67108864` (a 128 MiB cache and a 64 MiB memtable), so they don't depend on how 4.0 derives them from the limit (at 768M it would choose a 64 MiB memtable and leave the cache at its 16 MiB floor). Why 768M, for now: N9 allows the server 2 GB, SurrealDB and `musterd` together. SurrealDB's final share, and its cache, are decided with the search method (the S7 spike, paused); until then it keeps 768 MiB (about 805 MB), with the 128 MiB cache and the 64 MiB memtable, and `musterd` gets the rest, about 1.2 GB, under a `MemoryMax=` of its own (below). Within the 768M, SurrealDB used about 250 MB just after start on the PC, so the cache and the memtable leave over 300 MB for queries, exports and index builds. At the limit the kernel first reclaims the unit's page cache and then kills SurrealDB, which is a crash that SurrealKV's log survives (N5), and the unit restarts it (`Restart=on-failure`). Phase 4's load test measures both processes at N4's scale; if SurrealDB nears the limit, the cache is what shrinks first. **O1 measured it at N4 ([issue #106](https://github.com/aacruzgon/muster/issues/106)): the 768M doesn't hold under search**, and on the PC SurrealDB survives it only by swapping ([Memory](#surrealdb-at-n4s-scale)). The split is the user's decision; until then the unit keeps `768M`.
  - **Its commits are synced** ([issue #119](https://github.com/aacruzgon/muster/issues/119)): the data path pins `sync=every`, SurrealKV's default in 4.0.1, so a later release can't change it unnoticed. Each commit is on disk before it is confirmed (N5), and the journal says `Sync mode: every transaction commit` at start (checked on the PC with 4.0.1, beside a `sync=never` control that logged `Sync mode: never (handled by the OS)`).
  - **Its command line**, in an excerpt of [the unit](../deploy/systemd/muster-surreal.service), with the capability flags of [Security](security.md#surrealdb-credentials) (the binary takes `surreal start`, not the manual's `surreal db start`; [review N18](reviews/surrealdb-docs.md#notes)). A flag with a value list takes it after `=`, or the list would take the data path too:

    ```ini
    [Service]
    User=muster
    StateDirectory=muster/surreal
    LoadCredential=root.pass:/etc/muster/root.pass
    MemoryMax=768M
    Restart=on-failure
    # the wrapper sets SURREAL_USER and SURREAL_PASS from $CREDENTIALS_DIRECTORY/root.pass, then execs this
    ExecStart=/opt/muster/muster-surreal-start /opt/muster/surreal-4.0.1 start \
      --bind 127.0.0.1:8000 --no-defaults \
      --deny-net --deny-scripting --deny-arbitrary-query=guest,record \
      --deny-http=mcp,graphql,gql,key,signup,api,bucket \
      'surrealkv:///var/lib/muster/surreal?sync=every&block_cache_capacity=134217728&max_memtable_size=67108864'
    ```
- **`musterd`** sets `Restart=always` and `RestartSec=2`, and `RestartPreventExitStatus=78`, so configuration errors that a restart can't cure (a drifted schema or refused sign-in, below) leave it down. A user unit accepts the directive (systemd 257 on the PC, with the hardening below: exit 78 left the unit `failed` with no restart, and exit 1 still restarted). A user unit can't be ordered after a system unit, so `musterd` waits for SurrealDB itself, retrying the connection with backoff, and `/readyz` stays failing until it connects. Before connecting to SurrealDB it locks `admin.sock.lock` and binds its admin socket. The lock makes `musterd admin migrate` and `expire-all --direct` refuse (exit 1) during a slow start, and socket commands get `"starting"` (exit 6) until the store is ready. If startup fails, it removes the socket and releases the lock before exiting. When it connects, and on every new store connection, it runs the clock guard, and the notifier repeats the check on every poll against the newest stamp it has seen: while the PC's clock is behind the newest versionstamp in the feed, it refuses writes (exit 5) and `/readyz` fails. It binds its tailnet address with `IP_FREEBIND` (Linux only), so it can start before Tailscale has brought the address up. [CLI and API](cli-and-api.md#administration) · [Topology](topology.md#addresses-and-ports)
  - **Its memory is bounded too** (N9): `MemoryMax=1136M`, what SurrealDB's `768M` leaves of the 2 GB (the two come to 1,904 MiB, or 1,996,488,704 bytes: just under 2 GB, which N9 means as 2 × 10⁹ bytes), and ample for a small Rust server whose memory is its connections and requests of at most 4 MiB each. At the limit the kernel reclaims the unit's page cache and then kills `musterd`, and `Restart=always` starts it again. A user unit's limit holds on the PC, whose user manager has the memory controller (checked on 2026-11-25: a transient user unit with `MemoryMax=1136M` read a `memory.max` of 1,191,182,336 bytes). A change to SurrealDB's share changes this one with it.
  - **A refused SurrealDB sign-in is a configuration error:** `musterd` logs the database user and password-file path (never the password), exits 78 (`EX_CONFIG`) and is not retried; an unreachable or busy server is still retried with backoff.
  - **It checks the schema before it serves.** Once connected, `musterd` compares `INFO FOR DB`, and `INFO FOR TABLE` for each table, with the definitions the binary's schema version expects (every definition the two list but users and access methods, which the editor role can't change: tables, fields, indexes, events, analyzers, functions, params and any other kind, so a kind the review didn't test is covered too), and on a schema version other than its own, or any definition missing, extra or changed, it logs the difference and exits with status 78 (`EX_CONFIG` in sysexits; outside the CLI's 1 to 9, systemd's 200 to 243 and the signals' 128 and up). `RestartPreventExitStatus=78` keeps the unit from restarting it: a restart can't cure drift, and every 2 seconds it would fill the journal with the same report. The unit stays `failed`, the journal holds the report once, and `muster doctor` names it while the server is down (the fallback row in [Health and observability](#health-and-observability)). The editor role it signs in as can change the schema ([Security](security.md#surrealdb-credentials)), and this is how a change it made by mistake, or a guard it removed, is noticed before it serves again. The cure is a migration, or the last good export, and then `systemctl --user start musterd`, which both the deploy and the restore end with anyway.
  - **Lingering is part of the install**: `loginctl enable-linger acruzgon`, a one-time sudo step, keeps the user manager, and so `musterd`, running with no one logged in. [Spike P0.7](spikes/p0-7.md) found it off on the PC (`Linger=no`); `muster doctor` fails while it is off.
  - **Its hardening** ([P0.7](spikes/p0-7.md) and its audit, systemd 257 on Debian 13): `NoNewPrivileges=yes`, `ProtectSystem=strict`, `ProtectHome=read-only`, `StateDirectory=musterd`, `RuntimeDirectory=musterd` with `RuntimeDirectoryMode=0700` and `RuntimeDirectoryPreserve=yes`, `LoadCredential=musterd.pass:%h/.config/muster/musterd.pass`, and `ReadWritePaths=-%h/.claude/rex-agent`, where `rex-agent tell` records a worker's state and reply address. The unit's text carries a comment for each choice, as in the excerpt below. R4 confirms the list by running the notifier under the hardened unit.
  - **No `PrivateTmp=`**, for the `rex` adapter only ([above](#deployment-and-operations)). The unit leaves `/tmp` shared (read-only, under `ProtectSystem=strict`), because `rex-agent tell` finds a Claude Code session through the socket it keeps for it, and a private `/tmp` would hide any socket kept there. On the Mac the sockets are `/tmp/cc-socks/<pid>.sock`. On the PC they are in `/run/user/1000/cc-socks/` (it exists, but held no socket when checked: no session was running), which `PrivateTmp=` wouldn't hide; the unit leaves `/tmp` shared anyway, so a session's socket is found wherever Claude Code keeps it. A socket under `/run/user/1000` needs no `ReadWritePaths=` entry: on the PC, a user unit with this hardening (`ProtectHome=read-only` makes `/run/user/1000` read-only) still `connect()`ed to a Unix socket there, with and without `ReadWritePaths=-/run/user/1000/cc-socks` (audit of PR #20; `connect()` needs no write access to the mount). (`/tmp/claude-1000/` on the PC is the sessions' scratch space, not a socket directory.) R4 checks that a notice to a Claude session on the PC arrives from the hardened unit, and that `ssh` to the Mac still works with `~/.ssh` read-only, since `rex-agent tell` to a `mac:` session goes over it and the hosts are already in `known_hosts`.
  - **Every `ReadWritePaths=` entry has a `-` prefix**, so a path that doesn't exist can't fail the start with `226/NAMESPACE` ([P0.7](spikes/p0-7.md#the-state-directory-under-protecthomeread-only), case B1). A prefixed entry that is missing is skipped, and stays read-only for that run of the unit. systemd creates `~/.local/state/musterd/` (`StateDirectory=`) and `/run/user/<uid>/musterd/` (`RuntimeDirectory=`) itself, so neither needs an entry. `~/.claude/rex-agent` is created by `rex-agent` on first use, and the install creates it too (`mkdir -p ~/.claude/rex-agent`, [below](#install-and-update)), so the entry is there at the first start. If it was ever missing at start, `rex-agent tell` can't write its state until `musterd` is restarted.
  - **`token rotate` writes to the state directory.** `~/.config/muster` is read-only to `musterd`, and a rotation writes a new file and renames it over the old one, so the machine-token hashes live in `~/.local/state/musterd/machine-tokens.toml` (`StateDirectory=`, mode 600), not in `~/.config/muster/`. `musterd.toml`'s `machine_tokens` names that path, and defaults to it.
  - **Its `PATH`** is `~/.local/bin`, then the system's (`Environment=PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin`): the user manager's own has no `~/.local/bin`, where `rex-agent` is, which the `rex` adapter runs.
  - The memory limit and the hardening lines of `musterd.service`, with the comments the unit carries ([the whole unit](../deploy/systemd/musterd.service)):

    ```ini
    [Service]
    # N9: what muster-surreal's MemoryMax=768M leaves of the server's 2 GB
    MemoryMax=1136M
    NoNewPrivileges=yes
    ProtectSystem=strict
    # read-only, never "yes": "yes" hides /run/user/<uid>, which holds the credential and the admin socket
    ProtectHome=read-only
    StateDirectory=musterd
    RuntimeDirectory=musterd
    RuntimeDirectoryMode=0700
    # Keep the admin socket lock file across stops and restarts
    RuntimeDirectoryPreserve=yes
    LoadCredential=musterd.pass:%h/.config/muster/musterd.pass
    # No PrivateTmp=: rex-agent tell finds a Claude Code session through a socket kept in /tmp
    # (/tmp/cc-socks on the Mac; the PC keeps them in /run/user/1000/cc-socks), and a private
    # /tmp would hide it.
    # Every entry has a "-" so that a missing path can't fail the start with 226/NAMESPACE.
    ReadWritePaths=-%h/.claude/rex-agent
    ```

  - **Never `ProtectHome=yes`.** In a user unit it hides all of `/run/user/<uid>`, where systemd puts both the credential and the runtime directory, so `musterd` could neither read its password nor bind the admin socket; neither `ReadWritePaths=` nor `BindPaths=` brings them back.
  - **`ProtectSystem=strict` doesn't protect `$HOME` in a user unit.** It leaves `$HOME` and `/run/user/<uid>` writable; only `ProtectHome=read-only` makes the rest of `~/.config` and `~/.local/state` read-only.
  - **Why `StateDirectory=musterd`, not `muster`:** a user unit's `StateDirectory=NAME` becomes a symlink to `~/.config/NAME` when that directory exists, so `muster` would put the state beside the password files in `~/.config/muster/`. And under `ProtectHome=read-only`, `musterd` can't create its state directory itself: `ReadWritePaths=` on a directory that doesn't exist fails the start (`226/NAMESPACE`), and a `mkdir` gets `Read-only file system`. `StateDirectory=musterd` has no namesake in `~/.config`, and systemd creates it, writable.
  - The `muster-backup` units follow the same rules: never `ProtectHome=yes`, and `ReadWritePaths=` for the export directory.
- **All time comes from the PC's clock.** Leases, events and deferrals use `musterd`'s time, never a client's, so a skewed Mac clock can't expire or extend a lease. `muster doctor` still reports skew over 2 seconds.

## Configuration

- Clients: `config.toml` on each machine, in `$XDG_CONFIG_HOME/muster/`, which is `~/.config/muster/` when `XDG_CONFIG_HOME` is unset or relative. It has three keys, and any other key is an error, so a misspelling isn't ignored:
  - `server`: where `musterd` listens, as `http://host:port` and nothing more (this deployment's is `http://acruzdebian:7070`, [Topology](topology.md#addresses-and-ports)), or `https://host:port` for a TLS reverse proxy in front of `token` mode, or the path of `local` mode's Unix socket (absolute, or starting `~/`; [Topology](topology.md#peer-check-modes)). The CLI refuses a path, a query or credentials in a URL. Today's CLI takes only `http://`; `https://`, checked against the operating system's certificate store, and the socket's path come with D6 ([Roadmap](roadmap.md#phase-3-rex-agent-integration)).
  - `machine`: this machine's name, such as `mac`: the `<machine>` of every agent id it sends ([CLI and API](cli-and-api.md#commands)). `musterd` is reserved for server-generated events and is refused here and in the server's machine-token hash file; an invalid hash-file entry prevents startup.
  - `token_path`, optional: the machine-token file, `token` beside `config.toml` when absent. A leading `~/` is your home directory, and any other relative path starts in the config directory.

  A missing or invalid `config.toml` is bad input (exit 1). A token file that is missing or empty, or that anyone but you can use (any group or other permission bit), makes `muster` refuse to run as not authorized (exit 8).
- Server: `~/.config/muster/musterd.toml`, holding the peer-check mode and its listeners (below), the Tailscale nodes allowed to connect (in `tailscale` mode), the machine-token hash file, the database URL and user, the `[leases]` table (default lease 15 minutes, renewal every 5, reaper every 30 seconds, and `warn_before`, how much lease is left when the holder gets a `lease_expiring` notice, by default one renewal interval, 5 minutes; each field defaults on its own, the renewal interval must be shorter than the lease, and `warn_before` must be longer than zero and shorter than the lease less one renewal interval, so a lease renewed on time never warns, and at least four reaper intervals, so the reaper's check warns before it fails ([below](#health-and-observability))), the notifier batch window (5 seconds), the `[health]` table (`surreal_cgroup`, where SurrealDB's memory is read on Linux, by default `/sys/fs/cgroup/system.slice/muster-surreal.service`, [Memory](#memory); and `backups_expected`, false by default, below), and the push webhooks.

  **A host that should have backups says so.** The [backup checks](#health-and-observability) read `backup.env`, beside `musterd.toml`, and the export directory it names. A host where they can't be read may simply have no backups, so by default the two checks (the last hourly export and its restore test) aren't listed. With `backups_expected = true` they fail instead, naming what couldn't be read, so a `backup.env` that was lost, or never written, doesn't pass for a host without backups. This deployment's PC sets it once it runs a `musterd` that knows the key (a build without it refuses the key, as any unknown key):

  ```toml
  [health]
  backups_expected = true
  ```

  The peer check ([Security](security.md#peer-check-modes)) is `peer_check`, one of `tailscale` (the default, and this deployment's: exactly today's check), `local` or `token`. Each mode takes its own keys and refuses the others', so a key that would be ignored is an error ([Topology](topology.md#peer-check-modes) has the bind rules):

  ```toml
  # tailscale, this deployment's
  bind = "100.99.23.103:7070"
  allowed_peers = ["alans-macbook-pro-1", "acruzdebian"]

  # local: one machine; either listener, or both
  peer_check = "local"
  bind = "127.0.0.1:7070"
  socket = "~/.local/state/musterd/api/musterd.sock"

  # token: behind your own VPN (or bind 127.0.0.1 behind a TLS reverse proxy, without allow_plain_http)
  peer_check = "token"
  bind = "10.8.0.1:7070"
  allow_plain_http = true
  ```

  Today's `musterd.toml` has no `peer_check`, `socket` or `allow_plain_http`, and requires `allowed_peers`; D6 adds them ([Roadmap](roadmap.md#phase-3-rex-agent-integration)).

  Each webhook has one `[push.webhook.<name>]` table. `url` is required and accepts an absolute `http://` or `https://` URL. Use HTTPS when the request leaves the host or a trusted encrypted network. `format` is `muster`, `slack`, `discord` or `ntfy`. It defaults to `muster`, which requires a nonempty `secret`, the HMAC-SHA256 key. The three provider formats refuse `secret`. Use the incoming webhook URL from Slack or Discord, or the ntfy topic URL. For a protected ntfy topic, set ntfy's `auth` query parameter to the authorization header value encoded as URL-safe base64 without padding. [Webhook formats](notices.md#webhook-formats), [ntfy URL authentication](https://docs.ntfy.sh/publish/#query-param).

  ```toml
  [push.webhook.receiver]
  url = "https://hooks.example.net/muster"
  secret = "replace-with-a-long-random-string"

  [push.webhook.phone]
  format = "ntfy"
  url = "https://ntfy.example.net/replace-with-your-topic"
  kinds = ["health", "blocked"]
  min_urgency = "urgent"
  quiet = "23:00-08:00"
  quiet_timezone = "America/Toronto"
  quiet_allow_health_fail = true
  click = "https://tasks.example.net/inbox"
  ```

  Omit `kinds` for all kinds and `min_urgency` for both urgency levels. Omit `quiet` for continuous delivery. `quiet` takes 24-hour times from `00:00` through `23:59` with distinct start and end times and requires `quiet_timezone`, an IANA name such as `America/Toronto`. Without it, `musterd` refuses to start with a message such as `webhook:phone requires quiet_timezone when quiet is set`. `quiet_allow_health_fail` defaults to `false`. Both quiet-hours options require `quiet` when explicitly set. `click` is an absolute HTTP(S) URL and is accepted only with `ntfy`. Unknown keys, formats, notice kinds, urgency values, time zones and malformed values fail configuration at startup. [Webhook filters and quiet hours](notices.md#webhook-filters-and-quiet-hours).

  Only the server operator defines webhooks. An agent selects one by name (`muster push webhook:phone`). Keep `musterd.toml` at mode 600. `musterd` reads it at startup, so changes and credential rotations take a restart (`systemctl --user restart musterd`). When rotating a `muster` signing key, coordinate the change with the receiver. [Webhook destinations](security.md#webhook-destinations).
- **`musterd`'s database password outside systemd.** `musterd` reads it from `$CREDENTIALS_DIRECTORY/musterd.pass`, which systemd's `LoadCredential=` provides. Under another service manager, or started by hand, set `CREDENTIALS_DIRECTORY` to a directory only you can enter (mode 700) holding `musterd.pass` (mode 600): the launchd fallback does this, and so does the single-machine quick start ([Muster without Rex](without-rex.md#a-quick-start-on-one-machine)). The admin socket and its lock file are mode `0600` in `$XDG_RUNTIME_DIR/musterd`, mode `0700`. systemd makes the directory with `RuntimeDirectory=`. Otherwise `musterd` creates it under the configured runtime directory. For now `XDG_RUNTIME_DIR` must be set to an absolute path for the server and admin commands that use or probe its socket. macOS and launchd do not set it: the Mac's plist sets it to `~/.local/run`, mode 700, and those admin invocations must use the same value ([Fallback on the Mac](#fallback-on-the-mac)). Automatic directory selection belongs to D6 ([Roadmap](roadmap.md#phase-3-rex-agent-integration)).
- **Admin socket lock.** `musterd` holds an exclusive lock on `$XDG_RUNTIME_DIR/musterd/admin.sock.lock` from before it binds until after it closes the listener. It leaves the file in place when it exits, and systemd must preserve the directory across stops. Never delete or replace the lock file by hand, even if the socket looks stale. A running or starting instance may still have the file open, and another instance could then lock a different file at the same path.
- Backups: `~/.config/muster/backup.env`, read by `muster-backup.service` (`EnvironmentFile=`): the export directory, the age recipient and the retention counts. `musterd` reads it too, for the export directory; `[health] backups_expected` (above) says what a missing one means.

## Health and observability

- `GET /healthz` returns 200 while the process runs, and `GET /readyz` only when SurrealDB answers a read within 500 ms. Neither needs a machine token. In `tailscale` mode both answer only an allowed Tailscale peer ([Security](security.md#who-can-reach-what)): a refused peer gets 401 (exit 8), and while the Tailscale daemon can't be asked they answer 503 (exit 6). In `local` and `token` modes they answer whoever reaches the listener. They say whether the server and its database are up, and, like every response, carry the version headers (`Muster-API-Version`, `Muster-Schema-Version`, `Muster-Min-CLI-Version`: [CLI and API](cli-and-api.md#the-http-api)); nothing about tasks, agents or tokens.
- Logs are structured JSON lines to journald (`journalctl --user -u musterd`), one per request, with request id, agent, command, latency and result.
- `GET /metrics` serves Prometheus metrics in the standard text format ([below](#metrics)). It needs the machine token, like `/v1`. Nothing has to scrape it: `muster doctor` and the health timer read the same numbers inside `musterd` ([below](#the-health-timer)).
- `muster doctor` runs every check below. A **warn** is printed and still exits 0; any **fail** exits 1. A check that reads something a host may not have (systemd and its lingering, the P7 job's receipts, Tailscale, a cgroup's memory limit) runs only where it has it: on a host or in a mode without it, the check isn't run and isn't listed, so the set of checks a report holds varies and no check level is added ([Versioning](versioning.md#cli-and-server-compatibility)). The exception is a host that says it should have backups (`[health] backups_expected`, [Configuration](#configuration)), where backups that can't be read fail. The Tailscale node keys are checked only in `tailscale` mode. The checks marked "server" come from `GET /v1/doctor` (`DoctorCheck` in `muster-api`), and the health timer runs the same ones every minute, so a change of level reaches its subscribers as a `health` notice without anyone running `muster doctor` ([below](#the-health-timer)).

| Check | Source | Warns when | Fails when |
| --- | --- | --- | --- |
| Server reachable, API and CLI versions | the CLI, `GET /v1/status` | — | unreachable (6), or a version mismatch (7) |
| Clock skew | the CLI, `/v1/status`'s `now` | over 2 s | — |
| Database ready, with its version | server: `/readyz` | — | not ready |
| Schema version | server | — | not the version this `musterd` expects |
| Schema definitions | server: `INFO FOR DB` and `INFO FOR TABLE` against the definitions this `musterd` expects, the startup check repeated | — | any definition missing, extra or changed |
| Stale claims | server: claims whose agent is retired or unseen for longer than a lease | any | — |
| Last hourly export | server: the newest **passed** manifest. A manifest whose `restore-test` failed, or didn't run (`not_run`), has no export and is skipped | older than 2 h | older than 6 h, or there is none; with `[health] backups_expected`, `backup.env` or the export directory can't be read |
| Restore test of the last export | server: the `restore-test` result of the newest manifest whose test ran (a `not_run` one is skipped), and the newest manifest whose test passed | the last passed test is older than 2 h | it failed, the last passed test is older than 6 h, or none has passed; with `[health] backups_expected`, `backup.env` or the export directory can't be read |
| Last P7 copy | server: `copy.time` in the receipt the P7 job writes back over SSH, `~/.local/state/musterd/p7-receipt.json` ([The copy to the P7](backup-and-recovery.md#the-copy-to-the-p7)) | older than 26 h, the receipt records no copy, or it can't be read | — |
| Weekly decrypt drill | server: the same receipt's `drill.result`, the latest drill's, and `drill.passed_time`, which only a drill that passed moves | — | the latest drill failed; no drill has passed in 8 days (one that verified nothing, `not_verified`, doesn't count as a pass) or ever; or the receipt can't be read |
| Free disk on the PC | server | under 20% | under 5% |
| Lingering for `acruzgon` | server: `loginctl show-user acruzgon -p Linger` | — | off |
| `musterd`'s schema at its start | the CLI, on the PC, when the server is unreachable: the same `systemctl --user show musterd -p SubState -p ExecMainStatus`, then the drift report from `journalctl --user -u musterd` | — | the unit is `failed` with status 78: "`musterd` found the schema drifted", with the definitions it named |
| `musterd`'s password file | the CLI, on the PC, when the server is unreachable: `systemctl --user show musterd -p SubState -p ExecMainStatus` | — | the unit loops in `auto-restart` with `243/CREDENTIALS`: "`musterd` can't read `~/.config/muster/musterd.pass`" |
| Clock against the change feed | server: `muster_core::check_clock` | — | the clock is behind the newest versionstamp (writes are refused) |
| Tailscale node keys | server: the LocalAPI's status, `KeyExpiry` of `acruzdebian` and `alans-macbook-pro-1` | a node's key has an expiry | — |
| Conflict rate | server: the metrics' [hour window](#the-hour-window) | commit conflicts over 5% of writes, each write counted once however often it is retried | — |
| Secret scan | server: text written since the last scan | a token-shaped string | — |
| Read latency p95 (N2) | server: `muster_request_duration_seconds` for `ready` and `show`, over the [hour window](#the-hour-window) | either command's p95 is over 50 ms ([below](#latency-against-n2-and-n3)) | — |
| Read latency p99 | server: the same hourly counts for `ready` and `show` | either command's p99 is over 100 ms | — |
| Write latency p95 (N3) | server: the same hourly counts for `claim` (with an id and without) and `close` | either command's p95 is over 100 ms | — |
| Write latency p99 | server: the same hourly counts for `claim` and `close` | either command's p99 is over 200 ms | — |
| Notifier lag p95 | server: `muster_notifier_lag_seconds` over the hour window, with at least 20 notices ([below](#quiet-failures)) | p95 over 15 s | p95 over 60 s |
| Notifier lag p99 | server: the same hourly counts, with at least 100 notices | p99 over 60 s | — |
| Notifier cursor | server: `muster_notifier_cursor_behind_seconds` | a commit has waited over 30 s for the saved cursor to pass it | over 5 min |
| Unread inboxes | server: `muster_inbox_unread` and each agent's push target and last request | an agent with no push target, seen in the last hour, has over 100 unread notices (more than one `muster inbox` answer holds) | — |
| Reaper | server: `muster_reaper_last_success_timestamp_seconds` | its last successful pass is older than four reaper intervals (2 min by default) | older than `[leases] warn_before` (5 min by default), so `lease_expiring` notices are going unsent |
| Store deadline | server: `muster_store_deadline_exceeded_total`, over the hour window | any store call hit the 2-second deadline | 10 or more did |
| Memory against N9 | server: `muster_memory_working_set_bytes` against `muster_memory_limit_bytes`, for `musterd` and for SurrealDB, where each has a limit ([below](#memory)) | a process over 80% of its share | over 95% of it |
| Restarts | server, under systemd: `NRestarts` and `ExecMainStartTimestamp` of `musterd` (`systemctl --user show`) and of `muster-surreal` (`systemctl show`), and the journal's `UNIT_RESULT` for the run that ended ([below](#restarts)) | a unit restarted itself within the hour; the detail names an out-of-memory kill (`oom-kill`) where the journal says so | — |
| Push failures (`push_failures`) | server: `muster_pushes_total` for each `webhook:<name>` target, over the hour window | More than 10% of the webhook's batches were `failed`, `timeout` or `paused`, with at least 10 batches across all four outcomes in the hour. The check excludes `rex` targets, since a push to a sleeping Mac fails by design. [Push adapters](notices.md#push-adapters) | — |
| Health subscribers | server: the subscriptions | no live subscription (one not past its `--until`) names `health`, so a change of level would tell no one ([Notices](notices.md#health-notices)) | — |

### Metrics

`/metrics` is the standard Prometheus text format, so anything that speaks it can scrape it, from any host that reaches `musterd` with the machine token. Counters and histograms count from `musterd`'s start, as Prometheus expects; a scraper takes its own windows. Every label has a bounded set of values: a CLI command from `muster_api::OPERATIONS`, a `Store` method, a notice kind, a push target from `musterd.toml`, or at most 50 agents. The metric names are outside `/v1` and its contract ([CLI and API](cli-and-api.md#the-http-api)), and listed here.

| Metric | Type | Labels | What it measures |
| --- | --- | --- | --- |
| `muster_requests_total` | counter | `command`, `result` | Requests, by the command they serve (`other` for a path that matches none) and result (`ok`, or the problem's code) |
| `muster_request_duration_seconds` | histogram | `command` | Request latency at the server ([below](#latency-against-n2-and-n3)) |
| `muster_store_conflicts_total` | counter | `operation` | Transactions that ended in a commit conflict, by `Store` method |
| `muster_store_retries_total` | counter | `operation` | Retries after a conflict ([Concurrency](concurrency.md#retries-and-timeouts)) |
| `muster_store_deadline_exceeded_total` | counter | `operation` | Store calls that hit the 2-second deadline, retries included, and were cancelled (`StoreError::Unavailable`, exit 6) |
| `muster_transaction_duration_seconds` | histogram | `operation` | Time inside the store, per call |
| `muster_lease_renewals_total` | counter | `result` | Renewals that extended a live lease, and those that revived an expired claim |
| `muster_lease_expiries_total` | counter | — | Claims ended as `expired` |
| `muster_notices_total` | counter | `kind` | Notices written into inboxes |
| `muster_pushes_total` | counter | `target`, `result` | Recipient batch outcomes by target (`rex` or `webhook:<name>`). Attempts count as `ok`, `failed` or `timeout`, with HTTP 429 counted as `failed`. An eligible batch skipped during the resulting pause counts as `paused`. Batches dropped by filters or quiet hours have no outcome in this counter. [Webhook rate limits](notices.md#webhook-rate-limits) |
| `muster_notifier_lag_seconds` | histogram | — | From a commit's versionstamp to its notice written in the inbox ([below](#quiet-failures)) |
| `muster_notifier_cursor_behind_seconds` | gauge | — | How long the oldest commit to `task` or `event` that `musterd` made, and the saved cursor hasn't passed, has waited; 0 when there is none ([below](#quiet-failures)) |
| `muster_inbox_unread` | gauge | `agent` | Unread notices in each inbox |
| `muster_reaper_last_success_timestamp_seconds` | gauge | — | When the reaper last finished a pass without error, in Unix seconds |
| `muster_memory_working_set_bytes` | gauge | `process` | `musterd`'s and SurrealDB's memory ([below](#memory)) |
| `muster_memory_limit_bytes` | gauge | `process` | Each process's share of N9, where it has a limit |
| `muster_backup_last_export_timestamp_seconds` | gauge | — | The time of the newest **passed** hourly export, from its manifest; failed and `not_run` manifests are skipped |
| `muster_backup_last_restore_test_timestamp_seconds` | gauge | — | The newest export whose `restore-test` passed, from its manifest |

The two backup gauges are equal: `muster-backup` keeps an export only once its restore test has passed, so the newest export and the newest passed test come from the same manifest. Both stay, since they would part if an export were ever kept without its test.

#### The hour window

A check over "the last hour" needs the counts of one hour, and `/metrics` holds counts since the start. `musterd` keeps, in memory, a copy of every counter and histogram once a minute, for the last 61 minutes; an hour's figure is the newest copy less the one 60 minutes older. `muster doctor` and the health timer read it, so neither waits an hour, and nothing outside `musterd` has to keep a history. The copies go with a restart: until `musterd` has run an hour the window covers the time since its start, and the check says so in its detail ("over the last 12 min, since `musterd` started"). Reading `/metrics` twice, an hour apart, from `muster doctor` was the alternative, and would make every run take an hour.

#### Latency against N2 and N3

- **What is timed.** `metrics::layer`, around every route, times each request in `musterd` from its arrival to its answer: the peer and token checks, the handler and its store calls. `/v1/stream`, which never ends, and an `inbox` request with `wait`, which is held by design, are counted but not timed.
- **The buckets** are 5, 10, 20, 30, 40, 50, 60, 75, 100, 125, 150, 200 and 250 ms, then 0.5, 1, 2.5 and 5 s. The p95 checks use edges at 50 ms and 100 ms. The p99 checks use 100 ms and 200 ms, twice the respective p95 targets.
- **How the checks are judged.** The hour's bucket counts give an exact comparison at each threshold. The read p95 is over 50 ms when fewer than 95% of that command's requests finished within the `le="0.05"` bucket. The read p99 uses 99% at `le="0.1"`. The write checks use 95% at `le="0.1"` and 99% at `le="0.2"`. Each read or write check warns if either of its commands crosses the threshold with at least 100 requests in the hour.
- **What a warning means.** The time in `musterd` is a lower bound on what a client sees, which includes the network, Tailscale and the CLI's own start. A p95 warning means the server alone exceeded N2's at-home target or N3's target. An hour without a p95 warning leaves the client-side targets unverified. A p99 warning flags a watched value. N2 and N3 specify p95 targets. Gate 1 and the load test measure latency from the client. N2's 250 ms away-from-home target isn't checked because the server can't tell where the client is. The Phase 4 load test could measure it from a client away from home. [Testing](testing.md)

#### Latency and lag check details

`muster doctor` and `GET /v1/doctor` report a level and a detail for each check. Each detail shows the check's own percentile and sample count for each command it checks, or for notifier lag. Below the sample minimum, the detail gives the count and says "too few requests to judge p95" or "too few requests to judge p99" for that command, or uses "notices" for the lag checks. An hour with no samples reports `ok` for all six checks, with the applicable "too few" message and a count of `(0)` for each command and for the notifier.

A latency check's detail may end with a note of the time it covers, in parentheses, such as `(over the last hour)` or, soon after a start, `(over the last 12 min, since musterd started)` ([The hour window](#the-hour-window)). The examples below leave it off.

The displayed estimates are interpolated within their buckets, as Prometheus' `histogram_quantile` does, and can sit above the true server-side percentile. The threshold decisions are exact because the thresholds lie at bucket edges.

| Check | Level | Example detail |
| --- | --- | --- |
| `read_latency` | `ok` | `ready p95 24 ms (1520 requests); show: too few requests to judge p95 (37)` |
| `read_latency_p99` | `ok` | `ready p99 42 ms (1520 requests); show: too few requests to judge p99 (37)` |
| `write_latency` | `ok` | `claim p95 74 ms (240 requests); close: too few requests to judge p95 (0)` |
| `write_latency_p99` | `warn` | `claim p99 215 ms (240 requests); close: too few requests to judge p99 (0)` |
| `notifier_lag` | `ok` | `p95 12 s (120 notices)` |
| `notifier_lag_p99` | `warn` | `p99 72 s (120 notices)` |

#### Quiet failures

What fails without an error anyone sees, each with its check in the table above:

- **The notifier's lag.** For each notice that comes from the change feed, the time from its commit's versionstamp (the wall clock in Unix milliseconds, [ADR 0004](decisions/0004-notifications-from-the-change-feed.md)) to its row written in the inbox; both are the server host's clock. It is normally the batch window, 5 seconds, plus a poll. The scans' notices (`lease_expiring`, a deferral's `ready`, the `ready` of a start with no cursor) come from no commit and aren't measured. Its buckets are 1, 2.5, 5, 7.5, 10, 15, 20, 30, 60, 120 and 300 s, with edges at 15 s and 60 s for the p95 check and at 60 s for the p99 check. With fewer than 20 notices in the hour, the p95 check reports `ok` with "too few notices to judge p95". With fewer than 100 notices, the p99 check reports `ok` with "too few notices to judge p99".- **The cursor's age.** How long the oldest commit that the saved cursor hasn't passed has waited, 0 when there is none. `musterd` keeps in memory the instant just before it sends each commit that writes `task` or `event`, the tables with a change feed (a commit's versionstamp is taken at or after that instant, on the same clock), and drops it once a saved cursor passes it. An idle server's cursor doesn't move, because nothing changed, so measuring the cursor against now would take it for a stuck notifier; and measuring it against the newest commit would read the first commit after an idle hour as an hour behind, for the seconds until its batch is delivered. A commit to a table with no change feed (an agent's `last_seen`, a `request` row, an inbox's read position) is never passed by the cursor, so it isn't kept. After a restart `musterd` keeps nothing from before it, and the lag measures what the notifier re-reads.
- **Unread inboxes.** Counted on each pass of the health timer, one series per agent that isn't retired and has unread notices, the 50 deepest; the rest are summed under `agent="other"`, which no agent id can be, since every id has a `:`. N4 has 20 agents at once, and retired agents are dropped. An agent with a push target is told by push and may never read its inbox, so the check looks only at agents without one.
- **The reaper's last successful pass.** A reaper that stops returns no expired lease to ready, though `ready` still lists them (F4), and sends no `lease_expiring` notice. Until its first pass after a start, its age counts from `musterd`'s start, so a restart doesn't read as a reaper that never ran.
- **Store calls that hit the deadline** ([Concurrency](concurrency.md#retries-and-timeouts)): each is an exit 6 that an agent retried or gave up on.
- **Memory against N9** ([below](#memory)), and a unit the kernel killed at its limit and systemd restarted ([below](#restarts)).
- **Webhook batches that stay in the inbox.** Failed and timed-out pushes and batches skipped during a rate-limit pause are logged by target name. The `push_failures` check counts all three outcomes together. Notices in those batches remain available in the inbox. [Webhook rate limits](notices.md#webhook-rate-limits).
- **The backups' ages.** From the manifests in the export directory, which `muster-backup` writes beside each export and `musterd` reads ([Backup](backup-and-recovery.md#how-an-export-is-made)). An hour whose export failed its restore test, or wasn't taken (`"restore_test": "not_run"`: the database stayed busy, or the run was stopped), is a missed hour, so the ages keep growing. The P7 copy and the weekly drill keep their receipt in `musterd`'s state directory, `p7-receipt.json`.

#### Memory

N9 gives each unit a share, its `MemoryMax=` ([above](#services-on-the-pc)), and the check compares each process's working set with it.

- **On Linux,** both come from cgroup v2. `musterd` finds its own cgroup in `/proc/self/cgroup`, and reads SurrealDB's at `/sys/fs/cgroup/system.slice/muster-surreal.service/`, this deployment's, which `musterd.toml`'s `[health] surreal_cgroup` changes. The working set is `memory.current` less `memory.stat`'s `inactive_file`, as Kubernetes' kubelet counts it, so the page cache the kernel would reclaim first doesn't count; the limit is `memory.max`. The three files are readable by any user (checked on the PC, systemd 257: `-r--r--r--`, and `-rw-r--r--` for `memory.max`), and `ProtectSystem=strict` leaves `/sys` readable. The working set never goes below zero, as in cAdvisor, from which kubelet takes it. A cgroup with no limit (`memory.max` is `max`) has no share to compare with: the working set is exported, the limit isn't, and the check isn't run for that process. Where `musterd` isn't in a cgroup of its own, it exports its resident size from `/proc/self/status` (`VmRSS`). Where the `surreal_cgroup` path doesn't exist (SurrealDB isn't that systemd unit), SurrealDB's memory isn't measured, since `musterd` doesn't know its process id; that doesn't stop `musterd` starting.
- **On macOS** there are no cgroups, and launchd gives neither process a limit like `MemoryMax=`. `musterd` exports its own physical footprint (`proc_pid_rusage`'s `ri_phys_footprint`, the figure Activity Monitor shows), with no limit, so the check isn't run there. SurrealDB's footprint could be read the same way, since both run as the same user, but `musterd` doesn't know its process id, so it isn't measured; `ps -o rss= -p <pid>` gives it by hand. In this deployment the Mac is only the fallback host.

##### SurrealDB at N4's scale

Measured for O1 on 2026-12-09 ([issue #106](https://github.com/aacruzgon/muster/issues/106)), with SurrealDB 4.0.1 started as the unit starts it (the wrapper, the flags, the 128 MiB cache and 64 MiB memtable on the data path) in a transient user unit on the PC, under `MemoryMax=768M` and, as the control, with no limit; `musterd` ran under a copy of `musterd.service` with only its paths changed. The data was N4's: 502,954 tasks in 78 projects (`latency.py seed`, topped up after two seeds stopped on store deadlines, below), 4.6 GB on disk. The PC was running CI throughout (load 4 to 29). Memory is the cgroup's: `anon` (what can't be reclaimed), the working set as [above](#memory), and swap.

| What ran | No limit | Under `MemoryMax=768M` |
| --- | --- | --- |
| Started on the data, idle | — | 382 MiB charged, 346 MiB anon |
| Gate 1's mix: 1,000 each of `ready`, `show`, claim and close over HTTP | — | anon 480 MiB, 9 MiB swapped; p95 28.6, 17.1, 14.3 and 26.0 ms |
| `migrate`'s export of the whole database (2.4 GB), as the hourly export does | — | at the limit with page cache, nothing swapped |
| 2,000 searches in one project, 8 at once | anon up to 1,029 MiB, working set 1,364 MiB; p50 488, p95 1,354 ms | all answered; p50 532, p95 1,423 ms; **272 MiB swapped** |
| 2,000 searches, half across every project, 8 at once | anon up to 1,101 MiB | **516 MiB swapped** |
| The seed, about 600 writes/s (N4's peak is 5) | anon up to 865 MiB, working set 1,172 MiB | at the limit throughout, anon up to 690 MiB |

- **The cache and memtable settings don't keep SurrealDB under 768 MiB.** Its anon memory alone, which no reclaim can free, reaches 0.9 to 1.1 GB under search. Under the limit, the PC's kernel moved the excess to swap: the PC has 16 GiB of swap, and the unit sets no `MemorySwapMax=`, so `MemoryMax=` bounds SurrealDB's RAM and nothing bounds its swap. Searches were 5 to 9% slower for it. On a host without swap, the same load is an out-of-memory kill and a restart.
- **`musterd` held at 60 MiB** through the seed, and **grew to 467 to 488 MiB** after the search bursts, which it kept.
- **Not memory:** a search across every project for a common word took the store's whole 2-second deadline and failed (exit 6) with or without a limit, and in one project it took 0.3 to 1 s alone. Both seeds lost writes to the same deadline (128 failed requests under the limit, 34 with none) in bursts on a loaded PC, as Gate 1's write stalls did ([#101](https://github.com/aacruzgon/muster/issues/101)). SurrealDB's open files peaked at 93.
- **The decision, open:** keep `768M` and let SurrealDB swap (N9's RAM holds; the memory check would sit near its fail level); or split N9's 2 GB as `MemoryMax=1408M` for SurrealDB (its 1,101 MiB of anon, about 150 MiB of kernel memory and some page cache) and `496M` for `musterd`, the same 1,904 MiB, which needs `musterd`'s growth under search understood first; or raise N9.

#### Restarts

A unit that the kernel kills at its `MemoryMax=`, or that crashes, is restarted by systemd (`Restart=always` for `musterd`, `Restart=on-failure` for `muster-surreal`), and nothing else shows it.

- **What is read.** Each unit's `NRestarts`, the automatic restarts since its last other start (at boot, by hand, or a deploy's `systemctl start`, each of which resets it), and `ExecMainStartTimestamp`. A unit with `NRestarts` above 0 whose main process started within the hour restarted itself in the hour; that needs no history in `musterd`, so it holds across `musterd`'s own restart, which the health timer's first pass then reports.
- **Why not `Result`.** systemd sets a unit's `Result` back to `success` on every start, an automatic restart included (`service_start` in systemd's `src/core/service.c`), so after the restart it no longer says `oom-kill`. Nor does the cgroup's `memory.events`: systemd removes the cgroup while the unit waits to restart, and its `oom_kill` count starts again at 0. The cause is in the journal instead, as the entry systemd writes when the run failed, with `UNIT_RESULT=oom-kill`, and the detail names it.
- **Which journal is readable.** `musterd`'s entries are in your user journal, which `musterd` reads (`journalctl --user -u musterd`). `muster-surreal`'s are in the system journal, which only root and the `systemd-journal` and `adm` groups read, and `acruzgon` is in neither (checked on the PC on 2026-11-26), so for SurrealDB the detail says it restarted and gives `sudo journalctl -u muster-surreal` for the cause.
- **On macOS,** launchd sets no memory limit like `MemoryMax=`, so there is no out-of-memory kill to name, and the check runs only under systemd: on Linux without it, and on macOS, it isn't run.

### The health timer

`musterd` runs the server's checks itself, every 60 seconds, and turns each change of a check's level into a `health` notice ([Notices](notices.md#health-notices)).

- **Why in `musterd`.** It works the same under systemd, under launchd and started by hand, with nothing else to install, and needs no machine token on the server's host ([ADR 0007](decisions/0007-muster-outside-this-setup.md)). A systemd or launchd timer running `muster doctor` was the alternative: a unit for each service manager, and a CLI with a token on the server's host.
- **What it sends.** A notice when a check's level changes: from `ok` to `warn` or `fail`, between `warn` and `fail`, and back to `ok`, once. A level that holds sends nothing more, however many passes see it. Warn counts as well as fail, since most quiet failures are warns. The checks over the hour window change level slowly by construction, so a check doesn't flap from pass to pass.
- **What it remembers.** The last level of each check, in memory. After a restart every check starts at `ok`, so the first pass sends a notice for each check that isn't `ok`, once, with `ok` as the level it left, and nothing for one that is.
- **What it can't see.** The CLI's own checks (reachability, versions, clock skew) and the rows for a server that is down (status 78, `243/CREDENTIALS`): a `musterd` that isn't running can send nothing. Agents meet those as exit 6 within 3 seconds (N7), and `muster doctor` on the server's host names the cause. A watchdog outside `musterd` (a systemd `OnFailure=` unit, or a timer on another host, that runs `muster doctor` and tells someone) isn't added now: it is an open item to revisit at Gate 3 ([Roadmap](roadmap.md#phase-3-rex-agent-integration)).
- **What it refreshes.** The gauges that need a read, the unread inboxes, the memory and the backups' ages, are updated on each pass, so a scrape of `/metrics` makes no store read.

### Not added

- **No Prometheus or Grafana on the PC.** They would take memory and disk on a machine that is already over-committed: Muster's 2 GB (N9) sits beside the CI runners' shared budget and the PC's other work. `/metrics` stays the standard text format, so anyone can scrape it from another machine.
- **No OpenTelemetry or distributed tracing.** There is one server and one database, so a request never crosses services; its `X-Request-Id`, echoed in the answer and written in `musterd`'s one log line for it, answers what a trace would.

## Install and update

- One Rust workspace builds `muster` for `aarch64-apple-darwin` and `x86_64-unknown-linux-gnu`, and `musterd` for both, since the fallback host runs it on the Mac under launchd. Binaries go to `~/.local/bin` on each machine, as `rex-agent` does today.
- **Install, once, with sudo: [`deploy/install-pc.sh`](../deploy/install-pc.sh).** From a checkout on the PC, `sudo bash deploy/install-pc.sh --dry-run` prints every change and makes none (it runs without sudo too), and `sudo bash deploy/install-pc.sh` makes them. Each step is skipped when it is already done, so the script can be run again. In order:
  1. `musterd` and `muster` in `~/.local/bin`, built from the checkout as `acruzgon` if they aren't there (`cargo xtask deploy` replaces them later);
  2. the `muster` system user, `/opt/muster` and `/var/lib/muster` (root's, mode 755; the unit's `StateDirectory=` makes `/var/lib/muster/surreal`, `muster`'s, mode 700) and `/etc/muster` (mode 700);
  3. the root password, `/etc/muster/root.pass` (mode 600, owned by root), before `muster-surreal` first starts, since it creates the root user from it; and in `~/.config/muster` (mode 700), `musterd.pass`, `admin.pass` and `backup.pass` (mode 600) and `musterd.toml`, bound to the PC's tailnet address, each written only if missing, with random single-line passwords ([Security](security.md#surrealdb-credentials));
  4. SurrealDB at `/opt/muster/surreal-4.0.1`, from the release's tarball checked against the SHA-256 that CI pins; the wrapper `/opt/muster/muster-surreal-start`; `muster-surreal.service`, enabled with the time daemon's wait unit (`systemd-time-wait-sync.service`) and started. A changed unit or wrapper restarts a running SurrealDB, which `musterd` rides out by reconnecting;
  5. `age` 1.4.0 at `/opt/muster/age-1.4.0/age`, from the release's tarball checked against its SHA-256, and the link `/opt/muster/age` to it. The backups' post-quantum key needs `age` 1.3.0 or later, and Debian 13's package is 1.2.1, which the script leaves alone: `muster-backup.service`'s `PATH` has `/opt/muster` before `/usr/bin`, so the job runs the pinned one, and a new version moves the link without a change to the unit or `backup.env`. `/opt/muster` isn't on a login shell's `PATH`, so check the installed one by its path: `/opt/muster/age --version`. The same step installs `/opt/muster/p7-gate`, the only thing the SSH key of the Mac's P7 copy job can run ([Security](security.md#the-p7-copy-job));
  6. lingering for `acruzgon` (`loginctl enable-linger acruzgon`), and `mkdir -p ~/.claude/rex-agent`, so `musterd`'s `ReadWritePaths=-%h/.claude/rex-agent` finds it at the first start;
  7. `musterd admin define-users`, as root, which defines the namespace, the database as `STRICT` and the three users ([Security](security.md#surrealdb-credentials)): the script runs `/home/acruzgon/.local/bin/musterd --config /home/acruzgon/.config/muster/musterd.toml admin define-users`, since root's mode `0600` `/etc/muster/root.pass` needs root, and the explicit config path selects the user's config and adjacent password files despite root's home. It signs in at SurrealDB's loopback HTTP `/signin` and sends the definitions to `/sql`. Then `musterd admin migrate`, as `acruzgon`, applies the schema, unless `musterd` is already running (an update's migration is the deploy's);
  8. `musterd.service` in `~/.config/systemd/user`, enabled and started;
  9. the checks under the unit: `musterd` reaches Tailscale's LocalAPI socket for WhoIs (`/healthz`, asked from the PC's own tailnet address, answers `ok`, where a `musterd` that can't ask the daemon answers 503), and `musterd admin token rotate` writes `~/.local/state/musterd/machine-tokens.toml`, mode 600: the PC's token into `~/.config/muster/token`, and the Mac's into `~/.config/muster/mac.token`, for you to move to the Mac, each only if it has none. It writes the PC's `config.toml` if it has none (`machine = "pc"`);
  10. [`setup-runner.sh`](../deploy/ci-runner/setup-runner.sh) again for runner instances 1, 2 and 3, now that `/var/lib/muster` and `/etc/muster` exist, so CI's jobs can't see them ([issue #9](https://github.com/aacruzgon/muster/issues/9)); `--skip-runners` leaves them.
- **Bumping `age`.** The pin is `AGE_VERSION` and `AGE_SHA256` in [`install-pc.sh`](../deploy/install-pc.sh); keep it the same as the release CI installs for the backup tests ([`ci.yml`](../.github/workflows/ci.yml)). To move to a new release:
  1. read its [release notes](https://github.com/FiloSottile/age/releases), and never go below 1.3.0, the first with post-quantum keys;
  2. take the SHA-256 of `age-v<version>-linux-amd64.tar.gz` from `gh api repos/FiloSottile/age/releases/tags/v<version> --jq '.assets[] | [.name, .digest] | @tsv'`, and check that `sha256sum` of a download gives the same;
  3. change both pins, and the version where the script's header and the list above name it, in one pull request;
  4. once it is merged, run `sudo bash deploy/install-pc.sh --skip-runners` on the PC. It installs the new release beside the old one and moves the link, so the next backup uses it. To go back, point the link at the old directory: `sudo ln -sfn age-<old version>/age /opt/muster/age`.
- **Install, once, by hand in the Tailscale admin console:** disable key expiry for the PC (`acruzdebian`) and the Mac (`alans-macbook-pro-1`). A node key expires 180 days after its node was added ([spike P0.8](spikes/p0-8.md)): the PC's on **2027-04-04** and the Mac's on **2027-06-01**. An expired key takes the node off the tailnet until someone logs it in again, and the Mac then can't reach `musterd`. `muster doctor` warns while either key has an expiry.
- `cargo xtask deploy` ([`xtask/src/deploy.rs`](../xtask/src/deploy.rs)), run on the Mac, builds `HEAD` for the Mac, sends `HEAD` to the PC over SSH (`git archive`, into `~/.cache/muster-deploy`) and builds it there, then **stops `musterd`, puts the new binaries in `~/.local/bin`, runs `musterd admin migrate`, starts the new `musterd` and waits for `/readyz`**, all in one SSH session. The CLI and `musterd` on the Mac are updated last, so client and server never drift. It refuses a working tree with changes, since the PC builds `HEAD`. The PC builds its own binaries because it is `x86_64-unknown-linux-gnu`: cross-compiling SurrealDB's C dependencies from the Mac would need a Linux toolchain there. `--dry-run` prints the steps and runs none; `--server-only` leaves the Mac alone; `--host` (default `acruzgon@acruzdebian`, or `MUSTER_DEPLOY_HOST`), `--unit`, the server's directories and `--ready-timeout` (default `2m`) point it at a stand-in.
  - On the first upgrade to a version that uses `admin.sock.lock`, stop the old server before using the new admin commands or starting a new server. The old process does not take the lock.
  - **Why stop first** ([review Q5](reviews/surrealdb-docs.md#q5-migrations-while-musterd-is-running)): a migration that replaces an index (`DEFINE INDEX OVERWRITE`) holds other sessions' writes to its table while it builds, for up to 60 seconds, and an old `musterd` still running would keep writing rows the new schema may refuse. With `musterd` stopped, nothing else writes while the schema changes, and the new binary's schema check passes at its first start.
  - **Schema 2 builds an index over every existing task.** The migration uses `CONCURRENTLY` so SurrealDB returns control to the migration runner while the build proceeds. The runner waits for the index to be ready before recording the migration, with a 15-minute settle timeout. On the Mac, 500,000 tasks (N4's scale) built in about 0.6 s. A build that a SurrealDB restart interrupts resumes by itself: in a test killed a third of the way through, it was ready about a minute after the restart. Running `migrate` again waits for it.
  - **What agents see** is a short outage: commands exit 6 (unreachable) while `musterd` is down, as for any restart ([Topology](topology.md#when-something-is-down)). Leases of 15 minutes outlast it, so no claim is lost; a renewal that fails during the deploy succeeds at the next turn.
  - **If the new `musterd` finds the schema drifted,** it exits with status 78 and stays down, and the deploy reports that from the unit, with its journal's last lines, instead of waiting out `/readyz`.
  - **If the migration fails,** the deploy stops and leaves `musterd` stopped, since neither binary's schema check would pass on a half-migrated schema. Migrations only go forward: fix the migration and deploy again, or restore the export `migrate` took first ([Versioning](versioning.md#schema-migrations)).
  - **Pre-migration exports keep the last three.** Before writing a new one, `migrate` deletes all but the newest two completed regular `pre-migrate-*.surql` files in the exports directory, by their UTC timestamp names. Other files are untouched. A failure to prune stops the migration with exit 1. These files are plaintext at mode `0600`, unlike hourly encrypted backups ([Backup](backup-and-recovery.md#pre-migration-exports)); the full admin exit codes are in [CLI and API](cli-and-api.md#administration).

### Fallback on the Mac

While the PC is out of service, the Mac can run SurrealDB and `musterd` under launchd, as LaunchAgents of the user, from a restored export ([Backup](backup-and-recovery.md#restore)). [`deploy/install-mac.sh`](../deploy/install-mac.sh), run as yourself from a checkout (`--dry-run` first), installs everything but doesn't load it, and prints the commands that start the fallback. Both plists carry `Disabled`, so launchd doesn't load them at the next login from `~/Library/LaunchAgents`: starting the fallback is `launchctl enable gui/<uid>/<label>` then `launchctl bootstrap`, and ending it is `launchctl bootout` then `launchctl disable`. It asks for sudo once, for `/etc/muster/root.pass`.

- **The plists**, [`com.alancruz.muster-surreal.plist`](../deploy/launchd/com.alancruz.muster-surreal.plist) and [`com.alancruz.musterd.plist`](../deploy/launchd/com.alancruz.musterd.plist), keep the units' substance in launchd's terms: the pinned SurrealDB at `~/.local/opt/muster/surreal-4.0.1` with the same flags and cache sizes; the root password through the same wrapper; `KeepAlive` restarting a job that exits non-zero, after `ThrottleInterval`, 2 seconds; and SurrealDB's stop deadline, `ExitTimeOut` 30 seconds. Logs go to `~/Library/Logs/musterd.log` and `muster-surreal.log`.
- **Exit 78 leaves a job down.** launchd has nothing like `RestartPreventExitStatus=`, so each job runs under [`launchd-run`](../deploy/launchd/launchd-run), which passes on launchd's `SIGTERM`, exits 0 when the job exits 78, so launchd doesn't restart it, and passes on any other status, a crash's included. The log holds the report once.
- **`PATH` for `CliWhoIs`** ([issue #27](https://github.com/aacruzgon/muster/issues/27)). On macOS `musterd` asks the Tailscale client, `tailscale whois`, who each peer is, and launchd's own `PATH`, `/usr/bin:/bin:/usr/sbin:/sbin`, has no `tailscale`. The plist sets `~/.local/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin`: the app's "Install CLI" puts `tailscale` in `/usr/local/bin`. A setting naming the binary in `musterd.toml` was the alternative; `PATH` needs no change to `musterd`. Run once on the Mac against the real client (Tailscale 1.106.3, 2026-12-09), with the plist's environment and launchd's: with launchd's `PATH`, every request, `/healthz` included, was answered 503 ("can't ask Tailscale who this node is"); with the plist's, the Mac and the PC both got 200, and with the Mac left out of `allowed_peers` it got 401. The Mac's node is `alans-macbook-pro-1` in WhoIs's `ComputedName`. Each connection runs the client once, which put `/healthz` from the PC at 41 to 74 ms, against 10 to 15 ms for the network alone, so the fallback is likely over N2's 50 ms at p95.
- **Credentials without `LoadCredential=`.** `musterd`'s `CREDENTIALS_DIRECTORY` is `~/.config/muster` itself, mode 700, with `musterd.pass` mode 600 ([Configuration](#configuration)). SurrealDB's is `~/.config/muster/surreal-credentials`, mode 700, holding a copy of the root password, `root.pass`, mode 600; `define-users` reads root's copy, `/etc/muster/root.pass`, and the script keeps the two the same.
- **`XDG_RUNTIME_DIR`** is `~/.local/run`, mode 700, for the admin socket; admin commands take the same value: `XDG_RUNTIME_DIR=~/.local/run musterd admin migrate`.
- **No memory limit**: launchd has nothing like `MemoryMax=` ([Memory](#memory)).

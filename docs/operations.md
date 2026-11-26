# Deployment and operations

`musterd` and SurrealDB are two processes on one server host, Linux or macOS, under whatever service manager it has (systemd or launchd). **This deployment** runs them on the Debian PC as two services: SurrealDB as a hardened system service, and `musterd` as a user service. `musterd` runs as your user (`acruzgon`) because its `rex` push adapter runs `rex-agent tell`, which needs your SSH keys and your Claude Code session sockets ([Notices](notices.md#push-adapters)). The webhook adapter and the inbox need neither, but `rex` stays the best-supported way to push a notice, so the user stays.

**What only the `rex` adapter needs.** Three of this deployment's settings are there for `rex-agent tell` alone: `musterd` running as `acruzgon`, no `PrivateTmp=`, and `ReadWritePaths=-%h/.claude/rex-agent` ([below](#services-on-the-pc)). A deployment that doesn't use the `rex` adapter (its agents read their inboxes, or push through webhooks) can tighten all three: run `musterd` as a dedicated user with no SSH keys and no Claude Code sessions, as `muster-surreal` runs as `muster`; set `PrivateTmp=yes`; and drop the `ReadWritePaths=` entry, so `musterd` writes nothing but its state and runtime directories. The rest of the hardening is unchanged. An agent there that sets `muster push rex` anyway gets a push that fails at each batch and is logged and counted; its notices still wait in its inbox ([Notices](notices.md#push-adapters)).

## Services on the PC

This deployment's units. Another host keeps their substance (the pinned SurrealDB, the bounded memory, the credentials never on the command line, the schema check and exit 78, the restart policy) in its own service manager's terms.

| Unit | Kind | Runs as | Data and state |
| --- | --- | --- | --- |
| `muster-surreal.service` | system | dedicated user `muster` | `/var/lib/muster/surreal` (SurrealKV), on the internal NVMe |
| `musterd.service` | user, with lingering on | `acruzgon` | `~/.local/state/musterd/` (`StateDirectory=musterd`): the machine-token hashes (`machine-tokens.toml`), the notifier's cursor and the P7 job's receipts. Logs go to journald; idempotency records are `request` rows in SurrealDB |
| `muster-backup.timer` | user | `acruzgon` | Hourly exports in `~/.local/share/muster/exports/` ([Backup](backup-and-recovery.md)); it owns the exports, not `musterd` |

- **`muster-surreal`** pins the SurrealDB version: the binary sits at `/opt/muster/surreal-<version>` and the unit starts that exact path. It is hardened with `ProtectSystem=strict`, `ProtectHome=yes`, `NoNewPrivileges=yes` and `PrivateTmp=yes`, which suit a system unit with its own user. `ProtectSystem=strict` makes `/var/lib` read-only unless the unit names the directory, so it sets `StateDirectory=muster/surreal`, which creates `/var/lib/muster/surreal` owned by `User=muster` and is the only place it writes.
  - **It starts after time sync**: `Wants=time-sync.target` and `After=time-sync.target`, with `systemd-time-wait-sync.service` enabled, since the target alone doesn't wait for a sync. The PC runs systemd-timesyncd, and that wait unit is already enabled there (checked at Gate 0: `NTPSynchronized=yes`). Versionstamps are the wall clock, and a SurrealDB started on a clock that is behind would mint stamps below ones the notifier already delivered ([ADR 0004](decisions/0004-notifications-from-the-change-feed.md)). timesyncd slews small offsets and steps large ones; once the clock is synced, a forward step larger than the notifier's 5-second overlap, the case `musterd`'s clock guard can't see, takes a manual clock change or a long loss of sync. chrony with `makestep 1 3` would confine steps to boot, if that ever matters.
  - **Its stop has a deadline**: `TimeoutStopSec=30s`, then `SIGKILL` (`SendSIGKILL=yes`, systemd's default). P0.4 saw a graceful stop of 4.0.1 hang twice in about 30, after `Web server stopped. Bye!`, and a second `SIGTERM` didn't end it; its `SIGKILL` runs lost no acknowledged commit.
  - **It gives the initial root user on every start**, so a new data directory, at setup or in a restore, has a root to sign in as ([Security](security.md#surrealdb-credentials)). `LoadCredential=root.pass:/etc/muster/root.pass` copies the password file, which systemd reads as root, and `ExecStart=` runs a small wrapper, `/opt/muster/muster-surreal-start`, that sets `SURREAL_USER=root` and `SURREAL_PASS` from `$CREDENTIALS_DIRECTORY/root.pass` and `exec`s the pinned binary. The password is never on the command line. SurrealDB ignores the two once a root user exists.
  - **Its memory is bounded** (N9, [review Q6](reviews/surrealdb-docs.md#q6-surrealkvs-memory-defaults-and-n9)). Left alone, SurrealKV sizes its block cache to half the machine's memory less 1 GiB (30.4 GiB on the PC) and its memtable to 1 GiB. The unit sets `MemoryMax=768M` as the hard bound, and the two sizes explicitly on the data path, `?block_cache_capacity=134217728&max_memtable_size=67108864` (a 128 MiB cache and a 64 MiB memtable), so they don't depend on how 4.0 derives them from the limit (at 768M it would choose a 64 MiB memtable and leave the cache at its 16 MiB floor). Why 768M, for now: N9 allows the server 2 GB, SurrealDB and `musterd` together. SurrealDB's final share, and its cache, are decided with the search method (the S7 spike, paused); until then it keeps 768 MiB (about 805 MB), with the 128 MiB cache and the 64 MiB memtable, and `musterd` gets the rest, about 1.2 GB, under a `MemoryMax=` of its own (below). Within the 768M, SurrealDB used about 250 MB just after start on the PC, so the cache and the memtable leave over 300 MB for queries, exports and index builds. At the limit the kernel first reclaims the unit's page cache and then kills SurrealDB, which is a crash that SurrealKV's log survives (N5), and the unit restarts it (`Restart=on-failure`). Phase 4's load test measures both processes at N4's scale; if SurrealDB nears the limit, the cache is what shrinks first.
  - **Its command line**, in an excerpt of the unit, with the capability flags of [Security](security.md#surrealdb-credentials) (the binary takes `surreal start`, not the manual's `surreal db start`; [review N18](reviews/surrealdb-docs.md#notes)). A flag with a value list takes it after `=`, or the list would take the data path too:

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
      'surrealkv:///var/lib/muster/surreal?block_cache_capacity=134217728&max_memtable_size=67108864'
    ```
- **`musterd`** sets `Restart=always` and `RestartSec=2`, and `RestartPreventExitStatus=78`, so the one exit that a restart can't cure, a drifted schema (below), leaves it down. A user unit accepts the directive (systemd 257 on the PC, with the hardening below: exit 78 left the unit `failed` with no restart, and exit 1 still restarted). A user unit can't be ordered after a system unit, so `musterd` waits for SurrealDB itself, retrying the connection with backoff, and `/readyz` stays failing until it connects. When it connects, and on every new store connection, it runs the clock guard, and the notifier repeats the check on every poll against the newest stamp it has seen: while the PC's clock is behind the newest versionstamp in the feed, it refuses writes (exit 5) and `/readyz` fails. It binds its tailnet address with `IP_FREEBIND` (Linux only), so it can start before Tailscale has brought the address up ([Topology](topology.md#addresses-and-ports)).
  - **Its memory is bounded too** (N9): `MemoryMax=1136M`, what SurrealDB's `768M` leaves of the 2 GB (the two come to 1,904 MiB, or 1,996,488,704 bytes: just under 2 GB, which N9 means as 2 × 10⁹ bytes), and ample for a small Rust server whose memory is its connections and requests of at most 4 MiB each. At the limit the kernel reclaims the unit's page cache and then kills `musterd`, and `Restart=always` starts it again. A user unit's limit holds on the PC, whose user manager has the memory controller (checked on 2026-11-25: a transient user unit with `MemoryMax=1136M` read a `memory.max` of 1,191,182,336 bytes). A change to SurrealDB's share changes this one with it.
  - **It checks the schema before it serves.** Once connected, `musterd` compares `INFO FOR DB`, and `INFO FOR TABLE` for each table, with the definitions the binary's schema version expects (every definition the two list but users and access methods, which the editor role can't change: tables, fields, indexes, events, analyzers, functions, params and any other kind, so a kind the review didn't test is covered too), and on a schema version other than its own, or any definition missing, extra or changed, it logs the difference and exits with status 78 (`EX_CONFIG` in sysexits; outside the CLI's 1 to 9, systemd's 200 to 243 and the signals' 128 and up). `RestartPreventExitStatus=78` keeps the unit from restarting it: a restart can't cure drift, and every 2 seconds it would fill the journal with the same report. The unit stays `failed`, the journal holds the report once, and `muster doctor` names it while the server is down (the fallback row in [Health and observability](#health-and-observability)). The editor role it signs in as can change the schema ([Security](security.md#surrealdb-credentials)), and this is how a change it made by mistake, or a guard it removed, is noticed before it serves again. The cure is a migration, or the last good export, and then `systemctl --user start musterd`, which both the deploy and the restore end with anyway.
  - **Lingering is part of the install**: `loginctl enable-linger acruzgon`, a one-time sudo step, keeps the user manager, and so `musterd`, running with no one logged in. [Spike P0.7](spikes/p0-7.md) found it off on the PC (`Linger=no`); `muster doctor` fails while it is off.
  - **Its hardening** ([P0.7](spikes/p0-7.md) and its audit, systemd 257 on Debian 13): `NoNewPrivileges=yes`, `ProtectSystem=strict`, `ProtectHome=read-only`, `StateDirectory=musterd`, `RuntimeDirectory=musterd` with `RuntimeDirectoryMode=0700`, `LoadCredential=musterd.pass:%h/.config/muster/musterd.pass`, and `ReadWritePaths=-%h/.claude/rex-agent`, where `rex-agent tell` records a worker's state and reply address. The unit's text carries a comment for each choice, as in the excerpt below. R4 confirms the list by running the notifier under the hardened unit.
  - **No `PrivateTmp=`**, for the `rex` adapter only ([above](#deployment-and-operations)). The unit leaves `/tmp` shared (read-only, under `ProtectSystem=strict`), because `rex-agent tell` finds a Claude Code session through the socket it keeps for it, and a private `/tmp` would hide any socket kept there. On the Mac the sockets are `/tmp/cc-socks/<pid>.sock`. On the PC they are in `/run/user/1000/cc-socks/` (it exists, but held no socket when checked: no session was running), which `PrivateTmp=` wouldn't hide; the unit leaves `/tmp` shared anyway, so a session's socket is found wherever Claude Code keeps it. A socket under `/run/user/1000` needs no `ReadWritePaths=` entry: on the PC, a user unit with this hardening (`ProtectHome=read-only` makes `/run/user/1000` read-only) still `connect()`ed to a Unix socket there, with and without `ReadWritePaths=-/run/user/1000/cc-socks` (audit of PR #20; `connect()` needs no write access to the mount). (`/tmp/claude-1000/` on the PC is the sessions' scratch space, not a socket directory.) R4 checks that a notice to a Claude session on the PC arrives from the hardened unit, and that `ssh` to the Mac still works with `~/.ssh` read-only, since `rex-agent tell` to a `mac:` session goes over it and the hosts are already in `known_hosts`.
  - **Every `ReadWritePaths=` entry has a `-` prefix**, so a path that doesn't exist can't fail the start with `226/NAMESPACE` ([P0.7](spikes/p0-7.md#the-state-directory-under-protecthomeread-only), case B1). A prefixed entry that is missing is skipped, and stays read-only for that run of the unit. systemd creates `~/.local/state/musterd/` (`StateDirectory=`) and `/run/user/<uid>/musterd/` (`RuntimeDirectory=`) itself, so neither needs an entry. `~/.claude/rex-agent` is created by `rex-agent` on first use, and the install creates it too (`mkdir -p ~/.claude/rex-agent`, in O1's install step), so the entry is there at the first start. If it was ever missing at start, `rex-agent tell` can't write its state until `musterd` is restarted.
  - **`token rotate` writes to the state directory.** `~/.config/muster` is read-only to `musterd`, and a rotation writes a new file and renames it over the old one, so the machine-token hashes live in `~/.local/state/musterd/machine-tokens.toml` (`StateDirectory=`, mode 600), not in `~/.config/muster/`. `musterd.toml`'s `machine_tokens` names that path, and defaults to it.
  - The memory limit and the hardening lines of `musterd.service`, with the comments the unit carries (O1 writes the rest):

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
  - `machine`: this machine's name, such as `mac`: the `<machine>` of every agent id it sends ([CLI and API](cli-and-api.md#commands)).
  - `token_path`, optional: the machine-token file, `token` beside `config.toml` when absent. A leading `~/` is your home directory, and any other relative path starts in the config directory.

  A missing or invalid `config.toml` is bad input (exit 1). A token file that is missing or empty, or that anyone but you can use (any group or other permission bit), makes `muster` refuse to run as not authorized (exit 8).
- Server: `~/.config/muster/musterd.toml`, holding the peer-check mode and its listeners (below), the Tailscale nodes allowed to connect (in `tailscale` mode), the machine-token hash file, the database URL and user, the `[leases]` table (default lease 15 minutes, renewal every 5, reaper every 30 seconds, and `warn_before`, how much lease is left when the holder gets a `lease_expiring` notice, by default one renewal interval, 5 minutes; each field defaults on its own, the renewal interval must be shorter than the lease, and `warn_before` must be longer than zero and shorter than the lease less one renewal interval, so a lease renewed on time never warns), the notifier batch window (5 seconds), and the push webhooks, one `[push.webhook.<name>]` table each, with its `url` (`http://` or `https://`) and its `secret`, the HMAC-SHA256 key that signs each push ([Notices](notices.md#push-adapters)):

  ```toml
  [push.webhook.phone]
  url = "https://hooks.example.net/muster"
  secret = "…"   # a long random string, such as 64 hexadecimal digits; its UTF-8 bytes are the HMAC key
  ```

  The peer check ([Security](security.md#peer-check-modes)) is `peer_check`, one of `tailscale` (the default, and this deployment's: exactly today's check), `local` or `token`. Each mode takes its own keys and refuses the others', so a key that would be ignored is an error ([Topology](topology.md#peer-check-modes) has the bind rules):

  ```toml
  # tailscale, this deployment's
  bind = "100.99.23.103:7070"
  allowed_peers = ["alans-macbook-pro", "acruzdebian"]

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

  Webhooks are defined only here, never through the API, so an agent can choose one by name (`muster push webhook:phone`) but can't add one. Since the file holds the webhooks' secrets, it is mode 600. `musterd` reads it at start, so a new webhook, or a secret rotated after a leak, takes a restart (`systemctl --user restart musterd`), and the receiver must take the new secret at the same time.
- **`musterd`'s database password outside systemd.** `musterd` reads it from `$CREDENTIALS_DIRECTORY/musterd.pass`, which systemd's `LoadCredential=` provides. Under another service manager, or started by hand, set `CREDENTIALS_DIRECTORY` to a directory only you can enter (mode 700) holding `musterd.pass` (mode 600): the launchd fallback does this, and so does the single-machine quick start ([Muster without Rex](without-rex.md#a-quick-start-on-one-machine)). The admin socket's directory, `$XDG_RUNTIME_DIR/musterd`, is made by systemd's `RuntimeDirectory=` with mode 700; where nothing makes it (started by hand, under launchd, and on macOS, which sets no `XDG_RUNTIME_DIR`), D6 has `musterd` choose and create it, mode 700, itself ([Roadmap](roadmap.md#phase-3-rex-agent-integration)).
- Backups: `~/.config/muster/backup.env`, read by `muster-backup.service` (`EnvironmentFile=`): the export directory, the age recipient and the retention counts.

## Health and observability

- `GET /healthz` returns 200 while the process runs, and `GET /readyz` only when SurrealDB answers a read within 500 ms. Neither needs a machine token. In `tailscale` mode both answer only an allowed Tailscale peer ([Security](security.md#who-can-reach-what)): a refused peer gets 401 (exit 8), and while the Tailscale daemon can't be asked they answer 503 (exit 6). In `local` and `token` modes they answer whoever reaches the listener. They say whether the server and its database are up, and, like every response, carry the version headers (`Muster-API-Version`, `Muster-Schema-Version`, `Muster-Min-CLI-Version`: [CLI and API](cli-and-api.md#the-http-api)); nothing about tasks, agents or tokens.
- Logs are structured JSON lines to journald (`journalctl --user -u musterd`), one per request, with request id, agent, command, latency and result.
- `GET /metrics` serves Prometheus counters and histograms: requests by command and result, claim conflicts and retries, lease renewals and expiries, notices written by kind, pushes and push failures per adapter (`rex`, `webhook`), and transaction latency. It needs the machine token, like `/v1`. No Prometheus server is needed at first; `muster doctor` reads the endpoint.
- `muster doctor` runs every check below. A **warn** is printed and still exits 0; any **fail** exits 1. A check that reads something a host may not have (systemd and its lingering, the P7 job's receipts, Tailscale) runs only where it has it: on a host or in a mode without it, the check isn't run and isn't listed, so the set of checks a report holds varies and no check level is added ([Versioning](versioning.md#cli-and-server-compatibility)). The Tailscale node keys are checked only in `tailscale` mode. The checks marked "server" come from `GET /v1/doctor` (`DoctorCheck` in `muster-api`).

| Check | Source | Warns when | Fails when |
| --- | --- | --- | --- |
| Server reachable, API and CLI versions | the CLI, `GET /v1/status` | — | unreachable (6), or a version mismatch (7) |
| Clock skew | the CLI, `/v1/status`'s `now` | over 2 s | — |
| Database ready, with its version | server: `/readyz` | — | not ready |
| Schema version | server | — | not the version this `musterd` expects |
| Schema definitions | server: `INFO FOR DB` and `INFO FOR TABLE` against the definitions this `musterd` expects, the startup check repeated | — | any definition missing, extra or changed |
| Stale claims | server: claims whose agent is retired or unseen for longer than a lease | any | — |
| Last hourly export | server: the newest manifest | older than 2 h | older than 6 h |
| Restore test of the last export | server: the newest manifest's `restore-test` result | — | it failed |
| Last P7 copy | server: the receipt the P7 job writes back over SSH | older than 26 h | — |
| Weekly decrypt drill | server: the same receipt | — | not passed in 8 days |
| Free disk on the PC | server | under 20% | under 5% |
| Lingering for `acruzgon` | server: `loginctl show-user acruzgon -p Linger` | — | off |
| `musterd`'s schema at its start | the CLI, on the PC, when the server is unreachable: the same `systemctl --user show musterd -p SubState -p ExecMainStatus`, then the drift report from `journalctl --user -u musterd` | — | the unit is `failed` with status 78: "`musterd` found the schema drifted", with the definitions it named |
| `musterd`'s password file | the CLI, on the PC, when the server is unreachable: `systemctl --user show musterd -p SubState -p ExecMainStatus` | — | the unit loops in `auto-restart` with `243/CREDENTIALS`: "`musterd` can't read `~/.config/muster/musterd.pass`" |
| Clock against the change feed | server: `muster_core::check_clock` | — | the clock is behind the newest versionstamp (writes are refused) |
| Tailscale node keys | server: the LocalAPI's status, `KeyExpiry` of `acruzdebian` and `alans-macbook-pro` | a node's key has an expiry | — |
| Conflict rate | server: `/metrics`, the last hour | over 5% of writes | — |
| Secret scan | server: text written since the last scan | a token-shaped string | — |

## Install and update

- One Rust workspace builds `muster` for `aarch64-apple-darwin` and `x86_64-unknown-linux-gnu`, and `musterd` for both, since the fallback host runs it on the Mac under launchd. Binaries go to `~/.local/bin` on each machine, as `rex-agent` does today.
- **Install, once, as `acruzgon`:** `mkdir -p ~/.claude/rex-agent`, so `musterd`'s `ReadWritePaths=-%h/.claude/rex-agent` finds it at the first start.
- **Install, once, with sudo:** create the `muster` system user, `/opt/muster` and `/var/lib/muster`; write the root password to `/etc/muster/root.pass` (mode 600, owned by root) before `muster-surreal` first starts, since it creates the root user from it; install the wrapper `/opt/muster/muster-surreal-start`, and install and enable `muster-surreal.service` and the time daemon's wait unit; and enable lingering for `acruzgon` (`loginctl enable-linger acruzgon`).
- **Setup, once, after `muster-surreal` first starts:** `musterd admin define-users`, as root, defines the namespace, the database as `STRICT` and the three users ([Security](security.md#surrealdb-credentials)); then `musterd admin migrate` applies the schema, and `musterd` can start.
- **Install, once, by hand in the Tailscale admin console:** disable key expiry for the PC (`acruzdebian`) and the Mac (`alans-macbook-pro`). Both node keys expire on **2027-04-04**, 180 days after the nodes were added ([spike P0.8](spikes/p0-8.md)); an expired key takes the node off the tailnet until someone logs it in again, and the Mac then can't reach `musterd`. `muster doctor` warns while either key has an expiry.
- `cargo xtask deploy`, run on the Mac, builds and copies the binaries to the PC over SSH, then **stops `musterd`, runs `musterd admin migrate`, starts the new `musterd` and waits for `/readyz`**. The CLI on the Mac is updated in the same step, so client and server never drift.
  - **Why stop first** ([review Q5](reviews/surrealdb-docs.md#q5-migrations-while-musterd-is-running)): a migration that replaces an index (`DEFINE INDEX OVERWRITE`) holds other sessions' writes to its table while it builds, for up to 60 seconds, and an old `musterd` still running would keep writing rows the new schema may refuse. With `musterd` stopped, nothing else writes while the schema changes, and the new binary's schema check passes at its first start.
  - **What agents see** is a short outage: commands exit 6 (unreachable) while `musterd` is down, as for any restart ([Topology](topology.md#when-something-is-down)). Leases of 15 minutes outlast it, so no claim is lost; a renewal that fails during the deploy succeeds at the next turn.
  - **If the new `musterd` finds the schema drifted,** it exits with status 78 and stays down, and the deploy reports that from the unit instead of waiting out `/readyz`.
  - **If the migration fails,** the deploy stops and leaves `musterd` stopped, since neither binary's schema check would pass on a half-migrated schema. Migrations only go forward: fix the migration and deploy again, or restore the export `migrate` took first ([Versioning](versioning.md#schema-migrations)).

# Deployment and operations

Two services run on the PC: SurrealDB as a hardened system service, and `musterd` as a user service. `musterd` runs as your user (`acruzgon`) because it sends notices with `rex-agent tell`, which needs your SSH keys and your Claude Code session sockets.

## Services on the PC

| Unit | Kind | Runs as | Data and state |
| --- | --- | --- | --- |
| `muster-surreal.service` | system | dedicated user `muster` | `/var/lib/muster/surreal` (SurrealKV), on the internal NVMe |
| `musterd.service` | user, with lingering on | `acruzgon` | `~/.local/state/musterd/` (`StateDirectory=musterd`): the machine-token hashes (`machine-tokens.toml`), the notifier's cursor and the P7 job's receipts. Logs go to journald; idempotency records are `request` rows in SurrealDB |
| `muster-backup.timer` | user | `acruzgon` | Hourly exports in `~/.local/share/muster/exports/` ([Backup](backup-and-recovery.md)); it owns the exports, not `musterd` |

- **`muster-surreal`** pins the SurrealDB version: the binary sits at `/opt/muster/surreal-<version>` and the unit starts that exact path. It is hardened with `ProtectSystem=strict`, `ProtectHome=yes`, `NoNewPrivileges=yes` and `PrivateTmp=yes`, which suit a system unit with its own user. `ProtectSystem=strict` makes `/var/lib` read-only unless the unit names the directory, so it sets `StateDirectory=muster/surreal`, which creates `/var/lib/muster/surreal` owned by `User=muster` and is the only place it writes.
  - **It starts after time sync**: `Wants=time-sync.target` and `After=time-sync.target`, with `systemd-time-wait-sync.service` enabled, since the target alone doesn't wait for a sync. The PC runs systemd-timesyncd, and that wait unit is already enabled there (checked at Gate 0: `NTPSynchronized=yes`). Versionstamps are the wall clock, and a SurrealDB started on a clock that is behind would mint stamps below ones the notifier already delivered ([ADR 0004](decisions/0004-notifications-from-the-change-feed.md)). timesyncd slews small offsets and steps large ones; once the clock is synced, a forward step larger than the notifier's 5-second overlap, the case `musterd`'s clock guard can't see, takes a manual clock change or a long loss of sync. chrony with `makestep 1 3` would confine steps to boot, if that ever matters.
  - **Its stop has a deadline**: `TimeoutStopSec=30s`, then `SIGKILL` (`SendSIGKILL=yes`, systemd's default). P0.4 saw a graceful stop of 4.0.1 hang twice in about 30, after `Web server stopped. Bye!`, and a second `SIGTERM` didn't end it; its `SIGKILL` runs lost no acknowledged commit.
- **`musterd`** sets `Restart=always` and `RestartSec=2`. A user unit can't be ordered after a system unit, so `musterd` waits for SurrealDB itself, retrying the connection with backoff, and `/readyz` stays failing until it connects. When it connects, and on every new store connection, it runs the clock guard, and the notifier repeats the check on every poll against the newest stamp it has seen: while the PC's clock is behind the newest versionstamp in the feed, it refuses writes (exit 5) and `/readyz` fails. It binds its tailnet address with `IP_FREEBIND` (Linux only), so it can start before Tailscale has brought the address up ([Topology](topology.md#addresses-and-ports)).
  - **Lingering is part of the install**: `loginctl enable-linger acruzgon`, a one-time sudo step, keeps the user manager, and so `musterd`, running with no one logged in. [Spike P0.7](spikes/p0-7.md) found it off on the PC (`Linger=no`); `muster doctor` fails while it is off.
  - **Its hardening** ([P0.7](spikes/p0-7.md) and its audit, systemd 257 on Debian 13): `NoNewPrivileges=yes`, `ProtectSystem=strict`, `ProtectHome=read-only`, `StateDirectory=musterd`, `RuntimeDirectory=musterd` with `RuntimeDirectoryMode=0700`, `LoadCredential=musterd.pass:%h/.config/muster/musterd.pass`, and `ReadWritePaths=-%h/.claude/rex-agent`, where `rex-agent tell` records a worker's state and reply address. The unit's text carries a comment for each choice, as in the excerpt below. R4 confirms the list by running the notifier under the hardened unit.
  - **No `PrivateTmp=`.** The unit leaves `/tmp` shared (read-only, under `ProtectSystem=strict`), because `rex-agent tell` finds a Claude Code session through the socket it keeps for it, and a private `/tmp` would hide any socket kept there. On the Mac the sockets are `/tmp/cc-socks/<pid>.sock`. On the PC they are in `/run/user/1000/cc-socks/` (it exists, but held no socket when checked: no session was running), which `PrivateTmp=` wouldn't hide; the unit leaves `/tmp` shared anyway, so a session's socket is found wherever Claude Code keeps it. A socket under `/run/user/1000` needs no `ReadWritePaths=` entry: on the PC, a user unit with this hardening (`ProtectHome=read-only` makes `/run/user/1000` read-only) still `connect()`ed to a Unix socket there, with and without `ReadWritePaths=-/run/user/1000/cc-socks` (audit of PR #20; `connect()` needs no write access to the mount). (`/tmp/claude-1000/` on the PC is the sessions' scratch space, not a socket directory.) R4 checks that a notice to a Claude session on the PC arrives from the hardened unit, and that `ssh` to the Mac still works with `~/.ssh` read-only, since `rex-agent tell` to a `mac:` session goes over it and the hosts are already in `known_hosts`.
  - **Every `ReadWritePaths=` entry has a `-` prefix**, so a path that doesn't exist can't fail the start with `226/NAMESPACE` ([P0.7](spikes/p0-7.md#the-state-directory-under-protecthomeread-only), case B1). A prefixed entry that is missing is skipped, and stays read-only for that run of the unit. systemd creates `~/.local/state/musterd/` (`StateDirectory=`) and `/run/user/<uid>/musterd/` (`RuntimeDirectory=`) itself, so neither needs an entry. `~/.claude/rex-agent` is created by `rex-agent` on first use, and the install creates it too (`mkdir -p ~/.claude/rex-agent`, in O1's install step), so the entry is there at the first start. If it was ever missing at start, `rex-agent tell` can't write its state until `musterd` is restarted.
  - **`token rotate` writes to the state directory.** `~/.config/muster` is read-only to `musterd`, and a rotation writes a new file and renames it over the old one, so the machine-token hashes live in `~/.local/state/musterd/machine-tokens.toml` (`StateDirectory=`, mode 600), not in `~/.config/muster/`. `musterd.toml`'s `machine_tokens` names that path, and defaults to it.
  - The hardening lines of `musterd.service`, with the comments the unit carries (O1 writes the rest):

    ```ini
    [Service]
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
  - `server`: where `musterd` listens, as `http://host:port` and nothing more (`http://acruzdebian:7070`, [Topology](topology.md#addresses-and-ports)). The CLI has no TLS, and refuses a path, a query or credentials in the address.
  - `machine`: this machine's name, such as `mac`: the `<machine>` of every agent id it sends ([CLI and API](cli-and-api.md#commands)).
  - `token_path`, optional: the machine-token file, `token` beside `config.toml` when absent. A leading `~/` is your home directory, and any other relative path starts in the config directory.

  A missing or invalid `config.toml` is bad input (exit 1). A token file that is missing or empty, or that anyone but you can use (any group or other permission bit), makes `muster` refuse to run as not authorized (exit 8).
- Server: `~/.config/muster/musterd.toml`, holding the bind address, the Tailscale nodes allowed to connect, the machine-token hash file, the database URL and user, the `[leases]` table (default lease 15 minutes, renewal every 5, reaper every 30 seconds; each field defaults on its own, and the renewal interval must be shorter than the lease) and the notifier batch window (5 seconds).
- Backups: `~/.config/muster/backup.env`, read by `muster-backup.service` (`EnvironmentFile=`): the export directory, the age recipient and the retention counts.

## Health and observability

- `GET /healthz` returns 200 while the process runs, and `GET /readyz` only when SurrealDB answers a read within 500 ms. Neither needs a machine token, but both answer only an allowed Tailscale peer ([Security](security.md#who-can-reach-what)): a refused peer gets 401 (exit 8), and while the Tailscale daemon can't be asked they answer 503 (exit 6).
- Logs are structured JSON lines to journald (`journalctl --user -u musterd`), one per request, with request id, agent, command, latency and result.
- `GET /metrics` serves Prometheus counters and histograms: requests by command and result, claim conflicts and retries, lease renewals and expiries, notifier deliveries and failures, and transaction latency. It needs the machine token, like `/v1`. No Prometheus server is needed at first; `muster doctor` reads the endpoint.
- `muster doctor` runs every check below. A **warn** is printed and still exits 0; any **fail** exits 1. The checks marked "server" come from `GET /v1/doctor` (`DoctorCheck` in `muster-api`).

| Check | Source | Warns when | Fails when |
| --- | --- | --- | --- |
| Server reachable, API and CLI versions | the CLI, `GET /v1/status` | — | unreachable (6), or a version mismatch (7) |
| Clock skew | the CLI, `/v1/status`'s `now` | over 2 s | — |
| Database ready, with its version | server: `/readyz` | — | not ready |
| Schema version | server | — | not the version this `musterd` expects |
| Stale claims | server: claims whose agent is retired or unseen for longer than a lease | any | — |
| Last hourly export | server: the newest manifest | older than 2 h | older than 6 h |
| Restore test of the last export | server: the newest manifest's `restore-test` result | — | it failed |
| Last P7 copy | server: the receipt the P7 job writes back over SSH | older than 26 h | — |
| Weekly decrypt drill | server: the same receipt | — | not passed in 8 days |
| Free disk on the PC | server | under 20% | under 5% |
| Lingering for `acruzgon` | server: `loginctl show-user acruzgon -p Linger` | — | off |
| `musterd`'s password file | the CLI, on the PC, when the server is unreachable: `systemctl --user show musterd -p SubState -p ExecMainStatus` | — | the unit loops in `auto-restart` with `243/CREDENTIALS`: "`musterd` can't read `~/.config/muster/musterd.pass`" |
| Clock against the change feed | server: `muster_core::check_clock` | — | the clock is behind the newest versionstamp (writes are refused) |
| Tailscale node keys | server: the LocalAPI's status, `KeyExpiry` of `acruzdebian` and `alans-macbook-pro` | a node's key has an expiry | — |
| Conflict rate | server: `/metrics`, the last hour | over 5% of writes | — |
| Secret scan | server: text written since the last scan | a token-shaped string | — |

## Install and update

- One Rust workspace builds `muster` for `aarch64-apple-darwin` and `x86_64-unknown-linux-gnu`, and `musterd` for both, since the fallback host runs it on the Mac under launchd. Binaries go to `~/.local/bin` on each machine, as `rex-agent` does today.
- **Install, once, as `acruzgon`:** `mkdir -p ~/.claude/rex-agent`, so `musterd`'s `ReadWritePaths=-%h/.claude/rex-agent` finds it at the first start.
- **Install, once, with sudo:** create the `muster` system user, `/opt/muster` and `/var/lib/muster`; install and enable `muster-surreal.service` and the time daemon's wait unit; and enable lingering for `acruzgon` (`loginctl enable-linger acruzgon`).
- **Install, once, by hand in the Tailscale admin console:** disable key expiry for the PC (`acruzdebian`) and the Mac (`alans-macbook-pro`). Both node keys expire on **2027-04-04**, 180 days after the nodes were added ([spike P0.8](spikes/p0-8.md)); an expired key takes the node off the tailnet until someone logs it in again, and the Mac then can't reach `musterd`. `muster doctor` warns while either key has an expiry.
- `cargo xtask deploy`, run on the Mac, builds, copies the binaries to the PC over SSH, runs `musterd admin migrate` there, restarts `musterd`, and checks `/readyz`. The CLI on the Mac is updated in the same step, so client and server never drift.

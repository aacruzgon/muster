# Deployment and operations

Two services run on the PC: SurrealDB as a hardened system service, and `musterd` as a user service. `musterd` runs as your user (`acruzgon`) because it sends notices with `rex-agent tell`, which needs your SSH keys and your Claude Code session sockets.

## Services on the PC

| Unit | Kind | Runs as | Data and state |
| --- | --- | --- | --- |
| `muster-surreal.service` | system | dedicated user `muster` | `/var/lib/muster/surreal` (SurrealKV), on the internal NVMe |
| `musterd.service` | user, with lingering on | `acruzgon` | `~/.local/state/muster/`: the notifier's cursor and the P7 job's receipts. Logs go to journald; idempotency records are `request` rows in SurrealDB |
| `muster-backup.timer` | user | `acruzgon` | Hourly exports in `~/.local/share/muster/exports/` ([Backup](backup-and-recovery.md)); it owns the exports, not `musterd` |

- **`muster-surreal`** pins the SurrealDB version: the binary sits at `/opt/muster/surreal-<version>` and the unit starts that exact path. It is hardened with `ProtectSystem=strict`, `ProtectHome=yes`, `NoNewPrivileges=yes` and `PrivateTmp=yes`. `ProtectSystem=strict` makes `/var/lib` read-only unless the unit names the directory, so it sets `StateDirectory=muster/surreal`, which creates `/var/lib/muster/surreal` owned by `User=muster` and is the only place it writes.
- **`musterd`** sets `Restart=always` and `RestartSec=2`. A user unit can't be ordered after a system unit, so `musterd` waits for SurrealDB itself, retrying the connection with backoff, and `/readyz` stays failing until it connects. It binds its tailnet address with `IP_FREEBIND` (Linux only), so it can start before Tailscale has brought the address up. Lingering (`loginctl enable-linger acruzgon`, a one-time sudo step) keeps it running with no one logged in.
- **All time comes from the PC's clock.** Leases, events and deferrals use `musterd`'s time, never a client's, so a skewed Mac clock can't expire or extend a lease. `muster doctor` still reports skew over 2 seconds.

## Configuration

- Clients: `~/.config/muster/config.toml` on each machine, holding the server URL, this machine's name and the token path. `muster` refuses to run if the token file is readable by anyone but you.
- Server: `~/.config/muster/musterd.toml`, holding the bind address, the Tailscale nodes allowed to connect, the machine-token hash file, the database URL and user, the `[leases]` table (default lease 15 minutes, renewal every 5, reaper every 30 seconds; each field defaults on its own) and the notifier batch window (5 seconds).
- Backups: `~/.config/muster/backup.env`, read by `muster-backup.service` (`EnvironmentFile=`): the export directory, the age recipient and the retention counts.

## Health and observability

- `GET /healthz` returns 200 while the process runs. `GET /readyz` returns 200 only when SurrealDB answers a read within 500 ms.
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
| Conflict rate | server: `/metrics`, the last hour | over 5% of writes | — |
| Secret scan | server: text written since the last scan | a token-shaped string | — |

## Install and update

- One Rust workspace builds `muster` for `aarch64-apple-darwin` and `x86_64-unknown-linux-gnu`, and `musterd` for both, since the fallback host runs it on the Mac under launchd. Binaries go to `~/.local/bin` on each machine, as `rex-agent` does today.
- `cargo xtask deploy`, run on the Mac, builds, copies the binaries to the PC over SSH, runs `musterd admin migrate` there, restarts `musterd`, and checks `/readyz`. The CLI on the Mac is updated in the same step, so client and server never drift.

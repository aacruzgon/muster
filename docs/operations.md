# Deployment and operations

Two services run on the PC: SurrealDB as a hardened system service, and `musterd` as a user service. `musterd` runs as your user (`acruzgon`) because it sends notices with `rex-agent tell`, which needs your SSH keys and your Claude Code session sockets.

## Services on the PC

| Unit | Kind | Runs as | Data and state |
| --- | --- | --- | --- |
| `muster-surreal.service` | system | dedicated user `muster` | `/var/lib/muster/surreal` (SurrealKV), on the internal NVMe |
| `musterd.service` | user, with lingering on | `acruzgon` | `~/.local/state/muster/` (logs, idempotency cache, notifier state) |
| `muster-backup.timer` | user | `acruzgon` | Hourly exports in `~/.local/share/muster/exports/` ([Backup](backup-and-recovery.md)) |

- **`muster-surreal`** pins the SurrealDB version: the binary sits at `/opt/muster/surreal-<version>` and the unit starts that exact path. It is hardened with `ProtectSystem=strict`, `ProtectHome=yes`, `NoNewPrivileges=yes` and `PrivateTmp=yes`, writing only to its state directory.
- **`musterd`** sets `Restart=always` and `RestartSec=2`. A user unit can't be ordered after a system unit, so `musterd` waits for SurrealDB itself, retrying the connection with backoff, and `/readyz` stays failing until it connects. It binds its tailnet address with `IP_FREEBIND`, so it can start before Tailscale has brought the address up. Lingering (`loginctl enable-linger acruzgon`, a one-time sudo step) keeps it running with no one logged in.
- **All time comes from the PC's clock.** Leases, events and deferrals use `musterd`'s time, never a client's, so a skewed Mac clock can't expire or extend a lease. `muster doctor` still reports skew over 2 seconds.

## Configuration

- Clients: `~/.config/muster/config.toml` on each machine, holding the server URL, this machine's name and the token path. `muster` refuses to run if the file is world-readable.
- Server: `~/.config/muster/musterd.toml`, holding the bind address, database URL and user, the default lease (15 minutes), the reaper interval (30 seconds), the notifier batch window (5 seconds) and the backup settings.

## Health and observability

- `GET /healthz` returns 200 while the process runs. `GET /readyz` returns 200 only when SurrealDB answers a read within 500 ms.
- Logs are structured JSON lines to journald (`journalctl --user -u musterd`), one per request, with request id, agent, command, latency and result.
- `GET /metrics` serves Prometheus counters and histograms: requests by command and result, claim conflicts and retries, lease renewals and expiries, notifier deliveries and failures, and transaction latency. No Prometheus server is needed at first; `muster doctor` reads the endpoint.
- `muster doctor` checks, and exits non-zero on, any failure:
  - server reachable, and API and schema versions match;
  - SurrealDB ready, with its version;
  - clock skew;
  - claims held by agents that no longer exist;
  - age of the last hourly export and the last P7 copy;
  - free disk on the PC;
  - conflict rate over the last hour.

## Install and update

- One Rust workspace builds `muster` for `aarch64-apple-darwin` and `x86_64-unknown-linux-gnu`, and `musterd` for both, since the fallback host runs it on the Mac under launchd. Binaries go to `~/.local/bin` on each machine, as `rex-agent` does today.
- `muster admin deploy` builds, copies the binaries to the PC over SSH, runs the schema migrations, restarts `musterd`, and checks `/readyz`. The CLI on the Mac is updated in the same step, so client and server never drift.

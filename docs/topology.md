# Multi-machine topology

Every agent reaches one `musterd`, on one server host, Linux or macOS, and only `musterd` reaches SurrealDB, on that host's loopback. There is no copy of the data anywhere else, so there is nothing to sync or reconcile. How `musterd` decides who may connect, and so what it may bind, is its peer-check mode ([below](#peer-check-modes)). **This deployment** runs the server on the Debian PC in `tailscale` mode, and both machines reach it over Tailscale: the addresses below are its own.

## Addresses and ports

| Component | Listens on | Reached by |
| --- | --- | --- |
| SurrealDB (`surreal start`) | `127.0.0.1:8000` on the PC | `musterd` only |
| `musterd` API | `100.99.23.103:7070`, the PC's tailnet address | `muster` on both machines, as `http://acruzdebian:7070` |
| `musterd` admin | a Unix socket, `$XDG_RUNTIME_DIR/musterd/admin.sock`, in a directory systemd creates with `RuntimeDirectory=musterd` and `RuntimeDirectoryMode=0700` (the socket itself is `0775`, so the directory is what keeps other users out) | `musterd admin` on the PC ([CLI and API](cli-and-api.md#administration)) |

`musterd` binds only the tailnet address, never `0.0.0.0`, so nothing on the home LAN or the internet can reach it. [Spike P0.9](spikes/p0-9.md) checked the bind on the PC, as a normal user with no capabilities:

- **With `IP_FREEBIND`** the bind to the address succeeds before Tailscale has brought it up, the listener accepts once the address appears, and it keeps accepting after the address leaves and returns. Without it the bind fails with `EADDRNOTAVAIL`. `musterd` builds the listener with `socket2` (feature `all`): `set_freebind_v4(true)` behind `#[cfg(target_os = "linux")]`, then `set_nonblocking(true)` and `tokio::net::TcpListener::from_std`. Only IPv4 is bound.
- **The address is checked at startup.** `IP_FREEBIND` binds any IPv4 address without an error, a typo included (P0.9 bound `1.2.3.4`), so `musterd` refuses to start unless the configured address is in Tailscale's range, `100.64.0.0/10`, or is `127.0.0.1` (for tests).
- **On WhoIs,** see [Security](security.md#who-can-reach-what). Tailscale encrypts the traffic between machines with WireGuard, which is why `musterd` serves plain HTTP. The Mac reaches the PC directly on the LAN at home, and through Tailscale's relays elsewhere.

## When something is down

| Failure | What agents see | What happens to the work |
| --- | --- | --- |
| The PC is off or rebooting | Every command exits 6 within 3 s: "Muster server unreachable" | Claims stop renewing. A worker keeps working, and its renewal succeeds once the PC returns if no one took the task ([Concurrency](concurrency.md)) |
| The Mac is asleep | Nothing on the PC changes; pushes to Mac agents fail and are logged | Mac workers' leases may expire; their tasks return to ready, and Debian workers can take them. Notices to Mac agents wait in their inboxes ([Notices](notices.md)) |
| Tailscale is down on one machine | That machine's commands exit 6; the other is unaffected | As above, for that machine's workers |
| `musterd` crashed | Exit 6 until systemd restarts it, within 5 s | Nothing is lost; every write either committed or never happened |
| SurrealDB crashed | `musterd`'s `/readyz` fails and commands exit 6 | SurrealKV replays its log on restart; committed writes survive (N5) |
| SurrealDB stops answering | Each store call gives up after 2 s, conflict retries included, and its command exits 6 ([Concurrency](concurrency.md#retries-and-timeouts)) | The transaction is cancelled; one whose commit was already sent may still have committed, so, as for any exit 6, the write may or may not have happened ([Concurrency](concurrency.md#retries-and-timeouts)) |
| `musterd` found the schema drifted at its start | Exit 6 until the schema is cured and `musterd` is started by hand: it exits with status 78 and the unit stays down | `muster doctor` names the drift from the journal ([Operations](operations.md#services-on-the-pc)); a migration or the last good export is the cure |
| `musterd` is stopped for a deploy | Commands exit 6 until the new `musterd` is ready | Leases outlast the outage; nothing is lost ([Operations](operations.md#install-and-update)) |
| The PC's disk failed | Exit 6 | Restore the last export onto a rebuilt PC, or onto the Mac ([Backup](backup-and-recovery.md)) |
| A machine's Tailscale node key expired | That machine is off the tailnet until it logs in again; its commands exit 6 | As for Tailscale being down. Key expiry is disabled for both machines in the admin console, so this shouldn't happen ([Operations](operations.md#install-and-update)); `muster doctor` warns while a key has an expiry |
| The PC's clock is behind the change feed (a clock step back, then a SurrealDB restart) | Writes exit 5 (busy) until the clock passes the newest versionstamp; reads work | Nothing is written, so the notifier can't skip a commit ([ADR 0004](decisions/0004-notifications-from-the-change-feed.md)) |

The CLI never queues a write for later and never answers from a cache when the server is unreachable. An agent that gets exit 6 reports it and stops claiming, which keeps "one source of truth" literally true.

**Fallback host.** If the PC is gone for days, the Mac can run `musterd` and SurrealDB from the last export (under launchd, `deploy/launchd/`), and both machines' configs point at it with one change (`server = "http://alans-macbook-pro:7070"`). This is a manual, documented step, not automatic failover: two live servers would recreate the very split that one server exists to avoid. Two things work differently on macOS, and the fallback steps cover both:

- `IP_FREEBIND` exists only on Linux, and macOS has no equivalent (no `IP_BINDANY` either), so on the Mac `musterd` retries the bind until Tailscale has brought the address up. It retries only on `EADDRNOTAVAIL` (errno 49 on macOS), with backoff from 1 second doubling to 10, logging each failure at `warn` with the address; any other error, such as `EADDRINUSE` or `EACCES`, is fatal, and it never falls back to `0.0.0.0`. Until the bind works nothing listens, `/healthz` and `/readyz` included, so a probe sees the connection refused. Whether a macOS listener survives the address leaving and returning is untested, so the fallback steps say to restart the launchd job if `musterd` stops answering after a Tailscale restart.
- The Tailscale app's local API is a TCP port with a same-user token, not a socket any user can read, so `musterd` asks for WhoIs through the local client (`tailscale whois --json`) instead.

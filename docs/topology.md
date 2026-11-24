# Multi-machine topology

Both machines reach one `musterd` on the PC over Tailscale, and only `musterd` reaches SurrealDB, on the PC's loopback. There is no copy of the data anywhere else, so there is nothing to sync or reconcile.

## Addresses and ports

| Component | Listens on | Reached by |
| --- | --- | --- |
| SurrealDB (`surreal start`) | `127.0.0.1:8000` on the PC | `musterd` only |
| `musterd` API | `100.99.23.103:7070`, the PC's tailnet address | `muster` on both machines, as `http://acruzdebian:7070` |
| `musterd` admin | a Unix socket, `$XDG_RUNTIME_DIR/musterd/admin.sock` (created through systemd's `RuntimeDirectory=`) | `musterd admin` on the PC ([CLI and API](cli-and-api.md#administration)) |

`musterd` binds only the tailnet address, never `0.0.0.0`, so nothing on the home LAN or the internet can reach it. Tailscale encrypts the traffic between machines with WireGuard, which is why `musterd` serves plain HTTP. The Mac reaches the PC directly on the LAN at home, and through Tailscale's relays elsewhere.

## When something is down

| Failure | What agents see | What happens to the work |
| --- | --- | --- |
| The PC is off or rebooting | Every command exits 6 within 3 s: "Muster server unreachable" | Claims stop renewing. A worker keeps working, and its renewal succeeds once the PC returns if no one took the task ([Concurrency](concurrency.md)) |
| The Mac is asleep | Nothing on the PC changes | Mac workers' leases may expire; their tasks return to ready, and Debian workers can take them |
| Tailscale is down on one machine | That machine's commands exit 6; the other is unaffected | As above, for that machine's workers |
| `musterd` crashed | Exit 6 until systemd restarts it, within 5 s | Nothing is lost; every write either committed or never happened |
| SurrealDB crashed | `musterd`'s `/readyz` fails and commands exit 6 | SurrealKV replays its log on restart; committed writes survive (N5) |
| The PC's disk failed | Exit 6 | Restore the last export onto a rebuilt PC, or onto the Mac ([Backup](backup-and-recovery.md)) |

The CLI never queues a write for later and never answers from a cache when the server is unreachable. An agent that gets exit 6 reports it and stops claiming, which keeps "one source of truth" literally true.

**Fallback host.** If the PC is gone for days, the Mac can run `musterd` and SurrealDB from the last export (under launchd, `deploy/launchd/`), and both machines' configs point at it with one change (`server = "http://alans-macbook-pro:7070"`). This is a manual, documented step, not automatic failover: two live servers would recreate the very split that one server exists to avoid. Two things work differently on macOS, and the fallback steps cover both:

- `IP_FREEBIND` exists only on Linux, so on the Mac `musterd` retries the bind until Tailscale has brought the address up.
- The Tailscale app's local API is a TCP port with a same-user token, not a socket any user can read, so `musterd` asks for WhoIs through the local client (`tailscale whois --json`) instead.

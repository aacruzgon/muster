# Gate 1: N2 and N3 latency from the Mac

**Verdict: not met, so Gate 1 doesn't pass yet.** From the Mac, the CLI's p95 is 160 ms for `ready`, 105 to 107 ms for `show`, 107 to 112 ms for claim and 111 to 116 ms for close. N2 asks for under 50 ms for reads and N3 for under 100 ms for writes. Two causes account for the misses, and neither is the CLI's start, which takes 2.8 ms:

- **`ready` scans the whole project in the store.** `musterd` spends 48 to 54 ms on it at p95, against a 50 ms budget, because SurrealDB 4.0.1 uses only the `project` prefix of the `task_status` index. It reads all 10,000 of a project's tasks, closed ones included, on every call ([below](#where-readys-time-goes)).
- **The Mac's Wi-Fi link adds up to about 90 ms to the tail.** Server-side, `show`, claim and close take 5 to 10 ms at p95. The Mac's radio leaves the network's channel for about 90 ms in every 524 ms for Apple's peer-to-peer Wi-Fi (AWDL, which AirDrop keeps on), and a packet sent or due in that window waits for its end ([below](#the-macs-network)).

From the PC, which is wired, `show`, claim and close meet their targets by 7 times or more (5.0 to 6.6 ms at p95). `ready` is at 48.0 ms over HTTP and 50.0 ms through the CLI: N2 asks for under 50 ms, so the CLI misses by a hair.

The other half of the gate, T2's claim-race and racing-link tests against the real server, was met by [#91](https://github.com/aacruzgon/muster/pull/91). Issues [#90](https://github.com/aacruzgon/muster/issues/90) and [#94](https://github.com/aacruzgon/muster/issues/94) were measured alongside, [below](#claims-under-contention-issues-90-and-94).

## Environment

| | Mac (client) | PC (server, and second client) |
| --- | --- | --- |
| Machine | Apple M3 Pro, macOS 27.2.1 | AMD Ryzen 7 5800X (16 threads), 62 GB, Debian 13, kernel 6.12.118 |
| Network | Wi-Fi (`en0`), then Tailscale 1.106.3, direct to the PC (`direct 192.168.40.89:41641`, no relay) | Wired (`enp5s0`), Tailscale 1.106.3 |
| Software | `muster` built `--release` from 65bb840, rustc 1.99.1 | `musterd` and `muster` built `--release` from 65bb840; SurrealDB `4.0.1 for linux on x86_64` |

**The path is Tailscale's.** `musterd` binds only a Tailscale address or `127.0.0.1` (`check_bind_address`), and it identifies a peer by Tailscale WhoIs, so a client can't reach it over the LAN address. At home, Tailscale carries the traffic directly over the LAN, as [Topology](../topology.md#addresses-and-ports) says, so there was only one path to measure. For scale: 200 pings from the Mac averaged 11.4 ms to the PC's LAN address and 12.5 ms to its Tailscale address, with maxima of 94 and 98 ms.

## The server

SurrealDB and `musterd` were started by hand ([script](#the-start-script)) under `~/gate1-latency` on the PC, on ports that nothing else uses. Nothing touched the deployment's paths, ports or units, and no `sudo` was needed.

- **SurrealDB** ran on `127.0.0.1:18171` with the unit's capability flags and cache sizes ([Operations](../operations.md#services-on-the-pc)), on a throwaway `surrealkv://` directory. The root user came from the environment.
- **The users** were defined as `define-users` defines them, with the same statements, sent as root. `musterd admin define-users` reads the root password only from `/etc/muster/root.pass`, which would have needed `sudo`.
- **`musterd admin migrate`** was run, then `musterd serve`, bound to `100.99.23.103:7171` with `allowed_peers = ["alans-macbook-pro-1", "acruzdebian"]`. The machine tokens for `mac` and `pc` were in the throwaway directory. So were `HOME` (for migrate's export) and `XDG_RUNTIME_DIR` (for the admin socket and its lock), and so was `CREDENTIALS_DIRECTORY`.
- **The namespace and database were `muster`/`main`,** which both binaries fix. They were in a server and data directory of their own, which was deleted afterwards.

### The data: N4's scale

`latency.py seed` ([Testing](../testing.md#client-side-latency)) built 50 projects (`lt01` to `lt50`) of 10,000 tasks each, N4's 500,000 tasks, through the API from the PC: 1,049,750 writes in 26.5 minutes with 16 workers. Four 500-task trial projects (`tp01` to `tp04`) were made before them. Each project holds:

- 50 epics, with 10 children each;
- 9,450 tasks closed with a report, and the newest 500 open, of which 50 are blocked by another open task, leaving 450 ready;
- 995 notes, with bodies and titles of random words for the search indexes.

N4 is the scale the targets must hold at. Tasks are never deleted, so a project only grows, and `ready`'s cost turned out to depend on a project's whole history. A smaller seed would have hidden that. Afterwards the data directory was 4.9 GB, and SurrealDB's resident size was 707 MiB. It grew to about 1.0 GB during the measurement, above the 768 MiB that N9 gives it; that is for Phase 4's load test.

### Conditions

Every run sampled both machines' load averages every 10 seconds and checked whether a CI job (`Runner.Worker`) or a cargo build was running on the PC. No CI job overlapped any run. All three main runs were on a quiet PC (load 0.1 to 1.2). The Mac's load was 1.5 to 4.8, from its own desktop work. The only deliberate load was the one release build for the [loaded contention runs](#claims-under-contention-issues-90-and-94). `musterd` was restarted with `RUST_LOG=info,muster_store=debug` before run 3, to look for store retries ([below](#write-stalls-from-the-mac-open)). None were logged, so that logging added nothing to any request.

## Results

Each command was run 1,000 times after 50 untimed warm-up calls. `ready` is scoped to one project. `show` reads a random task among 60,000. Claim is by id, and close is with the claim's token. **HTTP** is the request alone, from Python on a new connection, as each CLI process makes one. **CLI** is the real `muster` process, the time a user waits. **Server** is `musterd`'s own time for the CLI's requests (from the Mac) or the HTTP ones (from the PC), from its access log (`latency_us`), a lower bound. For the Mac's HTTP closes it was 5.7 / 7.1 / 504.1 / 547.1 and 5.6 / 7.3 / 424.1 / 568.8: the [write stalls](#write-stalls-from-the-mac-open). Times are in ms, as p50 / p95 / p99 / max.

### From the Mac

Run 1 started at 10:38 and run 3 at 11:12 (America/Toronto, 2026-12-09), with the PC's load at 0.1 to 0.9.

| Command | Path | Run 1 | Run 3 | Target (p95) |
| --- | --- | --- | --- | --- |
| `ready` | HTTP | 65.3 / **132.5** / 145.5 / 201.5 | 65.0 / **137.0** / 149.7 / 175.3 | 50 |
| `ready` | CLI | 84.2 / **160.3** / 174.7 / 237.3 | 83.7 / **160.5** / 171.8 / 213.1 | 50 |
| `ready` | server | 51.0 / 53.7 / 68.4 / 135.3 | 47.1 / 49.8 / 63.4 / 115.6 | |
| `show` | HTTP | 13.9 / **22.2** / 102.5 / 114.7 | 15.2 / **29.7** / 106.9 / 130.7 | 50 |
| `show` | CLI | 25.1 / **106.6** / 116.3 / 167.8 | 24.3 / **105.2** / 115.0 / 143.8 | 50 |
| `show` | server | 5.0 / 6.0 / 6.6 / 61.5 | 4.9 / 5.8 / 6.4 / 76.7 | |
| claim | HTTP | 13.9 / **25.3** / 104.7 / 151.3 | 13.3 / **24.6** / 102.3 / 112.7 | 100 |
| claim | CLI | 30.4 / **111.5** / 126.1 / 154.4 | 27.9 / **107.3** / 118.7 / 164.9 | 100 |
| claim | server | 3.5 / 5.0 / 5.8 / 68.8 | 3.4 / 4.8 / 6.1 / 69.7 | |
| close | HTTP | 16.6 / **37.3** / 523.2 / 709.0 | 16.4 / **102.5** / 500.7 / 641.3 | 100 |
| close | CLI | 29.8 / **111.5** / 121.0 / 288.3 | 30.2 / **116.0** / 124.5 / 193.0 | 100 |
| close | server | 4.1 / 10.1 / 40.0 / 126.3 | 4.0 / 5.6 / 7.5 / 75.7 | |
| CLI start (`muster --version`) | | 2.8 / 2.9 / 3.5 / 17.6 | 2.7 / 2.9 / 3.7 / 13.6 | 20 (N9) |

### From the PC

Run 2 started at 10:50 (close at 10:53), with the PC's load at 0.4 to 1.2. Its client is on the server host, so its network is the local Tailscale address.

| Command | HTTP | CLI | Server | Target (p95) |
| --- | --- | --- | --- | --- |
| `ready` | 45.7 / **48.0** / 48.8 / 107.1 | 47.6 / **50.0** / 50.7 / 90.6 | 45.4 / 47.6 / 48.4 / 106.7 | 50 |
| `show` | 4.9 / **5.1** / 5.2 / 7.4 | 6.2 / **6.6** / 6.8 / 7.3 | 4.7 / 4.9 / 5.0 / 7.2 | 50 |
| claim | 3.3 / **3.4** / 3.5 / 4.4 | 4.7 / **5.0** / 5.4 / 9.7 | 3.1 / 3.2 / 3.3 / 4.8 | 100 |
| close | 5.5 / **6.5** / 6.9 / 7.1 | 5.3 / **6.3** / 6.7 / 47.3 | 5.3 / 6.3 / 6.7 / 6.9 | 100 |
| CLI start | | 0.9 / 1.0 / 1.0 / 1.0 | | 20 (N9) |

`ready` across every project (no `--project`, all 500,000 tasks) took 407 to 451 ms over HTTP from the PC in 8 calls.

### Against the targets

| Target | From the Mac (CLI) | From the PC (CLI) |
| --- | --- | --- |
| N2 `ready` < 50 ms p95 | **missed** (160 ms) | **missed** (50.0 ms; 48.0 over HTTP) |
| N2 `show` < 50 ms p95 | **missed** (105 to 107 ms; 22 to 30 over HTTP) | met (6.6 ms) |
| N3 claim < 100 ms p95 | **missed** (107 to 112 ms; 25 over HTTP) | met (5.0 ms) |
| N3 close < 100 ms p95 | **missed** (111 to 116 ms; 37 to 103 over HTTP) | met (6.3 ms) |
| N9 CLI start < 20 ms | met (2.9 ms p95) | met (1.0 ms) |

## Where the time goes

### Where `ready`'s time goes

`ready --project` runs `READY_IN_PROJECT` (`crates/muster-store/src/read.rs`) in a read-only transaction. Run as root against `lt20`, on the PC, its variants took this long in SurrealDB, by the database's own `time` (7 runs each, steady to within a millisecond; a round trip over HTTP adds about 11 ms of sign-in):

| Query | Rows | SurrealDB's time |
| --- | --- | --- |
| `READY_IN_PROJECT` as written (`status IN ['open', 'in_progress']`, the graph fields, `ORDER BY`, `LIMIT 200`) | 200 | 44.3 ms |
| the same without the graph fields | 200 | 41.3 ms |
| the same without `ORDER BY` | 200 | 43.7 ms |
| `SELECT id ... WHERE project = $project AND status IN ['open', 'in_progress']` | 550 | 22.1 ms |
| `SELECT id ... WHERE project = $project AND status = 'open'` | 550 | **2.1 ms** |
| `SELECT id ... WHERE project = $project` (all 10,000) | 10,000 | 29.3 ms |

`EXPLAIN` shows why: `IndexScan` on `task_status` with `access: [project:lt20]`, then a `Filter` with `status INSIDE ['open', 'in_progress'] AND ...`. The planner uses only the index's first column when the second is an `IN`. So every `ready` reads every task the project ever had, and an equality on `status` reads only the open ones. Neither the graph fields nor the sort are the cost. The scan grows with a project's history, since tasks are never deleted, so `ready` gets slower as a project ages. A claim with no id (`claim --next`) reads the same candidates, so it pays the same scan, on every attempt.

Migration `0002_task_status_first` adds the status-led index. The full Gate 1 re-measurement is separate. [Data model](../data-model.md#the-task-status-index)

A local check on the Mac used SurrealDB 4.0.1 with SurrealKV, a 10,000-task project with 500 open, 50 in progress, 50 blocked and 9,400 closed, and a second 2,000-task project with the same proportions. Each cell is median database execution time in milliseconds over 20 runs after four warmups. The index build took about 0.09 s for the 12,000 rows.

| Store query | Before | After |
| --- | ---: | ---: |
| `READY_IN_PROJECT` | 22.57 | 6.92 |
| `READY_EVERYWHERE` | 17.49 | 3.61 |
| `CANDIDATES_IN_PROJECT` | 21.44 | 4.58 |
| `CANDIDATES_EVERYWHERE` | 15.91 | 2.21 |
| `DUE` | 4.44 | 0.30 |
| `HELD` | 4.53 | 0.45 |
| `TASKS_IN_PROJECT`, filtered by status | 24.26 | 24.24 |
| `TASKS_EVERYWHERE`, filtered by status | 21.14 | 21.46 |

### The Mac's network

Server-side, `show`, claim and close take 5 to 10 ms at p95 from the Mac. The rest of the CLI's 105 to 116 ms is the link:

- **The tail is in TCP's connect, not in `muster`.** `curl` to the PC's own web server on port 80, which isn't Muster, showed the same thing over 300 runs. Over the Tailscale address, curl's total was 15.5 / 88.2 / 101.8 ms (p50 / p95 / p99), with its connect alone at 9.3 / 18.7 / 91.6 ms. Over the LAN address the total was 10.4 / 35.6 / 100.8 ms. `curl` and `muster show` run alternately had the same tail: curl 112.7 ms at p95 and `muster` 81.2 ms.
- **The Mac's radio is away from the network for about 90 ms in every 524 ms** (found by the PR's audit, 2026-12-09, 11:40 to 12:00, on the LAN addresses, so without Tailscale). Pings 10 ms apart, from the Mac to the PC and from the PC to the Mac alike, came back late 9 to 12% of the time, in runs of falling delays (92, 77, 63, 48, 33, 18, 7 ms) that began every 0.52 s: packets held during an absence and released together at its end. Spacing the pings 20, 50, 100, 200 or 500 ms apart changed nothing (11 to 13% over 30 ms). The late TCP connects to the PC's port 80 fell at one phase of a 524 ms period. 524 ms is 512 TU, the period of Apple's peer-to-peer Wi-Fi schedule; the Mac's log (`wifip2pd`) shows AWDL's channel sequence with slots on channels 149 and 6 while the network is on 157, and AirDrop's advertisement (`_airdrop`, from `sharingd`) as what keeps AWDL on.
- **It isn't power saving, and idle isn't the cause.** Power saving would delay only traffic to the Mac, and a ping every 10 ms would keep the radio awake; neither holds, and with a background ping every 10 ms, 37% of connects took over 30 ms. The link of the tail to idle time is a rate effect: requests sent back to back meet one absence among many requests, requests spaced out meet it more often. A connect and `HEAD` to the PC's port 80 took over 30 ms in 1% of back-to-back calls, 7.5% with 20 ms pauses and 14 to 15% with 50 to 200 ms pauses. The earlier runs here, at 20 and 50 ms pauses, show the same thing.
- **What it costs.** A call that meets an absence waits up to about 90 ms, so a single request's p95 carries roughly 60 to 70 ms of it. While it lasts, nothing from the Mac meets N2's 50 ms at p95, and N3's 100 ms is met only by a call that takes under about 30 ms otherwise. Without it, the Mac's back-to-back HTTP rows (`show` 22 to 30 ms, claim 25 ms at p95) and the PC's rows put `show`, claim and close by the CLI at an estimated 20 to 40 ms, within N2 and N3; `ready` would still miss until its query is fixed.
- **The CLI's own start is 2.8 ms** on the Mac and 0.9 ms on the PC. The rest of its time over the HTTP row, about 10 ms at p50, is spawning the process and the same connection.

### Write stalls from the Mac (open)

`musterd`'s `latency_us` starts once a request's headers are in (`access_log`, `crates/musterd/src/lib.rs`), before the handler reads the body, so it includes the time the body takes to arrive. Python's `http.client`, which the HTTP rows use, sends the headers and the body in two writes with Nagle's algorithm on, so the body waits for the PC's ACK of the headers; the CLI's `ureq` sets `TCP_NODELAY`.

Between 1% and 10% of writes from the Mac, depending on the run, took around 400 ms (340 to 640 ms) inside `musterd`. That shows in the server-side p99 of the HTTP closes (424 to 504 ms) and in the HTTP close row's p99, and it makes up most of `claim --next`'s tail ([below](#claims-under-contention-issues-90-and-94)). In run 1 it came in one window of about a minute; in the contention runs it came throughout. It isn't the cause of any p95 miss above, but it is unexplained:

- **It doesn't happen from the PC.** Over 11,000 writes from the PC as a client, back to back and with 20 ms and 50 ms pauses, had one stall, of 419 ms. It doesn't depend on whether the request's headers and body go in one write or two (400 notes each way: 38 and 37 stalls).
- **Not WhoIs.** A probe asking `tailscaled` about the Mac's address every 50 ms answered within 0.7 ms throughout 28 stalls, and every request asks it, with no cache.
- **Not the store retrying.** With `RUST_LOG=muster_store=debug`, no commit conflict, retry or new session was logged during 300 closes that had stalls.
- **Not SurrealDB working in the background.** Its CPU time barely moved while idle. The clock guard's `SHOW CHANGES` read, every second, takes 30 µs in the database.

What remains is the remote path: Tailscale on the PC (WireGuard in `tailscaled`, user space) and what `musterd` waits for between a request's headers and its answer. A packet capture on the PC during a run from the Mac would settle it: `sudo tcpdump -i tailscale0 -w /tmp/gate1.pcap 'tcp port 7171'`. It wasn't taken here, since it needs `sudo`.

### The clock guard tripped once

While the PC was the client, at 15:53:03 UTC, the guard found the clock 1 ms behind the newest versionstamp (`by: PT0.001S`, `lag_is_lower_bound: false`). It refused writes for 1.05 s, until its next reading. It happened once in the 80 minutes `musterd` ran, which held the seed's 26 minutes of steady writes and every run. The refused writes were exit 5, as designed, and 1,041 timed closes in that second were Busy, so that part of run 2 was taken again. A lag of 1 ms with no step looks like the guard taking its `now` just before a commit stamped a moment later reached the feed. If so, it can refuse writes for a second under steady load without any clock having moved. Nothing here checked the clock itself, so that cause is a reading, not a finding.

## Claims under contention (issues #90 and #94)

`latency.py contend` ran 1, 2, 5 and 10 claimers from the Mac at once. Each ran `muster claim --project <p> --json` in a loop, a claim with no id, so the CLI's own 1 s attempt and its retries applied. Each closed what it won, until 400 claims (300 under load) had been made. Every claimer count started on a fresh project with 450 ready tasks. "Busy" is exit 5. "> 1 s" is claims whose whole CLI call took longer than the CLI's per-attempt timeout. Times are client-side in ms (p50 / p95 / p99 / max), over every call, Busy ones included.

| Claimers | PC | Client time | Busy | > 1 s | Server time of the won claims |
| --- | --- | --- | --- | --- | --- |
| 1 | quiet (load 0.2 to 0.9) | 78.9 / 445.1 / 716.8 / 808.3 | 0 of 400 | 0 | 47.0 / 394.2 / 585.7 / 617.1 |
| 2 | quiet | 104.1 / 374.6 / 593.3 / 764.5 | 1 of 400 (0.25%) | 0 | 58.3 / 314.4 / 535.1 / 733.0 |
| 5 | quiet | 206.2 / 664.8 / 885.2 / 1,190.3 | 47 of 400 (11.8%) | 3 (0.75%) | 124.3 / 531.6 / 734.8 / 837.6 |
| 10 | quiet | 379.9 / 656.3 / 751.5 / 815.3 | 142 of 400 (35.5%) | 0 | 194.6 / 549.2 / 632.8 / 664.6 |
| 1 | one release build (load 3 to 8) | 116.8 / 200.7 / 591.1 / 776.2 | 0 of 300 | 0 | 86.0 / 94.9 / 549.7 / 709.3 |
| 2 | one release build | 122.9 / 724.6 / 880.5 / 906.6 | 13 of 300 (4.3%) | 0 | 89.3 / 539.4 / 749.6 / 791.9 |
| 5 | one release build | 230.8 / 682.3 / 953.2 / 1,432.5 | 50 of 300 (16.7%) | 2 (0.7%) | 134.1 / 536.3 / 676.9 / 772.7 |

- **No claim took 1 s in `musterd`.** The slowest was 838 ms, so the store's 2 s budget was never near. The 5 calls over 1 s (of 2,500) were a slow claim plus the network.
- **A single uncontended `claim --next` takes 47 ms in `musterd`, 86 ms under the build.** That is mostly the `ready` scan above. Its tail is the [write stalls](#write-stalls-from-the-mac-open). A claim by id takes 3 to 5 ms.
- **Busy is common from 5 claimers up:** 11.8% quiet and 16.7% under one build, and 35.5% with 10 claimers. Each attempt reads the candidates with that ~45 ms scan inside its transaction, so the window in which another claimer's commit makes it conflict is wide, and five candidates are used up quickly. [Concurrency](../concurrency.md#retries-and-timeouts)'s "0 busy in 8,000 race claims" (P0.5) doesn't hold for `claim --next` at N4's scale on 4.0.1.
- The PC's load here was at most 8. The 27 to 100 that #90 describes from CI and agent workers was not reproduced, since it couldn't be without disturbing other work.

## The start script

The script, run on the PC as `sh pc-start.sh`, with its pids recorded and both processes stopped by those pids afterwards. It is kept here for a rerun, not installed anywhere:

```sh
G=$HOME/gate1-latency; REPO=$HOME/Github/muster; SURREAL=$HOME/.local/opt/surreal-4.0.1/surreal
umask 077; mkdir -p "$G/data" "$G/cfg" "$G/state" "$G/run" "$G/home"
for f in root musterd admin backup; do openssl rand -hex 24 | tr -d '\n' > "$G/cfg/$f.pass"; done
SURREAL_USER=root SURREAL_PASS="$(cat "$G/cfg/root.pass")" nohup "$SURREAL" start \
  --bind 127.0.0.1:18171 --no-defaults --log warn \
  --deny-net --deny-scripting --deny-arbitrary-query=guest,record \
  --deny-http=mcp,graphql,gql,key,signup,api,bucket \
  "surrealkv://$G/data/surreal?block_cache_capacity=134217728&max_memtable_size=67108864" > "$G/surreal.log" 2>&1 &
echo "surreal $!" >> "$G/pids"
# define-users' statements, as root (its root password file is fixed at /etc/muster/root.pass):
#   DEFINE NAMESPACE IF NOT EXISTS muster; USE NS muster; DEFINE DATABASE IF NOT EXISTS main STRICT; USE DB main;
#   DEFINE USER OVERWRITE musterd ON DATABASE PASSWORD '...' ROLES EDITOR DURATION FOR TOKEN 1h, FOR SESSION NONE;
#   ... and muster_admin (OWNER, admin.pass), muster_backup (VIEWER, backup.pass), sent to /sql as root
# machine tokens: openssl rand -hex 32 for mac and pc, their SHA-256 in $G/state/machine-tokens.toml
cat > "$G/cfg/musterd.toml" <<EOF
bind = "100.99.23.103:7171"
allowed_peers = ["alans-macbook-pro-1", "acruzdebian"]
machine_tokens = "$G/state/machine-tokens.toml"
database_url = "ws://127.0.0.1:18171"
database_user = "musterd"
EOF
export HOME="$G/home" XDG_RUNTIME_DIR="$G/run" MUSTER_SURREAL_BIN="$SURREAL"
"$REPO/target/release/musterd" --config "$G/cfg/musterd.toml" admin migrate
CREDENTIALS_DIRECTORY="$G/cfg" nohup "$REPO/target/release/musterd" --config "$G/cfg/musterd.toml" serve > "$G/musterd.log" 2>&1 &
echo "musterd $!" >> "$G/pids"
```

The Mac's client had its own `XDG_CONFIG_HOME`, with `config.toml` (`server = "http://100.99.23.103:7171"`, `machine = "mac"`) and the `mac` token, so `~/.config/muster` wasn't touched.

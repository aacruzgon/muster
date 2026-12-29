# The host's CI budget

The Debian PC (62 GB, 8 cores and 16 threads) runs Muster's self-hosted CI runners as well as the user's own work: the Rex agents' cargo builds, `musterd` and SurrealDB. This note describes the budget that keeps CI from taking the machine.

## The slices

```text
-.slice
├── system.slice
├── user.slice                    the user's sessions and agents
└── ci.slice                      all CI on the host: MemoryHigh=40G, MemoryMax=44G, CPUWeight=20, IOWeight=20
    └── ci-muster.slice           Muster's four runners: MemoryHigh=29G, MemoryMax=32G
```

- **`ci.slice`** is the parent, and its caps hold for everything under it together, so another repository's runners on the same host would share them from a child slice of their own. [`setup-runner.sh`](setup-runner.sh) installs it only if `/etc/systemd/system/ci.slice` is missing, and never rewrites it. Its CPU weight of 20 against the default 100 of `system.slice` and `user.slice` means CI uses idle CPU and yields to everything else. Its I/O weight of 20 does nothing on the PC today ([Disk priority](#disk-priority)).
- **`ci-muster.slice`** holds Muster's runners. A dash in a slice name is a level of the tree ([systemd.slice(5)](https://www.freedesktop.org/software/systemd/man/latest/systemd.slice.html)), so it is a child of `ci.slice`, and its memory counts there too.

### Why `MemoryHigh` sits below `MemoryMax`

`MemoryHigh=` is a soft limit. Once the slice's processes use more than that, the kernel reclaims their memory hard and throttles their allocations, so CI slows down. `MemoryMax=` is the hard limit. There the kernel's OOM killer kills a process in the slice, and that fails a job. The 4 GB between them let a burst, such as two big links landing at once, slow CI instead of failing it, and `ci.slice` can't take the rest of the PC's memory either way. The two caps leave 18 GB of the 62 GB for everything else.

Page cache counts too. Near either limit, the kernel evicts the cached files that CI's own processes are reading. On 2026-11-24 that is what stalled Muster's links for hours: three jobs each ran 16 compiles and links inside a 16 GB slice, and the kernel evicted the linkers' input files as fast as they were read. A cap keeps CI from taking the machine. It doesn't make an overcommitted CI fast. That needs fewer builds at once ([the ledger](#the-ledger)).

### Disk priority

**`IOWeight=` has no effect on the PC's disk today**, on `ci.slice`, on `ci-muster.slice` and on the units in them. The NVMe (`nvme0n1`) uses the `none` I/O scheduler and has no io.cost model, so nothing acts on the weights: CI's use of the disk is not de-prioritised, and its reads and writes compete as equals with the user's work and everything else on that disk. Making disk priority work is follow-up CI5, which is being measured. To see the two settings: `cat /sys/block/nvme0n1/queue/scheduler` and `cat /sys/fs/cgroup/io.cost.model` (empty). The idle I/O class that Muster's pre-job hook gives its deletes (`ionice -c 3` in [`job-started.sh`](job-started.sh)) does nothing there either: only the BFQ and mq-deadline schedulers honour I/O priority classes ([ioprio.rst](https://github.com/torvalds/linux/blob/v6.12/Documentation/block/ioprio.rst)).

### Changing the budget

On the host:

```sh
sudo systemctl edit ci.slice        # e.g. [Slice] MemoryHigh=36G and MemoryMax=40G, in a drop-in
systemctl show -p MemoryHigh -p MemoryMax -p CPUWeight -p IOWeight ci.slice
cat /sys/fs/cgroup/ci.slice/memory.high /sys/fs/cgroup/ci.slice/memory.max
```

The drop-in (`/etc/systemd/system/ci.slice.d/override.conf`) applies at once, to running jobs too, and outlives a rerun of the setup, because `setup-runner.sh` never touches it.

## Hiding the host's tailscaled socket

`/run/tailscale/tailscaled.sock` is world-writable, and `tailscaled` makes connections as root for any caller of its LocalAPI, with no further permission check. Since 1.100 it connects only to the addresses it routes: the tailnet, and a subnet route's or an exit node's addresses if the host uses one; before that, to any address. A job that can open the socket therefore gets past its runner's egress rules and network namespace, to the tailnet, as the host. Every runner's unit hides the folder:

```ini
[Unit]
After=tailscaled.service

[Service]
InaccessiblePaths=-/run/tailscale
```

- **`After=`** is there because the `-` skips a path that is missing when the runner starts, and `tailscaled` creates the folder only as it starts.
- **After a restart of `tailscaled`**, a package upgrade's included, the daemon's unit replaces the folder and runners already running see the new one. Run `sudo bash setup-runner.sh --instance N` for each instance. If the script can't confirm the socket is hidden inside a runner, it waits for the current job, restarts the runner and checks again.
- **The folder's permissions are the second layer**, and hold through that. A drop-in on the host, `/etc/systemd/system/tailscaled.service.d/50-socket-access.conf`, gives it to root and the group of the user `musterd` runs as, mode 0750, on every start of `tailscaled`, so a runner's user, outside that group, can't enter it. No setup script writes that drop-in.
- **Check each running unit**; this prints `hidden` when it holds: `sudo nsenter -t "$(systemctl show -p MainPID --value <unit>)" -m test ! -e /run/tailscale/tailscaled.sock && echo hidden`.

## Ports

Tests and CI on the PC bind loopback ports, and two that pick the same fixed port collide: the second one's server fails to start, or a test connects to the other's server. Linux hands out ports from 32768 to 60999 (`/proc/sys/net/ipv4/ip_local_port_range`), both for a bind of port 0 and for the source port of an outgoing connection, so a fixed port belongs below 32768. macOS's ephemeral range is 49152 to 65535, so a block below 32768 is also free there. Muster's runners each have a network namespace of their own (`ci-netns.sh`), so a job can't collide with the host. The tests that agents and the user run outside CI can.

**Before adding a fixed port**, check this table, and add a row in the same pull request. Port 0 needs no row.

| Range | What binds it |
| --- | --- |
| 23000–24499 | `muster-testkit`'s `ScratchServer`: one `surreal start` per test that needs a server, in CI (in its namespace) and local tests on the host; also `musterd admin restore-test`'s throwaway `surreal start memory`, including the hourly `muster-backup` job on the PC and the weekly Mac drill. Both choose a random free port of this block |
| 8000 (127.0.0.1), 7070 (the tailnet address) | the live SurrealDB and `musterd` ([Topology](../../docs/topology.md)) |

## The ledger

**Rule of thumb:** add up the heavy runners times the build jobs each of their jobs runs at once (`CARGO_BUILD_JOBS`). Each of those processes can take 1 GB or more: a rustc of a big crate, or a linker of a binary that links SurrealDB, at about 0.7 GB with line-tables-only debug info. The total should fit in `ci.slice`'s `MemoryHigh` (40 GB) with room to spare, and stay near the 16 threads.

| Runner services (`actions.runner.aacruzgon-muster.*`) | Slice and caps | Heavy runners | Build jobs per job | Heavy × jobs |
| --- | --- | --- | --- | --- |
| `debian-muster-ci`, `-2`, `-3`, `-4` (user `muster-ci`; `-4` is the light runner, which never builds the workspace) | `ci-muster.slice`: `MemoryHigh=29G`, `MemoryMax=32G` for all four (above), `MemorySwapMax=0`, `TasksMax=8192`; 14G per runner | 2 (instances 1 and 2, label `heavy`, which `check`, `surrealdb-newest` and `mutants` require) | `CARGO_BUILD_JOBS=8` (since 2026-12-08; 4 before) | 16 |

**Muster's numbers.** A cold `check` was measured on the PC on 2026-11-24, with CI's settings then (4 build jobs, line-tables-only debug info, no incremental compilation), sampled every half second. clippy peaked at 4.5 GiB of anonymous memory (6.2 GiB with page cache), and the test build at 6.8 GiB (9.9 GiB). The two run one after the other, so a job peaks at the test build. One rustc, on `surrealdb_core`, reaches about 6.3 GiB by itself, so `CARGO_BUILD_JOBS` bounds the number of processes, not their size. At 4 build jobs, two heavy runners building from cold at once came to about 13.6 GiB of anonymous memory, plus well under 1 GiB for `deny` or `links` on the third runner, and `ci-muster.slice` was 20G: 2 × 9.9 GiB, the two cold jobs with their page cache, since 16G would have left under 2 GiB for the linkers' inputs in the page cache, which is how the 2026-11-24 stall began.

Since 2026-12-08 `ci.yml` builds with 8 jobs, so that two `check` jobs at once use the PC's 16 threads. 8 jobs add about 4 linkers or small rustc processes to each job's peak, at up to 0.7 GiB each: an estimated 9 to 10 GiB of anonymous memory a job, about 13 GiB with its page cache. That is an estimate, not a measurement, and `MemoryPeak` can't settle it: it counts the page cache, which fills a runner to its cap. On 2026-12-08, after this pull request's own 8-job cold builds under the old caps, runners 1 and 2 both showed `MemoryPeak` at exactly their 12G cap, with `memory.events` at `oom 0` and `oom_kill 0` and only reclaim at the cap (`max`). The figure that matters is anonymous memory: sample `anon` in the runner's `memory.stat` (`/sys/fs/cgroup/ci.slice/ci-muster.slice/<unit>/memory.stat`) during a cold `check`, as on 2026-11-24, and check `memory.events` for `oom_kill`. So each runner is capped at 14G, and `ci-muster.slice` at 32G (`MemoryMax`), with `MemoryHigh=29G`, the same ratio as `ci.slice`'s 40G to 44G: two heavy jobs at 14G, 28G, fit under `MemoryHigh`, with the rest for a light job on the third runner; past 29G the kernel reclaims and slows the jobs before the cap fails one. To change them, edit `SLICE_MEMORY_HIGH`, `SLICE_MEMORY_MAX` and `RUNNER_MEMORY_MAX` in `setup-runner.sh` and run the script again for each instance. A drop-in from `systemctl edit ci-muster.slice` wouldn't last, because the script sets Muster's slice back to its own values on every run.

**The tests under nextest.** Since 2026-12-24 `check` runs the tests with cargo-nextest, 8 at once across all the test binaries, half of the PC's threads for each of two heavy jobs ([the test step](../../docs/development/pull-requests.md#the-test-step)). Memory isn't what bounds it: with 16 at once, whole runs peaked at 3.4 to 4.3 GiB of anonymous memory, sampled every 5 s, against 2.4 GiB for `cargo test`, all under the build's peak, which still sizes the caps. CPU is: a run takes 70 to 95 CPU-minutes, about what `cargo test` takes (75), but in less time, so a third `check` beside two others adds no throughput. Runs held to a half and a third of its processors suggested about 12 minutes each with two sharing the PC and about 17 with three, and at a third two tests failed for want of CPU. On the runners, beside another `check`, the tests took 12 to 22 minutes, so how long a run takes depends on what else the PC is doing ([the five runs](../../docs/development/pull-requests.md#the-test-step)).

The nightly and weekly jobs (`nightly.yml`) run on the same runners at 02:30, inside the same caps: `surrealdb-newest` and `mutants` on the heavy runners, each a `check`-sized build at most, and `mutants` holds one heavy runner for up to about five and a half hours on Sunday mornings.

# The host's CI budget

The Debian PC (`acruzdebian`, 62 GB, 8 cores and 16 threads) runs the self-hosted CI runners of several repositories, as well as the user's own work: the Rex agents' cargo builds, `musterd` and SurrealDB. GitHub schedules each repository's jobs on its own and never coordinates them across repositories, so caps set per project only add up. On 2026-11-24 they added up to more than the machine. This note is for whoever sets up CI runners on the PC, in any repository. It describes the one budget they all share.

## The slices

```text
-.slice
├── system.slice
├── user.slice                    the user's sessions and agents
│   └── user-<uid>.slice          a CI user's rootless Docker daemon, capped on its own (below)
└── ci.slice                      every project's CI: MemoryHigh=40G, MemoryMax=44G, CPUWeight=20, IOWeight=20
    ├── ci-muster.slice           aacruzgon/muster: MemoryHigh=29G, MemoryMax=32G for its four runners
    └── ci-<project>.slice        one per project, with optional caps of its own
```

- **`ci.slice`** is the parent, and its caps hold for everything under it together. It is installed by the first setup that needs it (Muster's [`setup-runner.sh`](setup-runner.sh)) only if `/etc/systemd/system/ci.slice` is missing. No setup rewrites it: the file says so in its header. Its CPU weight of 20 against the default 100 of `system.slice` and `user.slice` means CI uses idle CPU and yields to everything else. Its I/O weight of 20 does nothing on the PC today ([Disk priority](#disk-priority)).
- **A child per project**, named `ci-<project>.slice`. A dash in a slice name is a level of the tree ([systemd.slice(5)](https://www.freedesktop.org/software/systemd/man/latest/systemd.slice.html)), so `ci-muster.slice` is a child of `ci.slice`. Keep `<project>` free of dashes: `ci-cs4470-ed.slice` would be a grandchild, under an implicit `ci-cs4470.slice`. Use one word, such as `ci-cs4470.slice` or `ci-hfs.slice`.
- **A child's own caps are optional.** A child with a `MemoryMax=` of its own keeps one project's runners from taking the whole budget. A child without one shares the parent's. Weights in a child are relative to its siblings only, so equal weights share CI's part of the CPU evenly between projects.

### Why `MemoryHigh` sits below `MemoryMax`

`MemoryHigh=` is a soft limit. Once the slice's processes use more than that, the kernel reclaims their memory hard and throttles their allocations, so CI slows down. `MemoryMax=` is the hard limit. There the kernel's OOM killer kills a process in the slice, and that fails a job. The 4 GB between them let a burst, such as two big links landing at once, slow CI instead of failing it, and `ci.slice` can't take the rest of the PC's memory either way. The two caps leave 18 GB of the 62 GB for everything else, which includes the CI memory that is [outside `ci.slice`](#the-host-total).

Page cache counts too. Near either limit, the kernel evicts the cached files that CI's own processes are reading. On 2026-11-24 that is what stalled Muster's links for hours: three jobs each ran 16 compiles and links inside a 16 GB slice, and the kernel evicted the linkers' input files as fast as they were read. A cap keeps CI from taking the machine. It doesn't make an overcommitted CI fast. That needs fewer builds at once, which is what the ledger below is for.

### Disk priority

**`IOWeight=` has no effect on the PC's disk today**, on `ci.slice`, on the child slices and on the units in them. The NVMe (`nvme0n1`) uses the `none` I/O scheduler and has no io.cost model, so nothing acts on the weights: CI's use of the disk is not de-prioritised, and its reads and writes compete as equals with the user's work and everything else on that disk. Making disk priority work is follow-up CI5, which is being measured. To see the two settings: `cat /sys/block/nvme0n1/queue/scheduler` and `cat /sys/fs/cgroup/io.cost.model` (empty). The idle I/O class that Muster's pre-job hook gives its deletes (`ionice -c 3` in [`job-started.sh`](job-started.sh)) does nothing there either: only the BFQ and mq-deadline schedulers honour I/O priority classes ([ioprio.rst](https://github.com/torvalds/linux/blob/v6.12/Documentation/block/ioprio.rst)).

### Changing the budget

On the host:

```sh
sudo systemctl edit ci.slice        # e.g. [Slice] MemoryHigh=36G and MemoryMax=40G, in a drop-in
systemctl show -p MemoryHigh -p MemoryMax -p CPUWeight -p IOWeight ci.slice
cat /sys/fs/cgroup/ci.slice/memory.high /sys/fs/cgroup/ci.slice/memory.max
```

The drop-in (`/etc/systemd/system/ci.slice.d/override.conf`) applies at once, to running jobs too, and outlives every project's setup script, because none of them touches it. Tell the other projects' orchestrators when you change it, and update the ledger.

## Adding a project's runners

1. **`ci.slice`.** If `/etc/systemd/system/ci.slice` is missing, install it with the contents that Muster's `setup-runner.sh` writes (step 7), header included. Never overwrite an existing one.
2. **The child slice**, `/etc/systemd/system/ci-<project>.slice`, with the project's own caps if it wants any:

   ```ini
   [Unit]
   Description=CI runners for <owner>/<repo>
   Before=slices.target

   [Slice]
   MemoryMax=16G
   MemorySwapMax=0
   TasksMax=8192
   ```

3. **Register the runner** as usual: `config.sh --url https://github.com/<owner>/<repo> --name <name> --labels <labels>`, with a registration token from `gh api -X POST repos/<owner>/<repo>/actions/runners/registration-token --jq .token`.
4. **Put its unit in the child**: `Slice=ci-<project>.slice` in the unit's `[Service]` section. If your setup writes the unit itself, write the line there. For a unit made by the runner's `svc.sh install`, use a drop-in, since `svc.sh` rewrites its own file: `sudo systemctl edit actions.runner.<owner>-<repo>.<name>.service`, then add `[Service]` and `Slice=ci-<project>.slice`.
   A runner whose jobs run their containers through a rootless Docker daemon keeps its memory in two places. The containers run under that daemon, in the runner user's own systemd instance (`user@<uid>.service`, in `user-<uid>.slice` under `user.slice`), not in the runner's unit, so `Slice=` on the unit doesn't move them, and their memory counts in `user-<uid>.slice`, outside `ci.slice`. `systemd-cgls -u user-<uid>.slice` shows the daemon's `docker.service` and its containers. That user's manager stays where it is: [cap its slice](#rootless-docker) instead.
5. `sudo systemctl daemon-reload`, then `sudo systemctl restart <unit>`, and check: `systemctl show -p Slice <unit>` names the child, and `systemd-cgls /ci.slice` shows the runner under it.
6. **Add the project's row to the ledger** below, through a pull request in aacruzgon/muster, or by asking its orchestrator.

Every runner also has to [hide the host's tailscaled socket](#hiding-the-hosts-tailscaled-socket).

### Hiding the host's tailscaled socket

`/run/tailscale/tailscaled.sock` is world-writable, and `tailscaled` makes connections as root for any caller of its LocalAPI, with no further permission check. Since 1.100 (the PC runs 1.106.3) it connects only to the addresses it routes: the user's tailnet, and a subnet route's or an exit node's addresses if the host uses one (the PC uses neither); before that, to any address. A job that can open the socket therefore gets past its runner's egress rules and network namespace, to the tailnet, as the host. Every runner hides the folder, in its unit or, for a unit that `svc.sh` made, in a drop-in:

```ini
[Unit]
After=tailscaled.service

[Service]
InaccessiblePaths=-/run/tailscale
```

- **`After=`** is there because the `-` skips a path that is missing when the runner starts, and `tailscaled` creates the folder only as it starts. On 2026-11-28 every runner on the PC got the `InaccessiblePaths=` line, without `After=`, in a drop-in named `70-hide-tailscaled.conf`.
- **After a restart of `tailscaled`**, a package upgrade's included, the daemon's unit replaces the folder and runners already running see the new one. For Muster, run `sudo bash setup-runner.sh --instance N` for each instance. If the script can't confirm the socket is hidden inside a runner, it waits for the current job, restarts the runner and checks again. For the other projects, restart each runner once its job has finished.
- **The folder's permissions are the second layer**, and hold through that. Since 2026-11-28 a drop-in on the host, `/etc/systemd/system/tailscaled.service.d/50-socket-access.conf`, makes it `root:acruzgon`, mode 0750, on every start of `tailscaled`, so a runner user outside the group `acruzgon` can't enter it. No setup script writes that drop-in.
- **Check each running unit**; this prints `hidden` when it holds: `sudo nsenter -t "$(systemctl show -p MainPID --value <unit>)" -m test ! -e /run/tailscale/tailscaled.sock && echo hidden`.
- **The setting covers only the unit's own processes.** A [rootless Docker](#rootless-docker) daemon runs outside the runner's unit, so this doesn't cover its containers; only the folder's permissions do.

### Rootless Docker

A project whose CI uses rootless Docker under systemd can't move that user's manager into `ci.slice`: hfs-Cassandra-CS4411's orchestrator found that polkit then refuses the containers' scopes. Its explanation: runc, as root in RootlessKit's user namespace, takes the user it runs for from the user bus's `OwnerUID` ([`DetectUID`](https://github.com/opencontainers/cgroups/blob/v0.1.1/systemd/user.go#L55-L88), called from [runc](https://github.com/opencontainers/runc/blob/v1.5.3/rootless_linux.go#L13-L52)), which systemd derives only from a `user-<UID>.slice` in the bus's cgroup path ([`cg_path_get_owner_uid`](https://github.com/systemd/systemd/blob/v262.2/src/basic/cgroup-util.c#L1134-L1157)). A slice under `ci.slice` is named `ci-…`, so there is none, runc takes itself for root and asks the system manager for the scope, and the system manager's `StartTransientUnit` asks polkit ([dbus-manager.c](https://github.com/systemd/systemd/blob/v262.2/src/core/dbus-manager.c#L1205-L1237)). Each step matches those sources, but `DetectUID` reads `OwnerUID` only when `ROOTLESSKIT_PARENT_EUID`, which RootlessKit sets for its child, is missing, and whether Docker's runc gets that variable wasn't checked: the rule below rests on what HFS saw.

Cap the user slice instead, with `MemoryMax=` and no swap:

```sh
sudo systemctl edit user-<uid>.slice   # [Slice] MemoryMax=8G and MemorySwapMax=0
```

`ci.slice`'s `MemoryHigh` doesn't see that memory, and neither does its `MemoryMax`, so count it in [the host total](#the-host-total). `ci.slice`'s CPU weight doesn't reach those containers either.

### Moving a runner that is already running

The same steps 1, 2 and 4, then `sudo systemctl daemon-reload` (`systemctl edit` does it for you) and restart the runner, but only once its current job has finished: without the reload, the restart starts the unit on its old settings, in its old slice. Restarting a runner cancels its job. While a job runs, its `Runner.Worker` process is in the unit's cgroup (`systemctl show -p ControlGroup <unit>`). A unit keeps running in its old slice until it is restarted. Once no process is left in the old slice (`systemd-cgls` shows it empty), `sudo systemctl stop <old>.slice`, delete its file if it had one, and `sudo systemctl daemon-reload`. Stopping a slice stops every unit still in it, so check that it is empty first. Muster's `setup-runner.sh` does all of this for its own runners (steps 7, 9 and 10).

## Removing a project's runners

1. On the host, for each runner: `sudo systemctl stop <unit>`. Then, in the runner's folder, `sudo ./svc.sh uninstall` if `svc.sh` installed the unit. Otherwise disable the unit and delete its file and drop-ins.
2. Unregister it: `./config.sh remove --token <token>`, as the runner's user, with a removal token from `gh api -X POST repos/<owner>/<repo>/actions/runners/remove-token --jq .token`. You can also remove it in the repository's settings (Actions > Runners).
3. Once none of the project's units is left, delete `/etc/systemd/system/ci-<project>.slice` and run `sudo systemctl daemon-reload`.
4. Delete the project's row from the ledger.

`ci.slice` and the other projects' children are unaffected: removing a child changes neither the parent's caps nor anyone else's. Leave `ci.slice` in place, even when the last project goes. It costs nothing empty, and the next setup expects it.

## Ports

Every project's tests and CI on the PC bind loopback ports, and two that pick the same fixed port collide: the second one's server fails to start, or a test connects to the other project's server. Linux hands out ports from 32768 to 60999 (`/proc/sys/net/ipv4/ip_local_port_range`), both for a bind of port 0 and for the source port of an outgoing connection, so a fixed port belongs below 32768. macOS's ephemeral range is 49152 to 65535, so a block below 32768 is also free there. A runner in a network namespace of its own (Muster's, and cs4471-dynamism's `ci.yml`, through `ci-netns.sh`) can't collide with the host. A runner on the host's network can, and so can a container port Docker publishes on the host, and the tests that agents and the user run outside CI.

**Before adding a fixed port**, check this table, and add your project's row in the same pull request. Port 0 needs no row. The table was read from each project's active workflows and the scripts they run, on 2026-11-25; `.github/disabled-workflows` doesn't count until a workflow there is enabled again.

| Project | Range | What binds it |
| --- | --- | --- |
| aacruzgon/muster | 23000–24499 | `muster-testkit`'s `ScratchServer`: one `surreal start` per test that needs a server, in CI (in its namespace) and local tests on the host; also `musterd admin restore-test`'s throwaway `surreal start memory`, including the hourly `muster-backup` job on the PC and the weekly Mac drill. Both choose a random free port of this block |
| aacruzgon/muster | 8000 (127.0.0.1), 7070 (the tailnet address) | the live SurrealDB and `musterd` ([Topology](../../docs/topology.md)) |
| aacruzgon/hfs-Cassandra-CS4411 | 29142–29232, 29242–29332, 29442–29532, 29842–29932 | a Cassandra container published on 127.0.0.1 at `CASSANDRA_BASE_PORT + 10 × HFS_CI_SLOT` (slot 0 to 9), from `fmt-clippy-cassandra.yml` (29142), `cassandra-coverage.yml` and `fhir-versions.yml` (29242), `cassandra-flaky.yml` (29442) and `cassandra-mutants.yml` (29842); the slot step refuses a port of 32768 or more |
| aacruzgon/hfs-Cassandra-CS4411 | 29642–29644 | the three-node Cassandra cluster of `cassandra-three-node.yml` |
| aacruzgon/hfs-Cassandra-CS4411 | 18080–19500, in places | `release-smoke.sh` (18080), `fhir-bench` (`BASE_PORT=18400` + 0 to 3, `BENCH_PORT=18471` and `BENCH_PORT + 100`) and the `crates/hfs/tests/bulk_submit` scripts (18432 to 19457); only disabled workflows run them now, and they come back with them |
| aacruzgon/cs4471-dynamism | 18080–18295 | `scripts/pr2-demo.sh`'s `free_port 18080` and `free_port 18096`, each searching 200 ports, in `ci.yml`'s `system` job; inside the runner's namespace, so not on the host's loopback |
| aacruzgon/cs4470-ed-simulation | none | nothing in its active workflows binds a fixed port; its runners are on the host's network, so a port it adds lands there |

## The ledger

One row per project with runners on the PC. **Rule of thumb:** add up, over every project, the heavy runners times the build jobs each of their jobs runs at once (`CARGO_BUILD_JOBS`, `make -j` and so on). Each of those processes can take 1 GB or more: a rustc of a big crate, or a linker of a binary that links SurrealDB, at about 0.7 GB with line-tables-only debug info. The total should fit in `ci.slice`'s `MemoryHigh` (40 GB) with room to spare, and stay near the 16 threads. GitHub doesn't coordinate jobs across repositories, so this sum is the only thing that keeps every project's CI from peaking at once past the budget.

**Muster's numbers.** A cold `check` was measured on the PC on 2026-11-24, with CI's settings then (4 build jobs, line-tables-only debug info, no incremental compilation), sampled every half second. clippy peaked at 4.5 GiB of anonymous memory (6.2 GiB with page cache), and the test build at 6.8 GiB (9.9 GiB). The two run one after the other, so a job peaks at the test build. One rustc, on `surrealdb_core`, reaches about 6.3 GiB by itself, so `CARGO_BUILD_JOBS` bounds the number of processes, not their size. At 4 build jobs, two heavy runners building from cold at once came to about 13.6 GiB of anonymous memory, plus well under 1 GiB for `deny` or `links` on the third runner, and `ci-muster.slice` was 20G: 2 × 9.9 GiB, the two cold jobs with their page cache, since 16G would have left under 2 GiB for the linkers' inputs in the page cache, which is how the 2026-11-24 stall began.

Since 2026-12-08 `ci.yml` builds with 8 jobs, so that two `check` jobs at once use the PC's 16 threads: cs4471-dynamism and hfs-Cassandra-CS4411 have finished, and cs4470-ed-simulation's CI is light. 8 jobs add about 4 linkers or small rustc processes to each job's peak, at up to 0.7 GiB each: an estimated 9 to 10 GiB of anonymous memory a job, about 13 GiB with its page cache. That is an estimate, not a measurement, and `MemoryPeak` can't settle it: it counts the page cache, which fills a runner to its cap. On 2026-12-08, after this pull request's own 8-job cold builds under the old caps, runners 1 and 2 both showed `MemoryPeak` at exactly their 12G cap, with `memory.events` at `oom 0` and `oom_kill 0` and only reclaim at the cap (`max`). The figure that matters is anonymous memory: sample `anon` in the runner's `memory.stat` (`/sys/fs/cgroup/ci.slice/ci-muster.slice/<unit>/memory.stat`) during a cold `check`, as on 2026-11-24, and check `memory.events` for `oom_kill`. So each runner is capped at 14G, and `ci-muster.slice` at 32G (`MemoryMax`), with `MemoryHigh=29G`, the same ratio as `ci.slice`'s 40G to 44G: two heavy jobs at 14G, 28G, fit under `MemoryHigh`, with the rest for a light job on the third runner; past 29G the kernel reclaims and slows the jobs before the cap fails one. To change them, edit `SLICE_MEMORY_HIGH`, `SLICE_MEMORY_MAX` and `RUNNER_MEMORY_MAX` in `setup-runner.sh` and run the script again for each instance. A drop-in from `systemctl edit ci-muster.slice` wouldn't last, because the script sets Muster's slice back to its own values on every run.

**The tests under nextest.** Since 2026-12-24 `check` runs the tests with cargo-nextest, 8 at once across all the test binaries, half of the PC's threads for each of two heavy jobs ([the test step](../../docs/development/pull-requests.md#the-test-step)). Memory isn't what bounds it: with 16 at once, whole runs peaked at 3.4 to 4.3 GiB of anonymous memory, sampled every 5 s, against 2.4 GiB for `cargo test`, all under the build's peak, which still sizes the caps. CPU is: a run takes 70 to 95 CPU-minutes, about what `cargo test` takes (75), but in less time, so a third `check` beside two others adds no throughput. Runs held to a half and a third of its processors suggested about 12 minutes each with two sharing the PC and about 17 with three, and at a third two tests failed for want of CPU. On the runners, beside another `check`, the tests took 12 to 22 minutes, so how long a run takes depends on what else the PC is doing ([the five runs](../../docs/development/pull-requests.md#the-test-step)).

**Does `ci.slice` still hold the sum?** `ci.slice`'s 40G and 44G don't depend on the children's caps adding up, and they never did: the children's `MemoryMax` values (now 32 + 24 + 14 + 28 = 98 GB) were already far above 44 GB before this change (86 GB). cgroup v2 charges every process's memory to each slice above it, so whatever the children's caps, the kernel reclaims across all of CI from 40 GB and kills inside `ci.slice` at 44 GB; a child's cap only keeps one project from taking all of it. What the change does is let Muster take up to 32 of those 44 GB. With the other projects as they are now, the expected peak is Muster's two cold `check` jobs (about 26 GiB with page cache) plus cs4470-ed-simulation's (at most its own 14G cap): about 40 GB, at `ci.slice`'s `MemoryHigh`, where CI slows rather than fails, and still 18 GB below the PC's 62 GB. If cs4471-dynamism's or hfs-Cassandra-CS4411's CI becomes busy again, the jobs at once slow down under `ci.slice`, and Muster's `CARGO_BUILD_JOBS` should go back to 4.

The nightly and weekly jobs (`nightly.yml`) run on the same runners at 02:30, inside the same caps: `surrealdb-newest` and `mutants` on the heavy runners, each a `check`-sized build at most, and `mutants` holds one heavy runner for up to about five and a half hours on Sunday mornings.

The other rows are as each project's orchestrator supplied them, and their units, slices and memory caps match `systemctl show` on the PC on 2026-11-25.

| Project | Runner services (`actions.runner.<owner>-<repo>.*`) | Child slice and caps | Heavy runners | Build jobs per job | Heavy × jobs |
| --- | --- | --- | --- | --- | --- |
| aacruzgon/muster | `debian-muster-ci`, `-2`, `-3`, `-4` (user `muster-ci`; `-4` is the light runner, which never builds the workspace) | `ci-muster.slice`: `MemoryHigh=29G`, `MemoryMax=32G` for all four (above), `MemorySwapMax=0`, `TasksMax=8192`; 14G per runner | 2 (instances 1 and 2, label `heavy`, which `check`, `surrealdb-newest` and `mutants` require) | `CARGO_BUILD_JOBS=8` (since 2026-12-08; 4 before) | 16 |
| aacruzgon/cs4471-dynamism | `alan-debian-ci`, `-ci-2`, `-ci-3` (user `dynamism-ci`) and `alan-debian-images` (user `dynamism-images`) in `ci-dynamism.slice`; `alan-debian-host-b` (`dynamism-runner`, deploy only, no cargo) stays in `system.slice`, 2G; rootless Docker stays outside `ci.slice`: images in `user-1008.slice` (`MemoryMax=8G`), Host B in `user-1006.slice` (`MemoryMax=4G`) | `ci-dynamism.slice`: `MemoryMax=24G` for all four, `MemorySwapMax=0`, `TasksMax=8192`, CPU and I/O weight 20; 12G per CI runner, 2G for the images runner's job steps | 2 (instances 1 and 2, label `heavy`, required by `rust` and `system`), plus 1 image build at a time | `CARGO_BUILD_JOBS=4` in CI and in the image build | 8 in `ci.slice` (2 × 4), plus 4 for the image build in `user-1008.slice`: 12 on the host |
| aacruzgon/cs4470-ed-simulation | `debian-cs4470-1`, `-2` (user `cs4470-ci`, no sudo/docker) | `ci-cs4470.slice`: `MemoryHigh=12G`, `MemoryMax=14G`, `MemorySwapMax=0`, `TasksMax=8192`, CPU/IO weight 20; per runner 5G/6G (runner 1) and 10G/12G (runner 2, heavy) | 1 (`debian-cs4470-2`, label `cs4470-heavy`) | `CARGO_BUILD_JOBS=4`, `CARGO_PROFILE_DEV/TEST_DEBUG=line-tables-only` | 4 |
| aacruzgon/hfs-Cassandra-CS4411 | `acruzdebian`, `acruzdebian-2` (user `gh-runner`) | `ci-hfs.slice`: `MemoryMax=28G` for the two runners, `MemorySwapMax=0`, `TasksMax=8192`, `CPUWeight=20`, `IOWeight=20` (set on 2026-11-25 with `systemctl set-property`, in drop-ins under `/etc/systemd/system.control/ci-hfs.slice.d/`; [HFS PR #115](https://github.com/aacruzgon/hfs-Cassandra-CS4411/pull/115)); 20G per runner. Outside `ci.slice`: `gh-runner`'s user manager (`user@1005.service`: rootless Docker and every Cassandra container) stays in `user-1005.slice`, capped there at `MemoryMax=8G`, `MemorySwapMax=0`, since rootless runc needs a `user-<UID>.slice` path | 1 (`acruzdebian`: `hfs-cassandra-medium`, `hfs-cassandra-heavy` and `hfs-cassandra-light`; `acruzdebian-2`: `hfs-cassandra-light` only) | `CARGO_BUILD_JOBS=4` | 4 (8 with the light builds) |

**cs4470-ed-simulation's peaks**, by its own roadmap's task ids: today its CI builds only docs (2.9 GB at peak); from I1 its pull-request gate builds on both runners (2 × 4 = 8 build processes at peak); from I4 a Bevy wasm fat-LTO link of 7.0 GiB runs on runner 2.

### The host total

**Build processes** (heavy × jobs, from the rows above): Muster 16 (8 until 2026-12-08), cs4471-dynamism 8, cs4470-ed-simulation 4 and hfs-Cassandra-CS4411 4 make 32 in `ci.slice`, and cs4471-dynamism's image build, 4 more in `user-1008.slice`, makes **36 on the host**. HFS's light builds raise that to 40, and cs4470's second runner, from its I1, to 44. All of these are above the 16 threads that the rule of thumb aims to stay near; with cs4471-dynamism's and HFS's CI finished, the ones that run are Muster's 16 and cs4470's 4, 20 at most.

**Memory** capped outside `ci.slice` comes to another 22 GB: `user-1005.slice` 8 GB (hfs-Cassandra-CS4411), `user-1008.slice` 8 GB and `user-1006.slice` 4 GB (cs4471-dynamism's rootless Docker), and 2 GB for cs4471-dynamism's deploy runner in `system.slice`. With `ci.slice`'s 44 GB that is 66 GB of caps on a 62 GB machine. A cap is a limit, not a reservation, but if all of them filled at once, they would leave nothing for the user's work.

# CI runners

Muster's CI ([`ci.yml`](../../.github/workflows/ci.yml)) runs on four self-hosted runners on the Debian PC, the machine that also runs `musterd` and SurrealDB. GitHub-hosted runners stopped starting this account's private-repository jobs on 13 November 2026 (the included Actions minutes ran out), and self-hosted runners use no minutes. The setup is the CI runner setup of `cs4471-dynamism` (`deploy/ci-runner/`, 23 November 2026) with Muster's names and caps; the reasoning behind each part is in that repository's README and in the comments of [`setup-runner.sh`](setup-runner.sh).

| | |
|---|---|
| Runner names | `debian-muster-ci`, `debian-muster-ci-2`, `debian-muster-ci-3`, `debian-muster-ci-4` |
| Labels | `self-hosted`, `Linux`, `X64`, `muster-ci`; instances 1 and 2 also `heavy`, and instance 4 `light` ([below](#heavy-and-light-runners)) |
| User | `muster-ci`, its own group only: no sudo, no Docker, not the `muster` user that owns the live database |
| Services | `actions.runner.aacruzgon-muster.debian-muster-ci[-N].service`, all in `ci-muster.slice`, a child of the host's CI budget, `ci.slice` ([HOST-CI-BUDGET.md](HOST-CI-BUDGET.md)) |
| Egress rule | `muster-ci-egress.service`, nftables table `inet muster_ci` |
| Per runner | its own folder (`~/actions-runner[-N]`), cargo and rustup homes (`~/.cargo[-N]`, `~/.rustup[-N]`) and target directory (`~/target[-N]`) |
| Jobs at a time | Four, one per runner, of which at most as many as carry `heavy` build the workspace |

## What a job can't reach

A job runs code from any branch or pull request, so it is contained rather than trusted:

- **The live database.** Each runner, and so each job, has a network namespace of its own: `127.0.0.1` in a job is the job's own loopback, so a test can start its own SurrealDB or `musterd` there, but the live SurrealDB on the PC's loopback (port 8000) is unreachable. The egress rule blocks the PC's own addresses, the home network, the tailnet (so `musterd` on 7070 too) and all IPv6. SurrealDB's data (`/var/lib/muster`) and the database's root password (`/etc/muster`) are inaccessible ([operations](../../docs/operations.md#services-on-the-pc), [security](../../docs/security.md)). `musterd`'s state, configuration, tokens and admin socket are in `acruzgon`'s home and `/run/user`, hidden with the other homes.
- **Other projects' runners and the user's files.** `/home` shows only `muster-ci`'s home; other users' processes are invisible; the Docker sockets are unusable.
- **The PC's Tailscale daemon.** `/run/tailscale`, which holds `tailscaled`'s world-writable socket, is inaccessible: `tailscaled` makes connections as root for callers of its LocalAPI, past the egress rule. Each runner starts after `tailscaled`, and the setup also checks inside each running runner that the socket isn't there. **A restart of `tailscaled` (a package upgrade's included) undoes this in runners already running** by replacing the folder. Run `setup-runner.sh` again for each instance to [restore the mount](HOST-CI-BUDGET.md#hiding-the-hosts-tailscaled-socket). The PC covers that on the host, outside this setup: a drop-in, `/etc/systemd/system/tailscaled.service.d/50-socket-access.conf`, makes the folder `root:acruzgon`, mode 0750, on every start of `tailscaled`, so `muster-ci` can't enter it (a new host needs the same).
- **The user's work.** All four runners together are capped at 32 GB of memory with no swap, and slowed down from 29 GB; each is capped at 14 GB, with CPU weight 20 (the default is 100), so CI uses idle CPU and yields to everything else. They set I/O weight 20 too, which has no effect on the PC's disk today, so CI's use of the disk is not de-prioritised ([Disk priority](HOST-CI-BUDGET.md#disk-priority), follow-up CI5). Every project's CI on the PC shares one budget above that, `ci.slice`: it reclaims from 40 GB and stops at 44 GB ([HOST-CI-BUDGET.md](HOST-CI-BUDGET.md)). The CPU (8 cores, 16 threads) is shared with the other projects' runners: when they run CI at once, each job takes longer.

`setup-runner.sh` checks each of these from inside the sandbox, with the unit's own settings, before it starts a runner, and fails if any of them doesn't hold. `/var/lib/muster` and `/etc/muster` don't exist until Muster is installed on the PC ([risks](../../docs/risks.md), item 2), and a runner started before they existed doesn't hide them: **run `setup-runner.sh` again for each instance after creating them**. It then checks them too, and restarts each runner onto them.

What a job can change is its runner's own state, which outlives the job: the runner's folder (including the `.env` that sets the hook), the cargo and rustup homes and the target directories, all the runners' alike, since they run as one user. A job can therefore change what later jobs run, on any branch, `main` included: CI's results are only as trustworthy as every branch it runs. The audit of a pull request is what checks that its CI ran what `main`'s `ci.yml` would have; [Reset](#operating-them) the runners if one may have been tampered with.

The pre-job hook ([`job-started.sh`](job-started.sh)) logs every job and refuses workflows other than `ci.yml` and `nightly.yml`, events other than `pull_request`, `push`, `schedule` and `workflow_dispatch`, and `nightly.yml` on any event but `schedule` and `workflow_dispatch`; it is a tripwire, not the boundary, since a job can turn it off for later jobs.

## DNS

A job asks public resolvers (1.1.1.1, 9.9.9.9 and 8.8.8.8), not the PC's resolver, systemd-resolved. The PC's resolver sends `*.ts.net` names to the tailnet's MagicDNS and every other name to the router, so a job that used it could look up the names of devices on the tailnet and the home network, and send data out in DNS queries past the egress rule.

`setup-runner.sh` installs `/etc/runner-dns/resolve/stub-resolv.conf` and `resolv.conf` in that same directory, both listing the three public resolvers with no search domains. Each runner's `75-runner-dns.conf` drop-in binds the directory over `/run/systemd/resolve`. The host's `/etc/resolv.conf` must link to either of those names under `/run/systemd/resolve`, so the same link in a job leads to the public resolver file. The mount hides resolved's Varlink socket, so glibc falls through from its `resolve` module to `dns`. The drop-in also hides Avahi's socket.

Setup uses the exact paths and contents already installed by the PC's `/home/acruzgon/runner-dns.sh`, including one drop-in per unit, and leaves identical files in place. New runners get these files directly from setup. On the PC the host script also manages the D-Bus policy at `/etc/dbus-1/system.d/runner-dns.conf`, which blocks direct requests from `muster-ci` to resolved and Avahi, and the `inet runner_dns` nftables table, which restricts its DNS traffic to the three public resolvers. That table runs before `inet muster_ci` and rejects access to the 127.0.0.53 stub that Muster's egress rule allows for host-side setup. Setup installs neither: on a host without `runner-dns.sh`, a job can still ask resolved over D-Bus and send DNS queries to any public server. Both hold for the user `muster-ci`, and so for every instance. Use `sudo bash ~/runner-dns.sh check` on the PC to verify those host-wide protections; it checks the units its own list names, so add a new instance's unit to that list.

The setup's DNS and HTTPS probes run with the job's DNS mounts and network wrapper, and setup verifies the resolver file and hidden sockets inside the running unit's mount namespace. The earlier host-side downloads still use the host's network and resolver view. Run `bash deploy/ci-runner/setup-runner.sh --dry-run --instance N` from a Debian checkout to preview the three DNS files for instance `N` without sudo.

The PC's wired link (`enp5s0`, `igb` driver) drops now and then: on 2026-12-08 its carrier had gone down 23 times in 36 hours, then 4 times in 3 minutes at a load average of 45 to 49. Whether load causes it isn't known: the 19 minutes after that burst, still heavily loaded, had no drop. About 18 seconds after a drop (or after the last of two close together), resolved loses the link's DNS server for 1.5 to 3.5 seconds, presumably while NetworkManager reconfigures the link (its log needs root). In between, resolved has no server for public names and fails every lookup at once (`io.systemd.Resolve.NoNameServers`): glibc reports a temporary failure, `getent hosts` exits with 2 and prints nothing, and `curl` says `Could not resolve host`. That is the likely cause of the failure on 2026-12-08, when `setup-runner.sh` still ran its DNS probe through resolved.

A job doesn't ask resolved, but its queries leave over the same link. The SurrealDB download of CI run 48213207459 failed with `Could not resolve host` after 10 seconds, on a runner that was using the public resolvers. A drop may have caused it, but nobody was watching the link, and what a drop does to a job's lookups hasn't been measured.

Every `curl` download in `ci.yml` and `nightly.yml` retries after 1, 2, 4, 8 and 16 seconds, as do the nightly release lookup and `setup-runner.sh`'s DNS and HTTPS checks. `actions/checkout` and `taiki-e/install-action` retry on their own. Both workflows set `CARGO_NET_RETRY=10` for Cargo's crate downloads and index requests.

The same backoff handles transient network errors from `cargo update --dry-run` and `cargo deny fetch` before the offline advisory and licence checks, a first install of the pinned toolchain, and the `openapi` job's `git fetch` on pushes to `main` and manual runs. The nightly and weekly reports retry issue lookups. They retry issue creation, comments and closure only after a connection failure before the request was sent, since reissuing a write after a lost response could duplicate an issue or comment.

The kernel log shows why the PC's link goes down (`sudo journalctl -k -g 'igb|enp5s0'`).

## Setting them up

`sudo` on the PC asks for a password, so this is run by you, from the Mac, with `gh` signed in as the repository's admin. Each instance needs its own registration token (valid for an hour, used once):

```sh
ssh acruzdebian 'mkdir -m 700 -p ~/muster-ci-setup'
scp ~/Github/muster/deploy/ci-runner/*.sh acruzdebian:muster-ci-setup/
for i in 1 2 3 4; do
  gh api -X POST repos/aacruzgon/muster/actions/runners/registration-token --jq .token \
    | ssh acruzdebian "umask 077; cat > ~/muster-ci-setup/token-$i"
done
ssh -t acruzdebian 'cd ~/muster-ci-setup && for i in 1 2 3 4; do sudo bash setup-runner.sh --instance $i token-$i || break; done'
```

`sudo` asks once. The script deletes each token file as it reads it. It can be run again at any time, per instance, without a token while the runner stays registered. It reinstalls the hook, the wrapper, the egress rule, Muster's slice and the unit, ensures the DNS files are in place, and repeats every check. It restarts a running runner after its current job if the unit or `ci-netns.sh` changed, or if the script can't confirm that the public resolver file is in use or the `tailscaled` socket is hidden. It verifies those mounts in the running unit. It installs `ci.slice` only if it is missing, and never rewrites it. Run on an install from before `ci.slice`, it moves each runner from `system-musterci.slice` into `ci-muster.slice` as it restarts it, and the run for the last instance stops and deletes the old slice once it is empty. Run it again after editing a file here, after a firewall change, after the PC's network changes, after creating Muster's paths on the PC, and after a restart of `tailscaled`.

To add one instance to a host that has the others, such as the light runner, do the same for it alone:

```sh
ssh acruzdebian 'mkdir -m 700 -p ~/muster-ci-setup'
scp ~/Github/muster/deploy/ci-runner/*.sh acruzdebian:muster-ci-setup/
gh api -X POST repos/aacruzgon/muster/actions/runners/registration-token --jq .token \
  | ssh acruzdebian 'umask 077; cat > ~/muster-ci-setup/token-4'
ssh -t acruzdebian 'cd ~/muster-ci-setup && sudo bash setup-runner.sh --instance 4 token-4'
```

It reloads the egress rule in place, reinstalls the shared hook, wrapper and slice file, and starts the new runner; it doesn't restart the others.

## Heavy and light runners

`check` builds and tests the whole workspace, and is what fills memory: up to 8 compiles and links at once (`CARGO_BUILD_JOBS` in [`ci.yml`](../../.github/workflows/ci.yml)), each up to about 0.7 GB for a binary that links SurrealDB. It runs only on a runner with the label `heavy`, which `setup-runner.sh` gives instances 1 and 2, so that at most two builds run at once; so do [`nightly.yml`](../../.github/workflows/nightly.yml)'s `surrealdb-newest` and `mutants`. The short jobs, `scope`, `deny`, `links` and `openapi`, need only `muster-ci` and run on any idle runner, as do the nightly `deny-fresh` and the report jobs.

**Instance 4 is the light runner:** it carries `light` and never `heavy`, so no `check` can take it, and a short job waits at most for the other short jobs in front of it. Before it, all three runners could be an hour into a `check` while a one-minute job waited. It has the same sandbox, egress rule, slice and caps as the others. A pull request that changes nothing Rust reads runs its `check` there too ([what a pull request runs](../../docs/development/pull-requests.md#what-a-pull-request-without-rust-runs)).

GitHub has no fallback in `runs-on`: a job that asks for a label no runner carries waits for up to 24 hours and then fails. So `ci.yml` asks for `light` only if a repository variable tells it to:

- **Without `CI_LIGHT_RUNS_ON`** (the default), the short jobs ask for `muster-ci` alone. GitHub gives them to whichever runner is idle, instance 4 or a heavy one, and they keep running if instance 4 is stopped or was never set up.
- **With it,** they run only on instance 4, and never hold a heavy runner for their minute. Set it once the runner shows as idle, and delete it before stopping that runner for good:

```sh
gh variable set CI_LIGHT_RUNS_ON --repo aacruzgon/muster --body '["self-hosted","muster-ci","light"]'
gh variable delete CI_LIGHT_RUNS_ON --repo aacruzgon/muster
```

`setup-runner.sh` gives instances 1 and 2 the label `heavy`, and instance 4 `light`, when it registers them. A runner registered before the label existed gets it from a repository admin: find the runners' ids, then add the label to `debian-muster-ci` and `debian-muster-ci-2`:

```sh
gh api repos/aacruzgon/muster/actions/runners --jq '.runners[] | [.id, .name, ([.labels[].name] | join(","))] | @tsv'
gh api -X POST repos/aacruzgon/muster/actions/runners/<id>/labels -f 'labels[]=heavy'
```

Add `heavy` **before** a `ci.yml` that requires it reaches any branch: until a runner carries `heavy`, every `check` job waits for one, for up to 24 hours. The label takes effect for the next job a runner picks up, with no restart.

**Instance 3 carries `heavy` too, added by hand** (seen on 2026-12-23), so three builds can run at once, one more than `setup-runner.sh` sets up and [the budget](HOST-CI-BUDGET.md#the-ledger) counts: three cold checks would want about 39 GiB with their page cache, over `ci-muster.slice`'s 29G and 32G. Take the label off to go back to two, or put it back, with the runner's id from the list above:

```sh
gh api -X DELETE repos/aacruzgon/muster/actions/runners/<id>/labels/heavy
gh api -X POST repos/aacruzgon/muster/actions/runners/<id>/labels -f 'labels[]=heavy'
```

## Build folders

Each runner keeps its target directory (`~/target[-N]`, `CARGO_TARGET_DIR` in its unit) between jobs, so crates that haven't changed stay built. Cargo never deletes what it built for an older toolchain or an older `Cargo.lock`, so every job that builds (`check` and `openapi` in `ci.yml`; `surrealdb-newest` and `mutants` in `nightly.yml`) first runs [`.github/scripts/target-dir.sh`](../../.github/scripts/target-dir.sh), after checkout and `rustup toolchain install`. It hashes `rustc -vV` and `Cargo.lock` into a 16-digit stamp and points cargo at `~/target[-N]/<stamp>` for the job's later steps (through `GITHUB_ENV`):

- **A folder per stamp, not a wipe on change.** One target directory serves every branch, so wiping it whenever the stamp changed would rebuild from scratch each time jobs alternate between `main` and a branch with another `Cargo.lock`, such as a Dependabot bump. Each stamp keeps its own folder instead.
- **The 3 most recently used are kept**, and the rest deleted: `main`'s current stamp, one other lock file in flight, and the outgoing stamp while a toolchain or lock change reaches every branch. A folder's `.stamp` file holds what was hashed; its modification time is the folder's last use. A cold `check` leaves about 10 to 13 GiB, so three fit under the hook's 40 GiB below, which stays the backstop.
- **Anything else at the top of `~/target[-N]`**, such as a build from before the stamps, is deleted on the first job.
- **`CACHEDIR.TAG`** goes into each folder and into `~/target[-N]` itself (cargo writes it only into a target directory it creates), so backup tools skip them and the hook recognises the directory.
- It only ever touches `~/target` or `~/target-N` in the runner's home (the hook's rule), and does nothing on a runner without `CARGO_TARGET_DIR` (GitHub-hosted). `CARGO_INCREMENTAL=0` stays: no incremental state grows inside the folders.

## Pruning the target directories

Each runner's target directory, with its [build folders](#build-folders), can still grow past what the three folders hold, through many feature sets or a week of mutation builds. The pre-job hook deletes it when it is over 40 GiB (`prune_target_above_gb` in [`job-started.sh`](job-started.sh)), before the job's first step, and that job then builds from scratch. A runner runs one job at a time, so nothing is using the directory then. The hook measures it with `du`: 0.1 s for 48 GiB in 26,146 files with the metadata cached, as it usually is after the runner's last job, 1.2 s without, and 3.5 to 6 s while builds were thrashing the disk. It gives up after 30 seconds. It renames the directory, which is instant, and deletes it in the background at the lowest CPU priority while the job starts (its idle I/O class does nothing on the PC's disk: [Disk priority](HOST-CI-BUDGET.md#disk-priority)): deleting 8.8 GiB took 7.6 s under load. cargo never sees a half-deleted directory, and if the runner's cleanup at the end of a short job stops the delete, the next job's hook deletes the rest. Every prune and every failure to prune is logged (`journalctl -t muster-ci`), and a failure never fails the job.

## No shared compiler cache

A shared sccache, so that a dependency one runner has built is not built again by the others, was measured on the PC on 2026-11-24 and left out. The test was sccache 0.20.1 (checksummed release), a local disk cache and CI's settings (`CARGO_INCREMENTAL=0`, line-tables-only, 4 build jobs), with cold builds of the workspace's tests (`cargo test --workspace --all-features --no-run`) from two checkouts in different directories:

| Cold build | Time | Cache hits |
| --- | --- | --- |
| No sccache | 393 s | |
| sccache, empty cache (first checkout) | 442 s | 0 |
| Second checkout, its own cargo home, `SCCACHE_BASEDIRS` | 522 s | 81% (Rust 64%) |
| Second checkout, the first one's cargo home, `SCCACHE_BASEDIRS` | 352 s | 97% (Rust 94%) |

The PC's disk load varied between the runs (I/O pressure 20 to 70%), so the times are rough. sccache's keys include absolute paths unless `SCCACHE_BASEDIRS` strips them, as its documentation says, so every run above but the first set it. With it, but with a cargo home per runner as now, the crates that miss are the expensive ones: `surrealdb_core` and the crates built on it. With one shared cargo home, the surrealdb family still misses, and the gain is about 10% of a cold build. sccache never caches what dominates `check` anyway: links, proc macros, and clippy's check-only builds, which emit no object code. A runner's kept target directory already spares it the dependencies between jobs, so sccache would help only a runner's first build after a prune or a reset.

It would also add risks. sccache's documentation says that its local disk cache supports one server at a time, and each runner's namespace would run its own. Its source shows what goes wrong: a server reads the cache's index once when it starts, so it doesn't see what the other servers add. When it starts, it deletes their half-written entries, and it evicts entries by its own count alone. Making the cache safe would take one server shared over a Unix socket, which is a new service that every runner depends on.

## Switching to GitHub-hosted runners

Set the repository variable `CI_RUNS_ON` to `"ubuntu-24.04"`, with the quotes (Settings > Secrets and variables > Actions > Variables), and every job runs there; delete it to come back. Do this if the PC will be off for a while: until then, jobs wait for a runner for up to 24 hours and then fail. It needs the account's Actions billing to work again.

## Operating them

```sh
journalctl -u 'actions.runner.aacruzgon-muster.*' -f     # runner logs
journalctl -t muster-ci                                   # jobs accepted and refused
systemctl status ci-muster.slice                          # all runners and their memory
systemctl status ci.slice                                 # every project's CI, against the host's budget
journalctl -t muster-ci -g PRUNE                          # target directories the hook deleted
sudo nft list table inet muster_ci                        # egress rule and its counter
du -sh ~muster-ci/target*                                 # build output, kept between jobs
```

The target directories grow as branches come and go, until the hook [prunes](#pruning-the-target-directories) one. To reset what jobs can leave behind (and so what a job could have tampered with), stop the four services, delete `~muster-ci/target*`, `.cargo*`, `.rustup*` and `actions-runner*/_work`, and run `setup-runner.sh --instance N` for each.

To remove them: stop and disable the four runner services and `muster-ci-egress.service`, delete their unit files and drop-in folders, `ci-muster.slice` (not `ci.slice`, which the other projects share) and `/usr/local/libexec/muster-ci`, remove the runners in the repository's settings (Actions > Runners), and delete the user with `userdel -r muster-ci`.

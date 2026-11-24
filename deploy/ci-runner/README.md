# CI runners

Muster's CI ([`ci.yml`](../../.github/workflows/ci.yml)) runs on three self-hosted runners on the Debian PC, the machine that also runs `musterd` and SurrealDB. GitHub-hosted runners stopped starting this account's private-repository jobs on 13 November 2026 (the included Actions minutes ran out), and self-hosted runners use no minutes. The setup is the CI runner setup of `cs4471-dynamism` (`deploy/ci-runner/`, 23 November 2026) with Muster's names and caps; the reasoning behind each part is in that repository's README and in the comments of [`setup-runner.sh`](setup-runner.sh).

| | |
|---|---|
| Runner names | `debian-muster-ci`, `debian-muster-ci-2`, `debian-muster-ci-3` |
| Labels | `self-hosted`, `Linux`, `X64`, `muster-ci` |
| User | `muster-ci`, its own group only: no sudo, no Docker, not the `muster` user that owns the live database |
| Services | `actions.runner.aacruzgon-muster.debian-muster-ci[-N].service`, all in `system-musterci.slice` |
| Egress rule | `muster-ci-egress.service`, nftables table `inet muster_ci` |
| Per runner | its own folder (`~/actions-runner[-N]`), cargo and rustup homes (`~/.cargo[-N]`, `~/.rustup[-N]`) and target directory (`~/target[-N]`) |
| Jobs at a time | Three, one per runner: a CI run's three jobs (`check`, `deny`, `links`) run at once |

## What a job can't reach

A job runs code from any branch or pull request, so it is contained rather than trusted:

- **The live database.** Each runner, and so each job, has a network namespace of its own: `127.0.0.1` in a job is the job's own loopback, so a test can start its own SurrealDB or `musterd` there, but the live SurrealDB on the PC's loopback (port 8000) is unreachable. The egress rule blocks the PC's own addresses, the home network, the tailnet (so `musterd` on 7070 too) and all IPv6. SurrealDB's data (`/var/lib/muster`) and the database's root password (`/etc/muster`) are inaccessible ([operations](../../docs/operations.md#services-on-the-pc), [security](../../docs/security.md)). `musterd`'s state, configuration, tokens and admin socket are in `acruzgon`'s home and `/run/user`, hidden with the other homes.
- **Other projects' runners and the user's files.** `/home` shows only `muster-ci`'s home; other users' processes are invisible; the Docker sockets are unusable.
- **The user's work.** All three runners together are capped at 16 GB of memory with no swap, each at 12 GB, with CPU and I/O weight 20 (the default is 100), so CI uses idle capacity and yields to everything else. The CPU (8 cores, 16 threads) is shared with `cs4471-dynamism`'s three runners: when both projects run CI at once, each job takes longer.

`setup-runner.sh` checks each of these from inside the sandbox, with the unit's own settings, before it starts a runner, and fails if any of them doesn't hold. `/var/lib/muster` and `/etc/muster` don't exist until Muster is installed on the PC ([risks](../../docs/risks.md), item 2), and a runner started before they existed doesn't hide them: **run `setup-runner.sh` again for each instance after creating them**. It then checks them too, and restarts each runner onto them.

What a job can change is its runner's own state, which outlives the job: the runner's folder (including the `.env` that sets the hook), the cargo and rustup homes and the target directories, all three runners' alike, since they run as one user. A job can therefore change what later jobs run, on any branch, `main` included: CI's results are only as trustworthy as every branch it runs. The audit of a pull request is what checks that its CI ran what `main`'s `ci.yml` would have; [Reset](#operating-them) the runners if one may have been tampered with.

The pre-job hook ([`job-started.sh`](job-started.sh)) logs every job and refuses workflows other than `ci.yml` and events other than `pull_request`, `push`, `schedule` and `workflow_dispatch`; it is a tripwire, not the boundary, since a job can turn it off for later jobs.

## Setting them up

`sudo` on the PC asks for a password, so this is run by you, from the Mac, with `gh` signed in as the repository's admin. Each instance needs its own registration token (valid for an hour, used once):

```sh
ssh acruzdebian 'mkdir -m 700 -p ~/muster-ci-setup'
scp ~/Github/muster/deploy/ci-runner/*.sh acruzdebian:muster-ci-setup/
for i in 1 2 3; do
  gh api -X POST repos/aacruzgon/muster/actions/runners/registration-token --jq .token \
    | ssh acruzdebian "umask 077; cat > ~/muster-ci-setup/token-$i"
done
ssh -t acruzdebian 'cd ~/muster-ci-setup && for i in 1 2 3; do sudo bash setup-runner.sh --instance $i token-$i || break; done'
```

`sudo` asks once. The script deletes each token file as it reads it. It can be run again at any time, per instance, without a token while the runner stays registered: it reinstalls the hook, the wrapper, the egress rule, the slice and the unit, repeats every check, and restarts a runner only when its unit or `ci-netns.sh` changed, after its current job. Run it again after editing a file here, after a firewall change, after the PC's network changes, and after creating Muster's paths on the PC.

## Switching to GitHub-hosted runners

Set the repository variable `CI_RUNS_ON` to `"ubuntu-24.04"`, with the quotes (Settings > Secrets and variables > Actions > Variables), and every job runs there; delete it to come back. Do this if the PC will be off for a while: until then, jobs wait for a runner for up to 24 hours and then fail. It needs the account's Actions billing to work again.

## Operating them

```sh
journalctl -u 'actions.runner.aacruzgon-muster.*' -f     # runner logs
journalctl -t muster-ci                                   # jobs accepted and refused
systemctl status system-musterci.slice                    # all runners and their memory
sudo nft list table inet muster_ci                        # egress rule and its counter
du -sh ~muster-ci/target*                                 # build output, kept between jobs
```

The target directories grow as branches come and go. To reset what jobs can leave behind (and so what a job could have tampered with), stop the three services, delete `~muster-ci/target*`, `.cargo*`, `.rustup*` and `actions-runner*/_work`, and run `setup-runner.sh --instance N` for each.

To remove them: stop and disable the three runner services and `muster-ci-egress.service`, delete their unit files, `system-musterci.slice` and `/usr/local/libexec/muster-ci`, remove the runners in the repository's settings (Actions > Runners), and delete the user with `userdel -r muster-ci`.

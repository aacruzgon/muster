# Nightly macOS run (Tart)

Every night at 02:00 the Mac builds and tests `main` on macOS, in a throwaway VM, and reports the result on GitHub. Nothing else in CI runs on macOS: GitHub-hosted runners don't start this account's jobs, and the Mac has no runner ([Pull requests and CI](../../docs/development/pull-requests.md#ci)). The run is not part of any pull request, and its result blocks no merge.

[Tart](https://tart.run) runs macOS VMs on Apple Silicon through Apple's Virtualization framework. Its repository is [openai/tart](https://github.com/openai/tart) (formerly `cirruslabs/tart`), under the Functional Source License 1.1 (FSL-1.1-ALv2), which allows this internal use. This setup was written against Tart 2.42.0.

| | |
|---|---|
| When | 02:00 local time, from a LaunchAgent (`local.muster.nightly-macos`). If the Mac is asleep at 02:00, it runs on wake. If the Mac is off or nobody is logged in, that night is skipped |
| What | `main`'s head: `cargo fmt --all --check`, clippy with `-D warnings`, and `cargo test --workspace --all-features`, all `--locked`, the server tests included (SurrealDB 4.0.1 is in the image) |
| Where | A clone of the base VM `muster-macos-base`: 4 cores, 6 GB of memory, one at a time. It is deleted after each run |
| Images | On the P7: `TART_HOME=/Volumes/P7/tart` (about 25 GB downloaded, 50 GB disk; a clone costs almost nothing until it writes, since APFS copies on write). Run state, mirror and logs: `/Volumes/P7/muster-macos-nightly` |
| Result | The commit status `nightly/macos` on `main`'s head: `pending` while it runs, then `success` or `failure`. On a failure, an issue titled "Nightly: macOS tests fail on main" is opened, or commented on if one is open, with the log's last 150 lines; the next pass closes it |
| Time | Up to 180 minutes inside the VM (`MUSTER_NIGHTLY_MAX_MINUTES`), then the VM is stopped and the run fails. A cold build on 4 cores is most of it |

## What enters the VM

Only `main`'s tracked files. The host fetches `main` into a bare mirror of its own (`muster.git` in the run state), with `gh` as the credential helper, and writes the head commit's files with `git archive`: no `.git`, no credentials, nothing from the user's checkouts. The export is made read-only on the host and shared into the VM read-only (`tart run --dir=src:<export>:ro`), and the VM copies it to its own disk before it builds, so nothing the build writes reaches the host.

`tart exec` passes no environment to the VM, and the VM never runs `gh`: the commit status and the issue are written by the host after the VM is gone. The base image's user is `admin`, password `admin` (the cirruslabs images' default), with no token or key of the user's. The VM has internet access through Tart's default NAT network, for crates and toolchains that changed since the image was built; it can also reach the home network, like any program on the Mac. `tart run --net-softnet` would confine it to the internet, but needs Softnet set up with sudo once; it isn't used.

## One-time setup

Run these on the Mac, from a checkout of `main`, after this directory is on `main`. You install everything yourself; nothing here installs software.

1. **Tart**, from OpenAI's Homebrew tap (the formula pulls in `softnet`, which this setup doesn't use):

   ```sh
   brew install openai/tools/tart
   tart --version
   ```

2. **Where the images go.** The P7 must be mounted at 02:00 for a run to start.

   ```sh
   mkdir -p /Volumes/P7/tart /Volumes/P7/muster-macos-nightly
   ```

3. **The scripts**, copied out of the checkout, so the nightly runs what you installed rather than whatever branch the checkout is on:

   ```sh
   install -d ~/.local/libexec/muster-macos-nightly
   install -m 0755 deploy/macos-nightly/*.sh ~/.local/libexec/muster-macos-nightly/
   ```

4. **The base image**: pulls `ghcr.io/cirruslabs/macos-golden-gate-base:latest`, macOS 27 like the Mac itself, with Homebrew and the Tart Guest Agent that `tart exec` needs. The image is cirruslabs' shared `base.pkr.hcl` template ([macos-image-templates](https://github.com/cirruslabs/macos-image-templates)) on their macOS 27.2 vanilla image. Nothing in it installs the Command Line Tools explicitly: Homebrew's installer does, and it only warns if that fails, so `provision-base.sh` checks for `clang` first and stops with a clear error if they are missing. Then it installs rustup 1.29.3, the toolchain `rust-toolchain.toml` pins, SurrealDB 4.0.1 and the crates of `main`'s `Cargo.lock`, each download checked against a SHA-256 in [`provision-base.sh`](provision-base.sh). It takes a while the first time:

   ```sh
   TART_HOME=/Volumes/P7/tart MUSTER_NIGHTLY_DIR=/Volumes/P7/muster-macos-nightly \
     ~/.local/libexec/muster-macos-nightly/build-base.sh
   TART_HOME=/Volumes/P7/tart tart list   # muster-macos-base
   ```

5. **A first run by hand**, without reporting, to see it work:

   ```sh
   TART_HOME=/Volumes/P7/tart MUSTER_NIGHTLY_DIR=/Volumes/P7/muster-macos-nightly \
     ~/.local/libexec/muster-macos-nightly/nightly-macos.sh --no-report
   ```

6. **The launcher**, the program the LaunchAgent starts ([why](#the-disk-permission)), built by the Command Line Tools' `clang` and signed with your keychain's signing certificate if it has one, else ad hoc. macOS may ask for your login password to let `codesign` use the certificate's key:

   ```sh
   deploy/macos-nightly/build-launcher.sh
   ```

7. **The LaunchAgent**, with your home in its paths:

   ```sh
   sed "s|__HOME__|$HOME|g" deploy/macos-nightly/local.muster.nightly-macos.plist \
     > ~/Library/LaunchAgents/local.muster.nightly-macos.plist
   plutil -lint ~/Library/LaunchAgents/local.muster.nightly-macos.plist
   launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/local.muster.nightly-macos.plist
   launchctl print "gui/$(id -u)/local.muster.nightly-macos" | grep -E 'state|next'
   ```

8. **Allow it on the disk**, sitting at the Mac, since only a run started by launchd asks. This is a whole run, reported on GitHub:

   ```sh
   launchctl kickstart "gui/$(id -u)/local.muster.nightly-macos"
   ```

   macOS asks whether "Muster Nightly" may access files on a removable volume: click **Allow**. The switch is then in **System Settings → Privacy & Security → Files & Folders → Muster Nightly → Removable Volumes**. `tail ~/Library/Logs/muster-macos-nightly.log` should show `fetching main` and no `Operation not permitted`.

`gh` must be signed in as the repository's owner (`gh auth status`): the run uses it to fetch `main` and to set the status and the issue.

## The disk permission

macOS's privacy control (TCC) guards external disks. A command in a terminal uses the terminal's permission; a launchd job has to have its own, and TCC never asks about a system program such as `/bin/bash`: it refuses at once, and the run stops with `Operation not permitted` or `can't write to ...`. The one switch that would let `/bin/bash` through is Full Disk Access, which would give every script on the Mac all your files. So the LaunchAgent starts [`launcher.c`](launcher.c), a program of its own that runs `nightly-macos.sh` as its child and can be allowed on removable volumes alone. It runs only that script; whoever can edit the installed scripts can use the permission, as they could use any granted to the job.

To see what was refused (it changes nothing):

```sh
/usr/bin/log show --last 1d --info --style compact --predicate 'subsystem == "com.apple.TCC" AND (eventMessage CONTAINS "muster" OR eventMessage CONTAINS "RemovableVolumes")'
```

If you clicked **Don't Allow**, turn the switch on in Files & Folders, or forget the answer and be asked again: `tccutil reset SystemPolicyRemovableVolumes local.muster.nightly-macos-launcher`.

## Running it by hand

```sh
launchctl kickstart "gui/$(id -u)/local.muster.nightly-macos"   # as at 02:00, reporting included
tail -f ~/Library/Logs/muster-macos-nightly.log                   # launchd's log of the run
ls /Volumes/P7/muster-macos-nightly/logs/                         # one log per run, kept 30 days
```

Or run `nightly-macos.sh` directly as in step 5; without `--no-report` it reports as the nightly does. A run holds a lock (`/Volumes/P7/muster-macos-nightly/lock`), so a second one refuses to start while one runs, and `build-base.sh` takes the same lock.

## Keeping it current

- **After editing a script here**, repeat step 3 once the change is on `main`; after editing `launcher.c` or `launcher-Info.plist`, step 6 (signed ad hoc, then step 8 too).
- **A new toolchain or SurrealDB pin**, or a newer macOS image: run `build-base.sh` again (step 4), optionally with another image as its argument, such as `ghcr.io/cirruslabs/macos-tahoe-base:latest` for macOS 26. Until then, each night's run downloads the new toolchain and any changed crates. A new SurrealDB pin changes `SURREAL_VERSION` and `SURREAL_SHA256` in `provision-base.sh` with `ci.yml`'s.
- **To stop it**: `launchctl bootout "gui/$(id -u)/local.muster.nightly-macos"`. To remove it all, also delete the plist, `~/.local/libexec/muster-macos-nightly` (then `tccutil reset SystemPolicyRemovableVolumes local.muster.nightly-macos-launcher`), the VMs (`tart delete muster-macos-base`) and `/Volumes/P7/muster-macos-nightly`.

# The Mac, the PC, scratch servers and deploys

This deployment has two machines, joined by Tailscale ([Topology](../../../../docs/topology.md)).
Paths below are this deployment's.

## The Mac

An Apple-silicon MacBook with 18 GiB of memory.

- **Who runs here:** the orchestrator and most workers, each a `rex-agent` worker in its own
  worktree.
- **Checkouts:** the main checkout `~/Github/muster` (it owns the shared `.git`; the
  orchestrator merges and deploys from it); worker worktrees in
  `/Volumes/P7/worktrees/muster/<name>` on branch `agent/<name>`; each worker's share folder,
  for logs, data and bundles, `/Volumes/P7/worktrees/.agent-share/<name>/`.
- **Builds** under `/Volumes/P7` go through a compiler cache, kache. The test builds of
  `muster-store` and `musterd` make a `target/` of about 15 GB; it grows with every change of
  toolchain, dependencies or profile, since cargo never removes what it superseded. So a new
  worktree isn't seeded with a sibling's `target/` ([`.config/wt.toml`](../../../../.config/wt.toml)),
  and the orchestrator deletes a finished worktree's `target/` once its branch is merged, never a
  running worker's.
- **`du` overstates** what a `target/` takes: kache restores files as APFS clones, and `du` counts
  a clone in full in every worktree that has it. `df` says what is free.
- **The toolchain** is the one `rust-toolchain.toml` pins only through rustup's `cargo`
  (`~/.cargo/bin`). Homebrew's comes first on `PATH` when its `rust` formula is installed.
- **Limits:** at most two heavy builds at once, through `mac-cargo-lock`
  ([checks](pull-requests.md#checks)).
- **The CLI** talks to the PC's `musterd` (`~/.config/muster/config.toml`, machine `mac`).
- **Also:** the fallback host for `musterd` if the PC is lost ([Fallback on the Mac](../../../../docs/operations.md#fallback-on-the-mac)),
  and the P7 SSD that receives copies of the backups ([Runbook](../../../../docs/runbook.md)).

## The PC

A Debian 13 machine, x86_64 with 16 threads, always on. `MUSTER_DEPLOY_HOST` holds its SSH name, which the docs write as
`me@host-a`.

- **The live services** ([Operations](../../../../docs/operations.md#services-on-the-pc)):
  `muster-surreal.service` (a system unit, SurrealDB on `127.0.0.1:8000`), `musterd.service`
  (a user unit, on port 7070 of the PC's tailnet address), the hourly backup timer. **Never touch them** or
  their data, config or passwords.
- **No CI:** Muster's checks run on GitHub-hosted runners. The repository is public, so never
  register a runner here for it ([why](../../../../docs/development/pull-requests.md#ci)).
- **Checkout:** `~/Github/muster`. Workers may run here too (`rex-agent --host debian spawn`).
- **Builds:** `CARGO_BUILD_JOBS=8`, one workspace build at a time
  (`pgrep -af 'cargo (test|build|clippy)'` first); other projects' CI shares the machine.

## Scratch servers

Tests start their own servers ([Testing](../../../../docs/testing.md#fault-injection)). For anything
by hand (a measurement, trying a migration, a CLI against a real server), start a scratch
SurrealDB and `musterd` on the PC:

- **Each in a transient user unit**, so it has its own cgroup and you can stop exactly it:
  `systemd-run --user --unit=<your-name>-surreal --collect ...`, later
  `systemctl --user stop <your-name>-surreal`. Stop only units and pids you started.
- **Ports:** never 7070 or 8000. Pick ports below 32768 that no row of the
  [ports table](../../../../docs/testing.md#ports) gives to anything on the
  host's network, outside Muster's test block (23000 to 24499, which tests take at random), and
  free now (`ss -ltn`). A `musterd` that the Mac must reach binds the PC's tailnet address on
  such a port; otherwise bind `127.0.0.1`.
- **Data and config in a temporary directory**, with SurrealDB's flags and memory settings as
  in [Muster without Rex](../../../../docs/without-rex.md#a-quick-start-on-one-machine), its own
  passwords and machine token, and SurrealDB 4.0.1 (`~/.local/opt/surreal-4.0.1/surreal` on the PC).
- **A `HOME` and an `XDG_RUNTIME_DIR` of its own** (mode 700, in that directory) for `musterd`
  and every `musterd admin` command, and `admin migrate` in a unit that can't see
  `/run/user/<uid>`, where the live socket is. Never work around that refusal
  ([A scratch server by hand](../../../../docs/testing.md#a-scratch-server-by-hand), with the
  commands).
- **Build `musterd` for it:** after `cargo test`, `target/debug/musterd` is the `test-env` build,
  which refuses to run outside a test's sandbox. Run `cargo build -p musterd` before starting a
  scratch server from `target/debug`.
- **Point a CLI at it** with its own config directory: `XDG_CONFIG_HOME=<dir> muster status`,
  with `<dir>/muster/config.toml` and the token beside it. `rex-agent` takes another `muster`
  through `REX_AGENT_MUSTER`. `rex-agent`'s guard refuses a worker's `muster ... --force` there
  too, since it can't tell which server a command reaches: test `--force` in a Rust test.
- [The N4 spike](../../../../docs/spikes/n4-memory-and-links.md) ran this way.

## Deploys

Every deploy needs the user's approval for that deploy. From the Mac's main checkout, on an
up-to-date `main` with a clean tree:

```sh
export MUSTER_DEPLOY_HOST=me@host-a   # the PC's real SSH name; or pass --host
cargo xtask deploy --dry-run   # prints the steps, runs none
cargo xtask deploy
```

It takes the Mac's `musterd` from `main`'s macOS CI run for `HEAD`, which must be done and green, so
deploy about 40 minutes after the merge, or with `--server-only` before that ([The Mac's
`musterd`](../../../../docs/operations.md#the-macs-musterd)). Never build `musterd` on the Mac instead.
It builds the Mac's `muster` there and, over SSH, both on the PC; on the PC it stops `musterd`, installs
the binaries in `~/.local/bin`, runs `musterd admin migrate`, starts `musterd` and waits for
`/readyz`, then restarts the CI reporter if it runs there; the Mac's binaries are replaced last ([Install and update](../../../../docs/operations.md#install-and-update)).
Agents see exit 6 while `musterd` is down; leases outlast it. A failed migration leaves
`musterd` stopped; a drifted schema exits 78 and the deploy shows the journal.

`cargo xtask deploy` never changes a unit. **A change to a systemd unit** (or another step of
`install-pc.sh`) needs, once merged, on the PC from an up-to-date checkout:

```sh
sudo bash deploy/install-pc.sh --dry-run
sudo bash deploy/install-pc.sh
```

The user types these: give them the commands, never run `sudo` yourself. The CI reporter's unit is
installed and changed with `bash deploy/install-pc.sh --reporter`, without `sudo`, and that is the
user's step too ([Operations](../../../../docs/operations.md#the-ci-reporter)).

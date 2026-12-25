# Rex compatibility check

Checks a Rex build against what `rex-agent` relies on, before a machine's Rex is upgraded ([#1000](https://github.com/aacruzgon/muster/issues/1000)). Run it again for each build you are about to install, and when `rex-agent` changes how it uses Rex.

```sh
python3 -I -B tools/rex-agent/compat/rex_compat.py fetch preview /tmp/rex-new    # or snapshot, stable, 1.1.0~preview.4
python3 -I -B tools/rex-agent/compat/rex_compat.py run --rex /tmp/rex-new/usr/bin/rex --from "$(command -v rex)"
```

`fetch` (Debian and Ubuntu) downloads the package, checks it against Rex's signed apt index and unpacks it without installing it. `run` takes under a minute and prints `PASS` or `FAIL` for each check; `--only CHECK` runs one, `--rex-agent PATH` checks another copy of `rex-agent`, `--json FILE` saves the results, and `--keep` keeps the scratch folders.

**It can't reach your own Rex.** Each check has its own server in a new folder under `$TMPDIR`, with its own `HOME` and `XDG_RUNTIME_DIR` and nothing inherited from your environment. The run stops before the first check unless the server's socket and a pane's `HOME` are both in that folder. `rex-agent` is the real one; the `claude`, `agy` and `muster` it runs are stubs, so no agent, account or Muster server is used. Interrupting the run (Ctrl+C, SIGTERM or a closed terminal) still stops its servers and removes its folders, usually within 5 seconds and at most in about 20. An `agy` worker's hooks folder is the one thing made outside, under `/var/tmp`, where `rex-agent` puts it; closing the worker, or the end of the run, removes it.

## What it checks

| Check | What it does |
| --- | --- |
| `config` | Loads `agents.lua`, `muster.lua` and the resume rule, and has `agents_list` find a worker's pane |
| `cli` | Runs the `rex` commands `rex-agent` runs, and checks the fields, events and exit statuses it reads, such as exit 3 for a pane that is gone |
| `children` | Lets `init.lua` commands time out, exit or outlive their action, and looks at what happens to the programs they started |
| `status-timeout` | Has a palette action run `rex-agent status` with `muster.lua`'s 8 s limit, so that it starts the worker's lease keeper and is then cut off |
| `rex-server` | Runs `rex` and `rex-agent status` with good and unreadable `REX_SERVER` values |
| `skill-agy` | Runs `rex skill setup --agent agy` beside an `agy` worker's own hooks, runs the hook it adds, and removes it again |
| `resume-record` | Starts 8 workers and asks Rex whether it trusts each one's resume record |
| `restart` | Restarts the server under a worker: stopped, killed, started again by `rex-agent status`, and with no resume rule |
| `upgrade` | With `--from`: the new CLI on the old server, then the old server's sessions under the new one, and back |

## Results, 2026-12-25

On the Debian PC, with `rex-agent` as of `ddcf2ed6`:

| Check | 1.0.2-snapshot.2940 (installed, API revision 31) | 1.1.0-preview.4 (revision 69) | 1.1.0-snapshot.3842 (revision 74) |
| --- | --- | --- | --- |
| `config`, `cli`, `children`, `status-timeout`, `rex-server` | pass | pass | pass |
| `skill-agy` | pass (this build doesn't know `agy`) | pass | pass |
| `resume-record` | **fail**: 2 of 8 trusted | **fail**: 1 of 8 | **fail**: 1 of 8 |
| `restart` | **fail** | **fail** | **fail** |
| `upgrade` from the installed build | | **fail** | **fail** |

**Nothing found is new in 1.1.0.** The failures are two faults in `rex-agent` that the installed Rex shows too, [below](#two-faults-in-rex-agent). With their fix ([#1014](https://github.com/aacruzgon/muster/pull/1014)), every check passes on all three builds.

The four questions of #1000:

1. **`init.lua` commands' children.** On 1.1.0, when a command times out, or its action ends while it still runs, the programs in its process group are stopped too; on 1.0.2 they ran on. A program in its own session runs on either way, and so does anything started with `detach = true`. `rex-agent` starts its lease keeper and other helpers in their own session, so the keeper that a timed-out `rex-agent status` started lives. This is what was observed; the docs promise it only for `detach`, so run the check again on later builds.
2. **`REX_SERVER`.** 1.0.2 ignores a value it can't read and uses the default server. 1.1.0 fails with exit 1, or exit 4 for an unknown scheme. Neither is exit 3, the one `rex-agent` reads as "the pane is gone", so no live worker is taken for dead. Nothing in this repository sets `REX_SERVER`.
3. **`rex skill setup` for Antigravity.** It adds one `SessionStart` hook named `rex` to `~/.gemini/config/hooks.json` and keeps what else is there. A worker's hooks are in another file, under the name `rex-agent`, and neither touches the other's. The hook tells the agent it runs in Rex and how to use `rex`. Don't pass `--session-naming`: it tells agents to rename the session, which belongs to the orchestrator. **Not checked: whether `agy` runs both files' `SessionStart` hooks.** [Its docs](https://antigravity.google/docs/hooks) don't say, and `agy` fires no hook before it is signed in. A worker gets its instructions from `rex-agent`'s `SessionStart` hook, so before you run this setup on a machine with `agy` workers, try it with a signed-in `agy` and look at `/hooks`.
4. **Workers across a real restart.** Rex brings back a worker whose resume record it trusts, with its conversation, claim and lease keeper, after a stop, a crash, an upgrade and a rollback. Most workers' records aren't trusted, which is the first fault below. `rex-agent revive NAME` brought the worker back every time.

A new CLI also works on a server that still runs the old version, as on the PC after a package upgrade and before its sessions end.

### Two faults in `rex-agent`

Both are [#1008](https://github.com/aacruzgon/muster/issues/1008), fixed by [#1014](https://github.com/aacruzgon/muster/pull/1014).

- **Rex usually doesn't trust a worker's resume record.** `exec_worker` reports the record and at once becomes `env`, then `claude`. Rex checks a moment later that the reporting process is the program the record names, finds another one, and refuses the record for good (`program_differs` or `launch_unreadable`). After a restart such a worker is a plain shell. How many are refused varies from run to run, so `upgrade` can pass by luck. Waiting until Rex has answered, before the `exec`, made 8 of 8 trusted. To see a live worker's: `rex block call -b "$REX_BLOCK" program_resume_records`, in its pane.
- **That plain shell passes for the worker.** Rex keeps a pane's ID across a restart, and `rex-agent` expects a new one. So `rex-agent status` still says `working`, the lease keeper goes on renewing a claim that nobody works on, and `rex-agent revive` leaves the old tab open beside the new one.

### Not covered

macOS and Rex for Mac; a real Claude Code, Codex or Antigravity session; a restart with a client connected; and the shared server of a machine with several accounts, whose package upgrade restarts it.

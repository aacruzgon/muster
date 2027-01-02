# Quick start on macOS

From nothing to a first task claimed and closed by an agent, on one Mac with Apple silicon: your own Muster server, for you alone, with no sudo, no Tailscale and no Rex. [`deploy/install-local-mac.sh`](../deploy/install-local-mac.sh) does the install; this page is the rest. The [known limits](known-limits.md) say what to expect.

What you get: SurrealDB 4.0.1 and `musterd` running as LaunchAgents of your user, started at login; `musterd` in `local` mode, reachable only from this Mac at `127.0.0.1:7070` and only with this Mac's token ([Security](security.md#peer-check-modes)); an hourly backup; the `muster` CLI and the `muster-ui` view; and the `muster` skill for Claude Code. Linux, or a server shared between machines, is [Muster without Rex](without-rex.md) and [Topology](topology.md#peer-check-modes).

## 1. What you need

- **macOS on Apple silicon** (the pinned SurrealDB build is `darwin-arm64`), about 3 GB of disk for the build and a little for the data. To run the server, keep 10 GB free. Every Apple silicon Mac has at least 8 GB of memory; what the server uses was measured on Linux only ([what a server needs](operations.md#what-a-server-needs-at-todays-size), an estimate made on 2026-12-31).
- **The Command Line Tools**, for `git` and the linker: `xcode-select --install` if `git --version` asks for them.
- **Rust**, from [rustup](https://rustup.rs): `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh`, then open a new terminal. The repository's `rust-toolchain.toml` picks the version, and rustup fetches it on the first build.
- Optional: [Claude Code](https://code.claude.com), [Codex](https://github.com/openai/codex) or any other agent, and a terminal with the kitty graphics protocol (Rex, kitty, Ghostty, WezTerm) for the live UI.

Nothing in the install needs Homebrew, `age` or `zstd`.

## 2. Build and install

```sh
git clone https://github.com/aacruzgon/muster.git ~/src/muster
cd ~/src/muster
bash deploy/install-local-mac.sh --dry-run
```

The dry run prints every change and makes none. When you have read it, install:

```sh
bash deploy/install-local-mac.sh
```

The first build compiles SurrealDB's client and takes a while (minutes, more on a small Mac); later builds are incremental. The script then, each step skipped when it is already done:

1. builds `muster`, `musterd` and `muster-ui` (`cargo build --release --locked -p muster -p musterd -p muster-ui`) and installs them in `~/.local/bin`;
2. downloads SurrealDB 4.0.1, checks it against its pinned SHA-256, and installs it as `~/.local/opt/muster/surreal-4.0.1`, beside three small helpers in `~/.local/libexec/muster`;
3. writes random passwords for SurrealDB's root user and Muster's three database users, `musterd.toml` and `backup.env`, in `~/.config/muster` (mode 700, each file mode 600);
4. installs three LaunchAgents in `~/Library/LaunchAgents`: `dev.muster.surreal`, `dev.muster.musterd` and `dev.muster.backup`;
5. starts SurrealDB, defines the database and its users (`musterd admin define-users`), applies the schema (`musterd admin migrate`) and starts `musterd`;
6. issues this Mac's machine token (`~/.config/muster/token`, mode 600) and writes the CLI's `~/.config/muster/config.toml`, naming the machine `mac` (`--machine NAME` picks another);
7. starts the hourly backup, which runs once at once;
8. links the `muster` skill into `~/.claude/skills/muster`, if you have Claude Code's `~/.claude`;
9. runs `muster status` and `muster doctor`.

If `~/.local/bin` isn't on your `PATH`, it says so: add `export PATH="$HOME/.local/bin:$PATH"` to `~/.zshrc` and open a new terminal.

The script refuses to touch a `~/.config/muster` it didn't write, so it can't take over a Mac that is already a client of another Muster server: move that directory aside first, or install a second instance in a scratch home ([Running a second instance](#running-a-second-instance)).

## 3. Check it

```sh
muster status
muster doctor
```

`muster status` starts with a line like `musterd 0.2.0 is up (API v1, schema 19, SurrealDB 4.0.1)`, and `muster doctor` prints a line per check. Every check should be `ok` but one warning: `health_watch`, since nobody has asked to hear about health yet. `muster watch --notice health` subscribes you ([Notices](notices.md#health-notices)); the warning goes away and the notices wait in your inbox (`muster inbox`).

## 4. A project and a task

A project is a key, which is also its tasks' prefix, and a name:

```sh
muster project add demo --name Demo
muster create "Write hello.txt" --project demo --body "Create hello.txt in the current directory, saying hello."
muster ready --project demo
```

`muster ready` lists `demo-1`, at priority 2, the default.

`muster create --help` lists the rest: `--priority 0..4`, `--kind`, `--label`, a brief from standard input with `--body -`. Inside a repository, `muster project` can map it to a project, so `--project` can be left out there ([CLI and API](cli-and-api.md#commands)).

## 5. An agent claims it and closes it

`muster run` claims a task, runs one command with the claim, renews the lease while it runs, and records how it ended ([`muster run`](without-rex.md#muster-run)). The command gets `MUSTER_AGENT`, `MUSTER_TASK` and `MUSTER_TOKEN`, so its own `muster` calls act as the task's holder, and `MUSTER_REPORT`, a file whose text becomes the report.

First without an agent, to see the loop:

```sh
muster run --next --project demo --agent script-1 --close-on-success -- \
  sh -c 'echo "hello from $MUSTER_AGENT" > hello.txt && echo "Wrote hello.txt." > "$MUSTER_REPORT"'
muster show demo-1
```

`muster show` says that the task is closed as `done`, with the report.

Then with Claude Code. With `--next` the task isn't known until it is claimed, so build the prompt from `$MUSTER_TASK` with `muster show --brief` (the same brief `rex-agent spawn --task` gives its workers: title, body, acceptance criteria, last notes, and how to close or block it):

```sh
muster create "Write goodbye.txt" --project demo --body "Create goodbye.txt saying goodbye."
muster run --next --project demo --agent claude-1 -- \
  sh -c 'claude "$(muster show --brief "$MUSTER_TASK")"'
```

Claude works in the terminal as usual, and asks before it writes a file or runs `muster`. For a run with nobody at the terminal, use `claude -p` with a `--permission-mode` or `--allowedTools` that lets it do both: with `-p` alone, Claude Code refuses every action that would need your approval and that your settings don't already allow, so it can neither do the task nor close it. When Claude closes the task itself, `muster run` sees that and exits with Claude's status. If it exits before closing, the task is released and goes back to ready, with a note saying how it ended if it failed; add `--close-on-success` to close it whenever Claude exits 0. If `muster run` itself dies, the task returns to ready when its 15-minute lease runs out.

**Codex** usually runs sandboxed with no network, so it can't call `muster` itself; let `muster run` act for it and take Codex's last message as the report ([Codex without Rex](without-rex.md#codex-without-rex)):

```sh
muster run --next --project demo --agent codex-1 -- \
  sh -c 'codex exec --output-last-message "$MUSTER_REPORT" "$(muster show "$MUSTER_TASK")"'
```

Without `--close-on-success` the task is released with that report as a note, for you to read and close (`muster close demo-3 --force --report -`). **Any other agent** (agy, a script) works the same way: anything that can run `muster`, or be wrapped by `muster run`.

To keep a claim alive without `muster run`, for a Claude Code session you started yourself, see [Claude Code hooks](without-rex.md#claude-code-hooks); to hear about notices in a session, [Notices](notices.md#for-claude-code-in-any-terminal).

## 6. The UI

```sh
# the live view, in Rex or any terminal with kitty graphics
muster-ui
# text only, in any terminal
muster-ui --images off
# a PNG, with no terminal needed
muster-ui render overview --size 1600x1000 --out overview.png
# left running in a pane, it tells the terminal what needs you, for its notifications
muster-ui needs-you
```

It shows what needs you, who holds what, the dependency graph and the server's checks. It is read-only but for your own inbox, where you can mark notices read ([The UI app](ui/README.md)).

## 7. With Rex

Rex is Muster's deepest integration: `rex-agent spawn --task` starts a worker on a task in its own pane, renews from the worker's hooks and releases the moment it dies ([rex-agent integration](rex-agent-integration.md)). `rex-agent` ships in the repository as `tools/rex-agent/`, with its own install script and generic defaults ([its README](../tools/rex-agent/README.md)): from this checkout, `bash tools/rex-agent/install.sh --dry-run`, then without `--dry-run`. Without it, `muster run` works in a Rex pane as in any other terminal.

## CI results from GitHub

If your project's tasks follow a [procedure](procedures.md) with a step that waits for GitHub's checks, `muster report github` can report them, so that nobody polls GitHub ([CI results as events](ci-events.md)). It needs [`gh`](https://cli.github.com) and a read-only token of its own ([which](ci-events.md#its-github-token)), and the project has to map its repository (`muster project map`). It is a LaunchAgent, `dev.muster.report-github`:

```sh
bash deploy/install-local-mac.sh --reporter --project demo --dry-run
bash deploy/install-local-mac.sh --reporter --project demo
```

It asks for the token without showing it, tries it, and starts the reporter. Then add the lines it prints to `~/.config/muster/musterd.toml` and restart `musterd` (`launchctl kickstart -k gui/$(id -u)/dev.muster.musterd`), so that `muster doctor` says when the reporter is away. Its log is `~/Library/Logs/muster-report-github.log`. `--reporter --new-token` renews the token, and `--reporter --uninstall` removes it all. It also asks whether to relay what people write on the pull requests ([when to say yes](operations.md#peoples-comments)). While the Mac sleeps nothing is reported, and it catches up when the Mac wakes.

## Upgrade

```sh
cd ~/src/muster
git pull
bash deploy/install-local-mac.sh
```

The script rebuilds, installs the new binaries, stops `musterd`, migrates the database (taking an export first, `~/.local/share/muster/exports/pre-migrate-*.surql`), and starts the new `musterd`. It restarts SurrealDB first if SurrealDB itself, its plist or one of the helpers it runs under changed, and reloads the backup agent if its plist changed, even if the run that changed it stopped before the restart. It restarts [the CI reporter](#ci-results-from-github) too, if you installed it. Agents see exit 6 for those seconds, and their leases outlast it. By hand, once the new binaries are installed and if SurrealDB needs no restart, stop `musterd`, migrate and start it:

```sh
launchctl bootout gui/$(id -u)/dev.muster.musterd
# wait until it has stopped
while launchctl print gui/$(id -u)/dev.muster.musterd >/dev/null 2>&1; do sleep 1; done
XDG_RUNTIME_DIR=~/.local/run MUSTER_SURREAL_BIN=~/.local/opt/muster/surreal-4.0.1 \
  musterd --config ~/.config/muster/musterd.toml admin migrate &&
  launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.muster.musterd.plist
```

Migrations only go forward ([Versioning](versioning.md#schema-migrations)): to go back, restore the pre-migration export with the older binaries.

## Backups and restore

Every hour `dev.muster.backup` exports the database to `~/.local/share/muster/exports`, checks that the export restores into a throwaway server, and keeps 48 hourly and 30 daily ones, with a manifest beside each; `muster doctor`'s `hourly_export` and `restore_test` read them. They are gzip files, not encrypted, mode 600 in a mode 700 directory: they never leave the Mac, and the same user can read the database itself. To copy them elsewhere, turn encryption on first ([Unencrypted backups](../deploy/backup/README.md#unencrypted-backups-on-one-machine)). The backup's log is `~/Library/Logs/muster/backup.log`.

To restore one, run these steps in one terminal, each only after the one before it printed its `OK` ([Backup and recovery](backup-and-recovery.md#restore) explains them).

1. Choose the export, with `M` its manifest, and unpack it. Nothing is stopped yet. `R`, `~/.local/share/muster/restore.surql`, is the plaintext export, mode 600 beside the database; step 5 deletes it, and so does this step if it fails:

   ```sh
   M=~/.local/share/muster/exports/muster-20261211T120000Z.manifest.json
   U=gui/$(id -u) C=~/.config/muster/musterd.toml SURREAL=~/.local/opt/muster/surreal-4.0.1
   export XDG_RUNTIME_DIR=~/.local/run
   R=~/.local/share/muster/restore.surql
   rm -f "$R" &&
     (umask 077 && gunzip -c "${M%.manifest.json}.surql.gz" > "$R") &&
     echo "UNPACK OK" || { rm -f "$R"; echo "UNPACK FAILED: do not go on"; }
   ```

2. Stop everything and set the database aside. `launchctl bootout` returns before a job has stopped, and each takes up to 30 s, so this waits for both. It fails and stops nothing if step 1 didn't unpack an export in this terminal, or if an earlier restore's `surreal.before-restore` is still there: move that one away first.

   ```sh
   test -s "$R" && test ! -e ~/.local/share/muster/surreal.before-restore && {
     for job in backup musterd surreal; do launchctl bootout $U/dev.muster.$job; done
     while launchctl print $U/dev.muster.musterd >/dev/null 2>&1 || launchctl print $U/dev.muster.surreal >/dev/null 2>&1; do sleep 1; done
     mv ~/.local/share/muster/surreal ~/.local/share/muster/surreal.before-restore
   } &&
     echo "SET ASIDE OK" || echo "SET ASIDE FAILED: do not go on"
   ```

3. Start an empty database, with its root user, and import the export into it. If SurrealDB doesn't answer within about a minute, this fails, and `~/Library/Logs/muster/surreal.log` says why:

   ```sh
   launchctl bootstrap $U ~/Library/LaunchAgents/dev.muster.surreal.plist &&
     curl -fs -o /dev/null --retry 60 --retry-delay 1 --retry-connrefused http://127.0.0.1:8000/health &&
     SURREAL_USER=root SURREAL_PASS="$(cat ~/.config/muster/surreal-credentials/root.pass)" "$SURREAL" import \
       --endpoint http://127.0.0.1:8000 --auth-level root --namespace muster --database main "$R" &&
     echo "IMPORT OK" || echo "IMPORT FAILED: do not go on"
   ```

4. Define the database's users again, and check what was imported:

   ```sh
   musterd --config $C admin define-users --root-password-file ~/.config/muster/surreal-credentials/root.pass &&
     musterd --config $C admin verify --manifest "$M" &&
     echo "VERIFY OK" || echo "VERIFY FAILED: do not go on"
   ```

5. End the old claims, delete the plaintext export, the notifier's cursor and the search index, which `musterd` builds again, and start `musterd` and the backups:

   ```sh
   musterd --config $C admin expire-all --direct &&
     rm -f "$R" ~/.local/state/musterd/notifier-cursor &&
     rm -rf ~/.local/state/musterd/search &&
     launchctl bootstrap $U ~/Library/LaunchAgents/dev.muster.musterd.plist &&
     launchctl bootstrap $U ~/Library/LaunchAgents/dev.muster.backup.plist &&
     echo "RESTORE OK" || echo "RESTORE FAILED"
   ```

**If step 1 or 2 fails,** stop there: `~/.local/share/muster/surreal` is still your live database, so don't delete it. If you give up after step 1, delete `~/.local/share/muster/restore.surql`. If step 2 failed at its `mv`, it had already stopped the three agents. Start them again:

```sh
for job in surreal musterd backup; do launchctl bootstrap $U ~/Library/LaunchAgents/dev.muster.$job.plist; done
```

**If step 3 or 4 fails,** and only if step 2 printed `SET ASIDE OK`, boot SurrealDB out (`launchctl bootout $U/dev.muster.surreal`), wait for it to stop, and delete the new `~/.local/share/muster/surreal`. Then do step 1 with another export, and go on from step 3.

**If step 5 fails,** fix what its output names, then run the command that failed and the ones after it.

**To go back to the old database** instead, again only if step 2 printed `SET ASIDE OK`, run this. It keeps the new database as `surreal.failed-restore`. If there is one already from an earlier try, it fails and stops nothing: move that one away first.

```sh
U=gui/$(id -u)
test -d ~/.local/share/muster/surreal.before-restore && test ! -e ~/.local/share/muster/surreal.failed-restore && {
  for job in backup musterd surreal; do launchctl bootout $U/dev.muster.$job; done
  while launchctl print $U/dev.muster.musterd >/dev/null 2>&1 || launchctl print $U/dev.muster.surreal >/dev/null 2>&1; do sleep 1; done
  test ! -e ~/.local/share/muster/surreal || mv ~/.local/share/muster/surreal ~/.local/share/muster/surreal.failed-restore
} &&
  mv ~/.local/share/muster/surreal.before-restore ~/.local/share/muster/surreal &&
  rm -f ~/.local/share/muster/restore.surql &&
  rm -rf ~/.local/state/musterd/search &&
  launchctl bootstrap $U ~/Library/LaunchAgents/dev.muster.surreal.plist &&
  launchctl bootstrap $U ~/Library/LaunchAgents/dev.muster.musterd.plist &&
  launchctl bootstrap $U ~/Library/LaunchAgents/dev.muster.backup.plist &&
  echo "GOING BACK OK" || echo "GOING BACK FAILED"
```

If one of its `launchctl bootstrap` commands fails, the old database is already back in place, so don't paste the block again: fix what the output names, then run the command that failed and the ones after it.

Once Muster works again, delete the copy you don't need, `surreal.before-restore` or `surreal.failed-restore`. The machine token isn't in the database, so it still works.

## Uninstall

This stops and removes the agents, helpers and binaries, and keeps your data:

```sh
bash deploy/install-local-mac.sh --uninstall
```

`--uninstall` keeps `~/.config/muster`, `~/.local/share/muster` (the database and its exports), `~/.local/state/musterd`, SurrealDB's binary and the logs, so installing again picks up where you were.

**To delete your data too,** the database, its backups, the passwords, the token and the logs, with no way back:

```sh
bash deploy/install-local-mac.sh --uninstall --purge
```

## Running a second instance

To run a throwaway or second local instance beside an existing `~/.config/muster` client, install into a scratch `HOME` with labels and ports nothing else uses:

```sh
SCRATCH="$HOME/.muster-test"
mkdir -m 700 -p "$SCRATCH"
HOME="$SCRATCH" MUSTER_LABEL_PREFIX=dev.muster.test \
  MUSTER_PORT=7471 MUSTER_SURREAL_PORT=8471 \
  bash deploy/install-local-mac.sh --machine test-mac
```

- **Building:** the script keeps `RUSTUP_HOME` and `CARGO_HOME` from your real home when building inside a scratch `HOME`, or you can build first under your real `HOME` and pass `--bin-dir target/release`. Anything else the build reads from `HOME`, such as a `rustc` wrapper (`sccache`) set in `~/.cargo/config.toml`, keeps its cache in the scratch `HOME`, and may leave a daemon running there that `--uninstall` doesn't stop; `--bin-dir` avoids both.
- **Login:** LaunchAgents written to `<scratch>/Library/LaunchAgents` run while bootstrapped, until logout; macOS does not load them at login. After a new login, run the same install command again to start it.
- **Reaching it from clients:** the script refuses `XDG_CONFIG_HOME` during installation, so clients outside the scratch `HOME` point at the second instance with `XDG_CONFIG_HOME="$SCRATCH/.config"` (and `"$SCRATCH/.local/bin/muster"` if you want that install's binary):

  ```sh
  XDG_CONFIG_HOME="$SCRATCH/.config" "$SCRATCH/.local/bin/muster" status
  ```

  Setting `XDG_CONFIG_HOME` also moves other XDG-aware tools' configuration. In particular, `gh` stops finding `~/.config/gh` (set `GH_CONFIG_DIR=~/.config/gh`) and `git` stops reading `~/.config/git/` (its `config`, `ignore` and `attributes`: if you keep settings there, move them to `~/.gitconfig`, or set `core.excludesFile` and `core.attributesFile` there).
- **Stopping and removing it:** pass the same `HOME` and `MUSTER_LABEL_PREFIX` to `--uninstall` (or `--uninstall --purge`):

  ```sh
  HOME="$SCRATCH" MUSTER_LABEL_PREFIX=dev.muster.test \
    bash deploy/install-local-mac.sh --uninstall --purge
  ```

## Where things are

| Path | What |
| --- | --- |
| `~/.local/bin/muster`, `musterd`, `muster-ui` | The binaries |
| `~/.config/muster/` | `config.toml` and `token` (the CLI's), `musterd.toml`, `backup.env`, the password files, `surreal-credentials/root.pass` |
| `~/.local/share/muster/surreal` | The database |
| `~/.local/share/muster/exports` | Hourly and daily backups, pre-migration exports |
| `~/.local/state/musterd` | The machine-token hashes, the notifier's cursor and the search index |
| `~/.local/run/musterd` | `musterd`'s admin socket: `musterd admin` commands need `XDG_RUNTIME_DIR=~/.local/run` |
| `~/Library/LaunchAgents/dev.muster.*.plist` | The three agents, and [the CI reporter](#ci-results-from-github)'s if you installed it |
| `~/Library/Logs/muster/` | `surreal.log`, `musterd.log` (JSON lines), `backup.log` |

## When something is wrong

| You see | What to do |
| --- | --- |
| Exit 6, "unreachable" | `musterd` is down. `launchctl print gui/$(id -u)/dev.muster.musterd \| grep -E 'state\|last exit'`, then the end of `~/Library/Logs/muster/musterd.log`. A job that exited 78 (a drifted schema, a refused sign-in) stays down until you fix the cause it logged; then `launchctl kickstart gui/$(id -u)/dev.muster.musterd`. Re-running the install script also brings it back |
| Exit 8, "not authorized" | The token: `~/.config/muster/token` must be mode 600 and match the server's. `(umask 077; XDG_RUNTIME_DIR=~/.local/run musterd admin token rotate mac > ~/.config/muster/token)` issues a new one |
| "the password file … has mode 0644, so other users may read it" | Something widened a password file's mode (a copy, an editor, a restore from another machine). Do as it says, `chmod 600` the file, then `launchctl kickstart gui/$(id -u)/dev.muster.musterd` |
| `muster: command not found` | `~/.local/bin` isn't on your `PATH` |
| `doctor`: `hourly_export` or `restore_test` fails | `~/Library/Logs/muster/backup.log` says why; `launchctl kickstart gui/$(id -u)/dev.muster.backup` runs it now |
| The install stops with "something already listens on 127.0.0.1:7070" | Another program has the port: `MUSTER_PORT=7171 MUSTER_SURREAL_PORT=8100 bash deploy/install-local-mac.sh` picks others (keep them for later runs) |

Every exit code is in [CLI and API](cli-and-api.md#output-and-exit-codes). To report a problem, see [Reporting a bug](known-limits.md#reporting-a-bug).

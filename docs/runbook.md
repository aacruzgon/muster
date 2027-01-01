# Runbook

What you do by hand to keep Muster's backups working and to get the database back. The design is in [Backup and recovery](backup-and-recovery.md); this page is the commands.

- [Install the P7 job](#install-the-p7-job): once, on the Mac.
- [Restore onto the Mac](#restore-onto-the-mac): the rehearsal (Gate 2's, then quarterly), and the fallback when the PC is gone.
- [Restore on the PC](#restore-on-the-pc): after a bad write, or on a rebuilt PC.
- [When the P7 job complains](#when-the-p7-job-complains).
- [Restore drill log](#restore-drill-log).

The commands are for the Mac's own shell (zsh; bash works too) unless a step says it runs on the PC. Paste one block at a time and read what it prints before the next.

The rehearsal onto the Mac was run from this page, block by block, on 2026-12-09, against a scratch server's backup, with stand-ins for the P7's directory, the keychain and the `sudo` steps, and again by its audit the same day with a post-quantum key.

## Install the P7 job

A LaunchAgent on the Mac that, once a day, copies the newest backup from the PC to the P7, and once a week decrypts a copy and restores it into a throwaway database. After each it writes a [receipt](#the-receipt) to the PC.

Before you start: the hourly backups run on the PC ([their install notes](../deploy/backup/README.md#install-on-the-pc)), the P7 is attached, and `ssh me@host-a true` returns without asking for anything. Run the steps from a checkout of the repository on `main`.

The P7 job uses the hostname in `me@host-a` because the PC's `sshd` listens on all interfaces.

### 1. Tools

```sh
brew install age zstd jq
```

### 2. SurrealDB 4.0.1

Skip this if `~/.local/opt/muster/surreal-4.0.1 version` already says 4.0.1.

```sh
dl="$(mktemp -d)"
curl -fsSL -o "$dl/surreal.tgz" https://github.com/surrealdb/surrealdb/releases/download/v4.0.1/surreal-v4.0.1.darwin-arm64.tgz
echo "82ef9da958ccccbf13a7d8574208dbeec2ebf4f8732a510246c8d73ef6e3947d  $dl/surreal.tgz" | shasum -a 256 -c - && tar -xzf "$dl/surreal.tgz" -C "$dl" surreal && mkdir -p ~/.local/opt/muster && install -m 755 "$dl/surreal" ~/.local/opt/muster/surreal-4.0.1
~/.local/opt/muster/surreal-4.0.1 version
```

### 3. `musterd` and `muster`

Build them from the commit the PC runs. A `musterd` with a newer schema than the backup's reports every drill as "not verified".

```sh
cargo build --release --locked -p musterd -p muster
mkdir -p ~/.local/bin
install -m 755 target/release/musterd target/release/muster ~/.local/bin/
```

### 4. The backup key

The private key stays on the Mac, in the keychain, with a paper copy. The PC gets only the public key.

The key is post-quantum (ML-KEM-768 + X25519), which `age-keygen` 1.4.0 makes by default: its public key starts `age1pq1` and its private key `AGE-SECRET-KEY-PQ-1`. **Both machines' `age` must be 1.3.0 or later**: the PC's to encrypt to it, the Mac's to decrypt. Debian 13's package is 1.2.1, which takes `age1pq1…` for a plugin's recipient and fails ("couldn't start plugin: exec: "age-plugin-pq""), so every hourly backup would fail; the PC gets a newer, pinned `age` from its install (roadmap task O1), not from apt. Check the Mac's, from Homebrew, and the PC's, `/opt/muster/age`, which isn't on a login shell's `PATH` (if `backup.env` sets `MUSTER_AGE_BIN`, check that one instead):

```sh
check_age() { awk '{ if ($1 == "MISSING:") { print; next } v = $1; sub(/^v/, "", v); split(v, p, "."); ok = p[1] > 1 || (p[1] == 1 && p[2] >= 3); print $1, (ok ? "OK" : "TOO OLD: age 1.3.0 or later is needed") }'; }
{ "$(brew --prefix)/bin/age" --version || echo "MISSING: no age on the Mac"; } | check_age
ssh me@host-a '/opt/muster/age --version || echo "MISSING: no age on the PC"' | check_age
```

Both lines must say `OK`. Then, if you don't have a key yet:

```sh
(umask 077 && age-keygen -o ~/muster-backup.key)
age-keygen -y ~/muster-backup.key
```

The second command prints the public key, `age1pq1…`, one line of about 2,000 characters. Put it in `MUSTER_AGE_RECIPIENT` in `~/.config/muster/backup.env` on the PC.

Store the private key in the keychain. This form keeps it off every command line:

```sh
printf 'add-generic-password -a "%s" -s muster-backup-age-key -U -w "%s"\n' "$USER" "$(grep '^AGE-SECRET-KEY-' ~/muster-backup.key)" | security -i
security find-generic-password -s muster-backup-age-key -w | age-keygen -y
```

The last command must print the same public key the PC has. If macOS asks whether `security` may use the item, choose **Always Allow**: the weekly drill runs with no one to answer.

Then write the `AGE-SECRET-KEY-PQ-1…` line on paper (77 characters), keep the paper somewhere other than beside the Mac and the P7, and delete the file:

```sh
rm ~/muster-backup.key
```

Without this key no backup can be read.

### 5. The job's SSH key

The job doesn't sign in with your key. It has one of its own, which can do three things on the PC and nothing else: list the backups, read one, and replace the [receipt](#the-receipt) ([Security](security.md#the-p7-copy-job)).

What it runs there is `/opt/muster/p7-gate`, which `deploy/install-pc.sh` installs. If the PC was installed before the script had it, or `deploy/backup/p7-gate` has changed since, run this **on the PC**, in an up-to-date checkout. **sudo.**

```sh
sudo bash deploy/install-pc.sh
```

Back on the Mac, make the key, unless you have it. It has no passphrase, since the job runs with no one to type one:

```sh
test -e ~/.ssh/muster-p7 || ssh-keygen -t ed25519 -N '' -C muster-p7 -f ~/.ssh/muster-p7
```

The PC's `~/.ssh/authorized_keys` needs this line, all of it on one line, ending with the contents of `~/.ssh/muster-p7.pub`:

```text
from="100.64.0.2",restrict,command="/opt/muster/p7-gate" ssh-ed25519 AAAA… muster-p7
```

`from=` admits the key only from the Mac's tailnet address, which `tailscale ip -4` prints on the Mac (`100.64.0.2` stands for it here). **If the Mac's tailnet address changes** (a new install of Tailscale, or the Mac removed from the tailnet and added again), the job fails with `Permission denied (publickey)` until you put the new address in this line on the PC. `restrict` refuses the key a terminal and any forwarding, and `command=` runs `p7-gate` whatever the client asks for. (If `backup.env` on the PC sets `MUSTER_EXPORT_DIR` to another directory, write `command="/opt/muster/p7-gate /that/directory"`.) This adds the line, signing in with your own key. Run it once:

```sh
printf 'from="100.64.0.2",restrict,command="/opt/muster/p7-gate" %s\n' "$(cat ~/.ssh/muster-p7.pub)" | ssh me@host-a 'umask 077; f=.ssh/authorized_keys; if [ -n "$(tail -c 1 "$f" 2>/dev/null)" ]; then echo >> "$f"; fi; cat >> "$f"'
```

Check what the key can do:

```sh
p7ssh() { ssh -i ~/.ssh/muster-p7 -o IdentitiesOnly=yes -o IdentityAgent=none -o ControlPath=none me@host-a "$@"; }
p7ssh list && echo "READS OK"
p7ssh id || echo "REFUSED, as it should be"
```

The first must list the backups and say `READS OK`. The second must print `p7-gate: refused: …` and then `REFUSED, as it should be`. **If it prints your user's `uid=` instead, the key has a shell on the PC:** take its line out of `authorized_keys` and add it again.

### 6. Install the script, the launcher and the LaunchAgent

```sh
mkdir -p ~/.local/libexec/muster ~/Library/LaunchAgents ~/Library/Logs
# write the real SSH name of the PC in place of me@host-a
mkdir -p ~/.config/muster && echo me@host-a > ~/.config/muster/p7-ssh
install -m 755 deploy/backup/p7-backup ~/.local/libexec/muster/p7-backup
deploy/backup/build-launcher.sh
sed "s|__HOME__|$HOME|g" deploy/launchd/com.alancruz.muster-backup.plist > ~/Library/LaunchAgents/com.alancruz.muster-backup.plist
plutil -lint ~/Library/LaunchAgents/com.alancruz.muster-backup.plist
```

**`~/.config/muster/p7-ssh`** holds one line, the PC as `ssh` takes it (`me@host-a` stands for it here). The script has no default for it: with neither that file nor `MUSTER_P7_SSH` in its environment, every run fails and says so.

The **launcher**, `~/.local/libexec/muster/Muster Backup.app`, is what the LaunchAgent starts ([why](#the-disk-permission)). The Command Line Tools' `clang` builds it, and it is signed with your keychain's Developer ID certificate if there is one, else Apple Development, else ad hoc. macOS may ask for your login password to let `codesign` use the certificate's key.

### 7. Load it, allow it on the P7, and watch its first run

Sit at the Mac, with the P7 attached. The job runs as soon as it is loaded: the first copy, then the first drill.

```sh
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.alancruz.muster-backup.plist
tail -f ~/Library/Logs/muster-backup.log
```

macOS asks whether **Muster Backup** may access files on a removable volume: click **Allow**. That is the only permission it needs; don't give it, or `/usr/bin/python3`, Full Disk Access. The switch is then in **System Settings > Privacy & Security > Files & Folders > Muster Backup > Removable Volumes**. If macOS asks whether `security` may use the keychain item, allow that too.

A good first run ends like this (stop `tail` with Ctrl-C):

```text
p7-backup: copied muster-20261209T180000Z.surql.zst.age, SHA-256 verified
p7-backup: copied muster-daily-20261209.jsonl.zst.age, SHA-256 verified
p7-backup: copy verified: muster-20261209T180000Z.surql.zst.age
p7-backup: drill passed: muster-20261209T180000Z.surql.zst.age decrypts, imports and verifies
p7-backup: receipt written to me@host-a
```

Later runs with nothing due log nothing.

By hand, whenever you like (`copy` and `drill` don't wait to be due). These run under your terminal's permission, not the launcher's:

```sh
/usr/bin/python3 -I ~/.local/libexec/muster/p7-backup copy
/usr/bin/python3 -I ~/.local/libexec/muster/p7-backup drill
/usr/bin/python3 -I ~/.local/libexec/muster/p7-backup status
```

**A script installed before it read `~/.config/muster/p7-ssh` had the PC's name built in**: write that file before you install a newer one.

After a change to the script, repeat the `install` line of step 6; there is nothing to reload. After a change to `deploy/macos-launcher/`, `deploy/backup/build-launcher.sh` or `deploy/backup/launcher-Info.plist`, run `build-launcher.sh` again (signed ad hoc, then allow it on the P7 again). After a change to the plist, repeat step 6 and then `launchctl bootout "gui/$(id -u)/com.alancruz.muster-backup"` before step 7, which is also how you turn the job off. **A job installed before the plist had `ExitTimeOut` needs that once**: until then launchd may kill a stopped drill after its default 5 s, before it has deleted its plaintext. `grep ExitTimeOut ~/Library/LaunchAgents/com.alancruz.muster-backup.plist` prints nothing for such a job. After a change to `p7-gate`, run `install-pc.sh` on the PC again ([step 5](#5-the-jobs-ssh-key)).

### The disk permission

macOS's privacy control (TCC) guards external disks, and the P7 is the only guarded place the job uses: its keys, state and tools are in your home folder outside the guarded folders, or in Homebrew's, and it reaches the PC over Tailscale, which the local network permission doesn't cover. TCC never asks about a system program such as `/usr/bin/python3`: it refuses at once, with `Operation not permitted`, and the one switch that lets python3 through is Full Disk Access, which gives every python3 script on the Mac all your files. So the LaunchAgent starts a program of the job's own ([`launcher.c`](../deploy/macos-launcher/launcher.c)), which runs `p7-backup run` as its child and can be allowed on removable volumes alone. Whoever can write `~/.local/libexec/muster` can use that permission.

If you clicked **Don't Allow**, turn the switch on in Files & Folders, or forget the answer and be asked again with `tccutil reset SystemPolicyRemovableVolumes local.muster.p7-backup-launcher`.

### Move an earlier install to the launcher

A job installed before the launcher runs `/usr/bin/python3` itself, with Full Disk Access. Sit at the Mac, with the P7 attached, in an up-to-date checkout of `main`.

1. Stop the job, install the script and the launcher, and install the new plist:

   ```sh
   launchctl bootout "gui/$(id -u)/com.alancruz.muster-backup"
   # write the real SSH name of the PC in place of me@host-a
   mkdir -p ~/.config/muster && echo me@host-a > ~/.config/muster/p7-ssh
   install -m 755 deploy/backup/p7-backup ~/.local/libexec/muster/p7-backup
   deploy/backup/build-launcher.sh
   sed "s|__HOME__|$HOME|g" deploy/launchd/com.alancruz.muster-backup.plist > ~/Library/LaunchAgents/com.alancruz.muster-backup.plist
   plutil -lint ~/Library/LaunchAgents/com.alancruz.muster-backup.plist
   ```

2. Set the receipt aside, so that the first run does a copy and a drill now instead of waiting until they are due, and load the job:

   ```sh
   mv ~/.local/state/muster-p7/receipt.json ~/.local/state/muster-p7/receipt.before-launcher.json
   launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.alancruz.muster-backup.plist
   tail -f ~/Library/Logs/muster-backup.log
   ```

3. **Allow** "Muster Backup" on the removable volume when macOS asks. The run must end as in [step 7](#7-load-it-allow-it-on-the-p7-and-watch-its-first-run), with `copy verified`, `drill passed` and `receipt written`. If it doesn't, stop here and see [When the P7 job complains](#when-the-p7-job-complains); to run both again after a fix, set the new receipt aside under another name and `kickstart` the job as in step 5.

4. Take Full Disk Access away from python3: in **System Settings > Privacy & Security > Full Disk Access**, select **python3** and click **−** (or turn its switch off). Any other job that runs `/usr/bin/python3` under launchd loses the access with it.

5. Run it once more, to see it work without that:

   ```sh
   mv ~/.local/state/muster-p7/receipt.json ~/.local/state/muster-p7/receipt.before-check.json
   launchctl kickstart "gui/$(id -u)/com.alancruz.muster-backup"
   tail -f ~/Library/Logs/muster-backup.log
   ```

   It must end the same way. Then `rm ~/.local/state/muster-p7/receipt.before-launcher.json ~/.local/state/muster-p7/receipt.before-check.json`.

   If it stops with `Operation not permitted` instead, step 3 passed on python3's access, not the launcher's: give `/usr/bin/python3` Full Disk Access again (click **+**, press **⌘⇧G**, enter `/usr/bin/python3`) so that the nightly copy keeps running, and look at what TCC decided with the command below before trying again.

To see what TCC decided, and for which program (it changes nothing):

```sh
/usr/bin/log show --last 1h --info --style compact --predicate 'subsystem == "com.apple.TCC" AND (eventMessage CONTAINS "p7-backup" OR eventMessage CONTAINS "python3")'
```

## Restore onto the Mac

[Backup and recovery's restore steps](backup-and-recovery.md#restore), run on the Mac from a copy on the P7. About ten minutes.

**As written, this is the rehearsal.** It touches nothing on the PC and nothing of an installed fallback: everything it makes is under `~/muster-restore`, on ports 8100 and 7170, and the last step deletes it. The one exception is `/etc/muster/root.pass`, which stays. **Real run** marks each place a real fallback differs.

You need: the P7 attached, Tailscale up, steps 1 to 4 of [the install](#install-the-p7-job) done, and your sudo password (steps 4 and 7).

### 1. Set up the terminal

Open a new terminal and keep it for the whole restore.

```sh
set -o pipefail
umask 077
export P7=/Volumes/P7/backups/muster
export R="$HOME/muster-restore"
export SURREAL="$HOME/.local/opt/muster/surreal-4.0.1"
export MUSTERD="$HOME/.local/bin/musterd"
export MUSTER="$HOME/.local/bin/muster"
export KEY_ITEM=muster-backup-age-key
export DB_PORT=8100
export API_PORT=7170
export TAILIP="$(tailscale ip -4 | head -n 1)"
export NODE="$(tailscale whois --json "$TAILIP" | jq -r .Node.ComputedName)"
```

> **Real run:** `DB_PORT=8000`, `API_PORT=7070`, and an `R` you will keep, such as `$HOME/muster-fallback`.

Check the tools and that nothing is in the way:

```sh
"$SURREAL" version && "$MUSTERD" --version && age --version && zstd --version && jq --version && echo "this Mac is $NODE at $TAILIP"
lsof -nP -iTCP:$DB_PORT -iTCP:$API_PORT -sTCP:LISTEN && echo "STOP: a port is in use" || echo "ports are free"
test -e "$R" && echo "STOP: $R exists from an earlier restore; look, then delete it" || mkdir -p "$R/config" "$R/run" "$R/state" "$R/client/muster"
```

Don't go on past a `STOP`: an import into a server that was already listening would write into its database.

### 2. Stop `musterd`, so nothing writes

In a rehearsal there is nothing to stop: the PC keeps serving, and the `musterd` you start here is a separate one.

> **Real run:** if the PC still answers, stop it and its hourly export: `ssh me@host-a 'systemctl --user stop muster-backup.timer musterd'`.

### 3. Choose an export, check it, decrypt it

The newest one on the P7:

```sh
ls "$P7"/muster-2*.manifest.json | tail -n 5
export MANIFEST="$(ls "$P7"/muster-2*.manifest.json | tail -n 1)"
jq . "$MANIFEST"
```

To restore an older one, set `MANIFEST` to its path instead. `restore_test` must say `passed`. Then check the file against the manifest's hash:

```sh
export FILE="$P7/$(jq -r .file "$MANIFEST")"
echo "$(jq -r .sha256 "$MANIFEST")  $FILE" | shasum -a 256 -c -
```

It must say `OK`. Decrypt it with the key from the keychain:

```sh
security find-generic-password -s "$KEY_ITEM" -w | age -d -i - "$FILE" | zstd -d -q -o "$R/export.surql" && echo decrypted
```

`$R/export.surql` is the whole database in plain text, claim tokens included. The last step deletes it.

> **Real run, without the keychain** (a new Mac): type the `AGE-SECRET-KEY-PQ-1…` line from the paper copy into a file, `age -d -i that-file "$FILE" | zstd -d -q -o "$R/export.surql"`, and delete the file.

### 4. Passwords and configuration

SurrealDB's root password lives where `musterd admin define-users` reads it, `/etc/muster/root.pass`. These commands create it only if it isn't there, then copy it for SurrealDB to start with. **sudo.**

```sh
sudo install -d -o root -g wheel -m 700 /etc/muster
sudo test -s /etc/muster/root.pass || openssl rand -hex 24 | sudo tee /etc/muster/root.pass > /dev/null
sudo chmod 600 /etc/muster/root.pass
sudo cat /etc/muster/root.pass > "$R/config/root.pass"
```

New passwords for the three database users, and `musterd.toml`:

```sh
for name in musterd admin backup; do openssl rand -hex 24 > "$R/config/$name.pass"; done
cat > "$R/config/musterd.toml" <<EOF
bind = "$TAILIP:$API_PORT"
allowed_peers = ["$NODE"]
machine_tokens = "$R/state/machine-tokens.toml"
database_url = "ws://127.0.0.1:$DB_PORT"
database_user = "musterd"
EOF
cat "$R/config/musterd.toml"
```

> **Real run:** list every machine that will connect in `allowed_peers`, for example `["host-b", "host-a"]`.

### 5. Start SurrealDB on an empty directory

With the initial root credentials, as the PC's unit gives them: SurrealDB makes a root user only on a directory that has none, and without them an empty one accepts no sign-in at all.

```sh
mkdir "$R/data"
```

If that says `File exists`, stop: the directory isn't empty. Look at what is in it, and remove it only if it is left over from a restore you abandoned. Then start SurrealDB:

```sh
SURREAL_USER=root SURREAL_PASS="$(cat "$R/config/root.pass")" "$SURREAL" start --bind 127.0.0.1:$DB_PORT --no-defaults --deny-net --deny-scripting --deny-arbitrary-query=guest,record --deny-http=mcp,graphql,gql,key,signup,api,bucket "surrealkv://$R/data" > "$R/surreal.log" 2>&1 &
```

```sh
export SURREAL_PID=$!
sleep 3
curl -fsS -o /dev/null "http://127.0.0.1:$DB_PORT/health" && echo "SurrealDB is up" || tail "$R/surreal.log"
```

### 6. Import, as root

The export starts with `DEFINE DATABASE OVERWRITE … STRICT`, which only root may run.

```sh
SURREAL_USER=root SURREAL_PASS="$(cat "$R/config/root.pass")" "$SURREAL" import --endpoint "http://127.0.0.1:$DB_PORT" --auth-level root --namespace muster --database main "$R/export.surql" && echo "IMPORT OK" || echo "IMPORT FAILED: do not go on"
```

**It must say `IMPORT OK`.** An import that exits non-zero is a failed restore: it applies the export statement by statement and carries on after one fails, so what it left is partial. **Never go on to `verify`.** Find out why from the error above and `$R/surreal.log`, then throw the directory away and go back to step 5:

<!-- only-after-a-failed-import -->

```sh
kill "$SURREAL_PID"
sleep 5
kill -0 "$SURREAL_PID" 2>/dev/null && kill -9 "$SURREAL_PID"
rm -rf "$R/data"
```

### 7. Define the database users

The export holds no users. **sudo.**

```sh
sudo "$MUSTERD" --config "$R/config/musterd.toml" admin define-users
```

### 8. Verify

```sh
XDG_RUNTIME_DIR="$R/run" "$MUSTERD" --config "$R/config/musterd.toml" admin verify --manifest "$MANIFEST" && echo "VERIFY OK" || echo "VERIFY FAILED"
```

**It must say `VERIFY OK`.** If it says that the admin socket lock is held, a `musterd` runs on this Mac, or another admin command: nothing was checked, and step 9 would refuse too. If it says `not verified: skipped older schema`, the export is older than this `musterd`: build `musterd` from the commit that has the export's schema ([step 3 of the install](#3-musterd-and-muster)) and run this again, then migrate forward. Any other failure means the restored database doesn't match its manifest or the schema: try an older export, from step 3, with an empty `$R/data`.

### 9. Expire every claim

No lease survived the outage. Also delete the notifier's cursor, so it doesn't replay old changes as notices.

```sh
XDG_RUNTIME_DIR="$R/run" "$MUSTERD" --config "$R/config/musterd.toml" admin expire-all --direct
rm -f "$HOME/.local/state/musterd/notifier-cursor"
```

### 10. Start `musterd`

```sh
XDG_RUNTIME_DIR="$R/run" CREDENTIALS_DIRECTORY="$R/config" "$MUSTERD" --config "$R/config/musterd.toml" serve > "$R/musterd.log" 2>&1 &
```

```sh
export MUSTERD_PID=$!
sleep 3
curl -fsS "http://$TAILIP:$API_PORT/readyz" && echo " ready" || tail "$R/musterd.log"
```

### 11. Look at your tasks

The machine-token hashes aren't in an export, so this server needs a new token. This writes it, a client configuration and the client's cache under `$R`, leaving your own `~/.config/muster` and `~/.cache/muster` alone:

```sh
XDG_RUNTIME_DIR="$R/run" "$MUSTERD" --config "$R/config/musterd.toml" admin token rotate mac > "$R/client/muster/token"
printf 'server = "http://%s:%s"\nmachine = "mac"\n' "$TAILIP" "$API_PORT" > "$R/client/muster/config.toml"
XDG_CONFIG_HOME="$R/client" XDG_CACHE_HOME="$R/cache" "$MUSTER" list
jq '{time, tasks, events}' "$MANIFEST"
```

The tasks are the ones you had when the export was made, and nothing is `in_progress`. The restore is done, but for the [procedure runs](#catch-the-procedures-up) of a real one.

> **Real run:** also issue the other machines' tokens (`… admin token rotate pc`), copy each to that machine's `~/.config/muster/token` (mode 600), and set `server = "http://<this Mac's tailnet IPv4 address>:7070"` in every machine's `config.toml`. Use the IPv4 address in `$TAILIP` from step 1. **Skip step 12.** Delete only the plain-text export: `rm "$R/export.surql"`. Then [catch the procedures up](#catch-the-procedures-up).

### 12. Clean up, and record it

```sh
kill "$MUSTERD_PID"
sleep 2
kill "$SURREAL_PID"
sleep 5
kill -0 "$SURREAL_PID" 2>/dev/null && kill -9 "$SURREAL_PID"
rm -rf "$R"
```

(SurrealDB 4.0.1 now and then hangs on a polite stop; the `kill -9` is for that, and loses nothing.) Add a line to the [drill log](#restore-drill-log).

### When it isn't a rehearsal

The `surreal` and `musterd` started above stop when you close the terminal or restart the Mac. To have launchd run them, use the fallback install, `deploy/install-mac.sh` (roadmap task O1). It writes the passwords, `musterd.toml` (ports 8000 and 7070, both machines allowed) and `/etc/muster/root.pass` itself, and keeps the database in `~/.local/share/muster/surreal`. **These commands have not been run:** they load LaunchAgents and need O1's install.

Do steps 1 and 3 above, with an `R` of your own to hold the decrypted export (`mkdir -p "$R"`). Then, in place of steps 4 and 5:

```text
MUSTER_ALLOWED_PEERS="host-a host-b" bash deploy/install-mac.sh   # the tailnet names of the PC and the Mac
test -e ~/.local/share/muster/surreal && mv ~/.local/share/muster/surreal ~/.local/share/muster/surreal.before-restore-$(date -u +%Y%m%dT%H%M%SZ)
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.alancruz.muster-surreal.plist
```

In place of steps 6 to 9. The import must say `IMPORT OK`; if it doesn't, `launchctl bootout "gui/$(id -u)/com.alancruz.muster-surreal"`, `rm -rf ~/.local/share/muster/surreal`, and load SurrealDB again. Go on only after `VERIFY OK`:

```text
SURREAL_USER=root SURREAL_PASS="$(cat ~/.config/muster/surreal-credentials/root.pass)" "$SURREAL" import --endpoint http://127.0.0.1:8000 --auth-level root --namespace muster --database main "$R/export.surql" && echo "IMPORT OK" || echo "IMPORT FAILED: do not go on"
sudo "$MUSTERD" --config "$HOME/.config/muster/musterd.toml" admin define-users
XDG_RUNTIME_DIR="$HOME/.local/run" "$MUSTERD" --config "$HOME/.config/muster/musterd.toml" admin verify --manifest "$MANIFEST" && echo "VERIFY OK" || echo "VERIFY FAILED"
XDG_RUNTIME_DIR="$HOME/.local/run" "$MUSTERD" --config "$HOME/.config/muster/musterd.toml" admin expire-all --direct
rm -f ~/.local/state/musterd/notifier-cursor
```

In place of steps 10 to 12:

```text
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.alancruz.musterd.plist
XDG_RUNTIME_DIR="$HOME/.local/run" "$MUSTERD" --config "$HOME/.config/muster/musterd.toml" admin token rotate mac > ~/.config/muster/token
chmod 600 ~/.config/muster/token
rm "$R/export.surql"
```

Then give the other machines their tokens and point every `config.toml` at the Mac, as step 11 says.

**Nothing backs the Mac up while it is the server.** The hourly export is a systemd timer on the PC, and the P7 job copies from the PC (it will say it can't reach it). Until the PC is back, the database exists once.

## Restore on the PC

The same steps against the PC's services: after a bad write, or once a dead PC is rebuilt. This section follows the units `deploy/install-pc.sh` installs (roadmap task O1). **It has not been run end to end:** it needs the installed services and sudo. The database commands in it are the ones the Mac restore above runs.

**On the Mac:** pick the export, decrypt it, and send it over. For a bad write, take the last hourly export from before it, from the PC. For a lost disk, copy the files from `/Volumes/P7/backups/muster/` instead of the `scp` line.

```sh
set -o pipefail
umask 077
mkdir -p ~/muster-restore
ssh me@host-a 'ls .local/share/muster/exports/muster-2*.manifest.json | tail -n 10'
```

```sh
export STAMP=20261209T180000Z
scp "me@host-a:.local/share/muster/exports/muster-$STAMP.*" ~/muster-restore/
export MANIFEST="$HOME/muster-restore/muster-$STAMP.manifest.json"
export FILE="$HOME/muster-restore/muster-$STAMP.surql.zst.age"
echo "$(jq -r .sha256 "$MANIFEST")  $FILE" | shasum -a 256 -c - && security find-generic-password -s muster-backup-age-key -w | age -d -i - "$FILE" | zstd -d -q -o ~/muster-restore/export.surql && echo decrypted
```

```sh
ssh me@host-a 'mkdir -p -m 700 restore'
scp ~/muster-restore/export.surql me@host-a:restore/export.surql
scp "$MANIFEST" me@host-a:restore/manifest.json
rm -rf ~/muster-restore
ssh -t me@host-a
```

**On the PC** (every `sudo` asks for your password there):

1. Stop `musterd`, so nothing writes, and the hourly export:

   ```sh
   systemctl --user stop muster-backup.timer musterd
   ```

2. Stop SurrealDB, move its data aside, and start it on an empty directory. The unit recreates the directory and gives it the root user from `/etc/muster/root.pass`:

   ```sh
   sudo systemctl stop muster-surreal
   sudo mv /var/lib/muster/surreal "/var/lib/muster/surreal.before-restore-$(date -u +%Y%m%dT%H%M%SZ)"
   sudo systemctl start muster-surreal
   sleep 3
   curl -fsS -o /dev/null http://127.0.0.1:8000/health && echo "SurrealDB is up"
   ```

3. Import, as root:

   ```sh
   sudo sh -c 'SURREAL_USER=root SURREAL_PASS="$(cat /etc/muster/root.pass)" /opt/muster/surreal-4.0.1 import --endpoint http://127.0.0.1:8000 --auth-level root --namespace muster --database main /home/me/restore/export.surql' && echo "IMPORT OK" || echo "IMPORT FAILED: do not go on"
   ```

   **It must say `IMPORT OK`.** If not, the restore has failed and what it left is partial. Don't go on to `verify`: find out why (`sudo journalctl -u muster-surreal -n 50`), then empty the directory and go back to the import. This deletes only what the failed import made, not the data you moved aside:

   ```sh
   sudo systemctl stop muster-surreal
   sudo rm -rf /var/lib/muster/surreal
   sudo systemctl start muster-surreal
   ```

4. Define the users again, and verify:

   ```sh
   sudo /home/me/.local/bin/musterd --config /home/me/.config/muster/musterd.toml admin define-users
   ~/.local/bin/musterd admin verify --manifest ~/restore/manifest.json && echo "VERIFY OK" || echo "VERIFY FAILED: do not start musterd"
   ```

5. **Only after `VERIFY OK`:** expire every claim, delete the notifier's cursor, and start everything:

   Point every client's `config.toml` back to the PC. Set `server` to `http://` followed by the PC's `bind` address from `~/.config/muster/musterd.toml`, for example `http://musterd.example:7070`.

   ```sh
   ~/.local/bin/musterd admin expire-all --direct
   rm -f ~/.local/state/musterd/notifier-cursor
   systemctl --user start musterd muster-backup.timer
   sleep 3
   muster status
   rm -rf ~/restore
   ```

6. [Catch the procedures up](#catch-the-procedures-up) with GitHub.

On a rebuilt PC, run `deploy/install-pc.sh` first, start at step 1, and give each machine a new token (`musterd admin token rotate mac`), since the token hashes were on the old disk.

Keep `/var/lib/muster/surreal.before-restore-*` until you are sure of the restore, then delete it with `sudo rm -rf`.

## Catch the procedures up

After a real restore, on either machine, once `musterd` answers and before any script that reports CI results or merges runs again. A rehearsal skips it. [Procedures](procedures.md#export-import-and-restore) says why each point is as it is.

A restored [procedure run](procedures.md#the-run) is as old as the export, while GitHub has moved on. Expiring the claims touched no run. The orchestrator does this, by hand:

1. **Tell the user and the agents the export's time,** the `time` in its manifest, so each knows what of theirs is lost, and list the live runs:

   ```sh
   muster procedure list --runs
   ```

   With no live run, and no decision raised or answered since then, there is nothing more to do.

2. **Decisions first.** What was raised or answered since the export is lost. Whoever raised one raises it again (`muster decision raise ID --question -`), and each open one (`muster list --json` shows every task's) is answered again by its addressee (`muster decision answer ID N --answer -`). Never answer a decision to `person` from a copy of the answer: the user answers it. Do this before you move any run, since a run past its `decision` step takes no new question. Two exceptions:
   - The lost answer sent the run back (`--send-back`) and the run is now before its `decision` step: leave the question unanswered. The run stops there for it, and the send-back is given then.
   - The run is already past its `decision` step: first bring back what followed it, a new head or the run's end, with the points below, then raise the question.

3. **Compare each live run with GitHub,** the oldest step first (`muster show ID` for its head, step and evidence), and do the first of these that fits:

   | On GitHub, or in what agents know | What to do |
   | --- | --- |
   | The run was detached since, or its task closed as `wontfix`, `duplicate` or `superseded` | Do the same again: `muster procedure detach ID --reason "…; restored from the export of <time>"`, or `muster close ID --force --outcome …` with that in the report |
   | The pull request merged while the restored run is before `merge` | Don't report the merge: it would be recorded as a breach, though the gates had passed. `muster procedure detach ID --reason "merged as <sha>; restored from the export of <time>"`, then `muster close ID --force --outcome done --report -` |
   | There is a newer head | `muster step head ID --head SHA`, then the next row |
   | CI passed, or the merge or the issue's closing is still to be recorded, and the run is at that step | Report each again, in order: `muster step pass ID ci --evidence head=SHA`, and so on. [The CI reporter](operations.md#the-ci-reporter), where it runs, reports CI by itself |
   | The audit had given its verdict | It can't be reported for the auditor: its claim token is gone. The audit task is ready again, and its auditor or a new one claims it and gives the verdict |

4. **Check:** `muster procedure list --runs` shows each run where GitHub has it. Then start the reporters again.

## When the P7 job complains

The log is `~/Library/Logs/muster-backup.log`.

| It says | What to do |
| --- | --- |
| `no SSH name for the PC` | Write it to `~/.config/muster/p7-ssh`: [step 6](#6-install-the-script-the-launcher-and-the-launchagent). |
| `the P7 isn't mounted` | Nothing: attach it, and the next hourly run copies. |
| `can't reach the PC` | Check that the PC is on and that `ssh me@host-a true` works without a prompt. It retries every hour. If it ends `Permission denied (publickey)`, the PC doesn't have the job's key, or the Mac's tailnet address (`tailscale ip -4`) is no longer the one in the key's `from=`: [step 5](#5-the-jobs-ssh-key). |
| `the job's SSH key isn't at …` | Make it and add it to the PC: [step 5](#5-the-jobs-ssh-key). |
| `` `list` failed on the PC `` | `p7-gate: … No such file or directory` naming the exports: the hourly backups aren't there, so see the PC's `journalctl --user -u muster-backup`. `no such file or directory: /opt/muster/p7-gate`: it isn't installed. `command not found`: the key's line in `authorized_keys` lacks `command=`. The last two: [step 5](#5-the-jobs-ssh-key). |
| `no hourly export that passed its restore test` | Every backup on the PC is failing its own check. Look at the PC's journal now. |
| `arrived with SHA-256 …; not kept` | The file was damaged in transfer or on the PC. If it repeats, check the PC's disk. |
| `can't read the keychain item` or `the keychain didn't answer` | Run `p7-backup drill` by hand and choose **Always Allow**, or repeat [step 4](#4-the-backup-key). |
| `Operation not permitted` under `/Volumes/P7` | **Muster Backup** isn't allowed on the P7: turn on **System Settings > Privacy & Security > Files & Folders > Muster Backup > Removable Volumes** ([The disk permission](#the-disk-permission)), then run `launchctl kickstart -k gui/$(id -u)/com.alancruz.muster-backup`. If the job still starts `/usr/bin/python3`, [move it to the launcher](#move-an-earlier-install-to-the-launcher). |
| `drill: … not verified: skipped older schema` | Not a failure, and not a pass. It clears once a backup at the new schema is copied. If it persists for days, the PC runs an older `musterd` than the Mac: [rebuild](#3-musterd-and-muster) from the PC's commit. |
| `drill failed` | The newest backup on the P7 can't be restored. Treat it as urgent: run the drill again by hand and read the error, and rehearse an older export. |

## The receipt

`~/.local/state/musterd/p7-receipt.json` on the PC, mode 600, written by `p7-gate`: how `musterd` knows how old the P7's copy and the last drill are. The Mac keeps the same file at `~/.local/state/muster-p7/receipt.json` and sends it again until the PC has it. Times are UTC.

```json
{
  "copy": {
    "time": "2026-12-10T08:00:03Z",
    "file": "muster-20261210T080000Z.surql.zst.age",
    "export_time": "2026-12-10T08:00:00Z",
    "sha256": "…"
  },
  "drill": {
    "time": "2026-12-10T08:00:09Z",
    "result": "passed",
    "file": "muster-20261210T080000Z.surql.zst.age",
    "passed_time": "2026-12-10T08:00:09Z"
  }
}
```

- `copy` is the last copy that was verified. `copy.time` is its age for `doctor`'s 26-hour warning.
- `drill.result` is `passed`, `failed` or `not_verified` (the latter two with a `detail`). **`doctor` fails at once when it is `failed`.**
- `drill.passed_time` is the last drill that passed, and only a pass moves it. A `not_verified` drill verified nothing, so `doctor` goes on counting from here: it fails once 8 days have passed, or if no drill has ever passed.
- Either section is missing until its first run.

On the P7 the job keeps the newest copy of each of the last 90 days and of each of the last 12 months, for the database exports and the JSONL copies alike, and every event archive. An event archive is a file `archive-<name>.<ext>`, whose name ends in `.age` (`p7-gate` sends no other), with a manifest `archive-<name>.manifest.json` that gives its `file` and `sha256`.

## Restore drill log

The quarterly rehearsal of [Restore onto the Mac](#restore-onto-the-mac). Add a line each time.

| Date | Export restored | Result | Notes |
| --- | --- | --- | --- |
| 2026-12-10 | `muster-20261210T143040Z.surql.zst.age` from the P7 (schema 3, 0 tasks, 0 events; the PC's second hourly export, copied by the LaunchAgent) | Passed: `IMPORT OK`, `verify passed: 0 tasks, 0 events`, `/readyz` ready on schema 3, `muster list` answered | Gate 2's first restore by hand, followed block by block. Decrypted with the keychain key, no prompt. The database was still empty, so this rehearsed the procedure, not data. An import run before the decrypt failed with "No such file", having applied nothing; the decrypt and import were then run in order |

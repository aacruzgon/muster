#!/bin/bash
# Installs Muster on one Mac, for one user, with no sudo (docs/quickstart-macos.md):
# SurrealDB 4.0.1, musterd in `local` mode on 127.0.0.1 and the hourly backup, as
# LaunchAgents of the user that start at login; the `muster` CLI configured for them; and
# the `muster` skill linked for Claude Code. Nothing here needs Tailscale, Rex or root.
#
#   bash deploy/install-local-mac.sh [--dry-run] [--bin-dir DIR] [--machine NAME]
#   bash deploy/install-local-mac.sh --uninstall [--purge] [--dry-run]
#   bash deploy/install-local-mac.sh --reporter [--dry-run] [--project KEY] [--new-token] [--uninstall]
#     [--comments [--agent-login LOGIN]... | --no-comments]
#
# Run it as yourself from a checkout of the repository. --dry-run prints every change and
# makes none. Each step is skipped when it is already done, so run it again after a
# `git pull` to upgrade: it rebuilds, stops musterd, migrates the database and starts the
# new musterd. SurrealDB restarts first if its binary, its plist, launchd-run or
# muster-surreal-start changed, and the backup agent is reloaded if its plist changed. The
# script records that before it replaces one of these files
# (~/.local/libexec/muster/.surreal-restart-pending or .backup-restart-pending), so a run that
# stops before the restart leaves it to the next run.
#
#   1. the binaries: `cargo build --release --locked -p muster -p musterd -p muster-ui`,
#      or the ones in --bin-dir, installed in ~/.local/bin;
#   2. SurrealDB 4.0.1 at ~/.local/opt/muster/surreal-4.0.1 (the release's tarball, checked
#      against the SHA-256 CI pins), and the shims launchd-run, muster-surreal-start and
#      muster-backup in ~/.local/libexec/muster;
#   3. ~/.config/muster (mode 700): random passwords for SurrealDB's root user
#      (surreal-credentials/root.pass) and the three database users (musterd.pass,
#      admin.pass, backup.pass), each mode 600 and written only if missing; musterd.toml
#      (`local` mode, 127.0.0.1) and backup.env (unencrypted exports), only if missing;
#   4. the LaunchAgents dev.muster.surreal, dev.muster.musterd and dev.muster.backup in
#      ~/Library/LaunchAgents, checked with plutil;
#   5. SurrealDB started, then `musterd admin define-users --root-password-file` and
#      `musterd admin migrate` with musterd stopped, then musterd started;
#   6. the machine token (`musterd admin token rotate`, into ~/.config/muster/token, mode
#      600) and config.toml, each only if missing;
#   7. the hourly backup loaded (it runs once at once);
#   8. the `muster` skill linked into ~/.claude/skills, if Claude Code's ~/.claude exists;
#   9. `muster status` and `muster doctor`.
#
# --uninstall unloads the three agents and removes their plists, the shims, the binaries it
# installed and the skill's link; your tasks, passwords, token and backups stay. --purge
# also deletes ~/.config/muster, ~/.local/share/muster (the database and its exports),
# ~/.local/state/musterd, ~/.local/run/musterd, SurrealDB's binary and the logs. Both
# refuse unless this script wrote ~/.config/muster (the marker file .install-local-mac), so
# they never remove another install's configuration.
#
# --reporter does none of this: once Muster is installed, it installs the CI reporter
# (deploy/reporter/install-reporter.sh; docs/quickstart-macos.md, "CI results from GitHub"). A
# later run of this script restarts it with the new binary, and --uninstall removes its agent too.
#
# For a second instance or a test in a scratch home (for example beside an existing
# ~/.config/muster client), set HOME to the scratch directory and set MUSTER_LABEL_PREFIX,
# MUSTER_PORT and MUSTER_SURREAL_PORT to labels and ports nothing else uses. The script
# keeps RUSTUP_HOME and CARGO_HOME from your real home when building, or you can build
# first with your real HOME and pass --bin-dir DIR. LaunchAgents written to a scratch home
# run until logout and are not loaded at login. To reach the second instance from a normal
# shell, set XDG_CONFIG_HOME=<scratch>/.config (the script itself refuses XDG_CONFIG_HOME
# while installing); note that XDG_CONFIG_HOME also moves gh's config (keep yours with
# GH_CONFIG_DIR=~/.config/gh) and git's ~/.config/git (config, ignore, attributes). Pass the
# same HOME and MUSTER_LABEL_PREFIX to --uninstall [--purge].
set -euo pipefail

SURREAL_VERSION="4.0.1"
# GitHub's asset digest of surreal-v4.0.1.darwin-arm64.tgz, as
# .github/scripts/install-tools.sh pins it.
SURREAL_SHA256="82ef9da958ccccbf13a7d8574208dbeec2ebf4f8732a510246c8d73ef6e3947d"
SURREAL_URL="https://github.com/surrealdb/surrealdb/releases/download/v$SURREAL_VERSION/surreal-v$SURREAL_VERSION.darwin-arm64.tgz"
PREFIX="${MUSTER_LABEL_PREFIX:-dev.muster}"
PORT="${MUSTER_PORT:-7070}"
SURREAL_PORT="${MUSTER_SURREAL_PORT:-8000}"
BINARIES="muster musterd muster-ui"

usage() {
  echo "usage: bash $0 [--dry-run] [--bin-dir DIR] [--machine NAME]" >&2
  echo "       bash $0 --uninstall [--purge] [--dry-run]" >&2
  echo "       bash $0 --reporter [--dry-run] [--project KEY] [--new-token] [--uninstall]" >&2
  echo "         [--comments [--agent-login LOGIN]... | --no-comments]" >&2
  exit 2
}
if [[ "${1:-}" == --reporter ]]; then
  shift
  exec bash "$(dirname "${BASH_SOURCE[0]}")/reporter/install-reporter.sh" "$@"
fi
DRY_RUN=0 UNINSTALL=0 PURGE=0 BIN_DIR="" MACHINE="mac"
while (($#)); do
  case "$1" in
    --dry-run) DRY_RUN=1 ;;
    --uninstall) UNINSTALL=1 ;;
    --purge) PURGE=1 ;;
    --bin-dir)
      (($# >= 2)) || usage
      BIN_DIR="$2"
      shift
      ;;
    --machine)
      (($# >= 2)) || usage
      MACHINE="$2"
      shift
      ;;
    *) usage ;;
  esac
  shift
done
((PURGE && !UNINSTALL)) && usage

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CONF="$HOME/.config/muster"
CREDS="$CONF/surreal-credentials"
MARKER="$CONF/.install-local-mac"
LIBEXEC="$HOME/.local/libexec/muster"
BIN="$HOME/.local/bin"
AGENTS="$HOME/Library/LaunchAgents"
LOGS="$HOME/Library/Logs/muster"
DATA="$HOME/.local/share/muster"
STATE="$HOME/.local/state/musterd"
RUN="$HOME/.local/run"
SURREAL_BIN="$HOME/.local/opt/muster/surreal-$SURREAL_VERSION"
SKILL_LINK="$HOME/.claude/skills/muster"
DOMAIN="gui/$(id -u)"
LABEL_SURREAL="$PREFIX.surreal"
LABEL_MUSTERD="$PREFIX.musterd"
LABEL_BACKUP="$PREFIX.backup"
LABEL_REPORTER="$PREFIX.report-github" # if deploy/reporter/install-reporter.sh installed it

say() { printf '\n== %s\n' "$*"; }
note() { printf '   %s\n' "$*"; }
die() {
  printf 'install-local-mac: %s\n' "$*" >&2
  exit 1
}
change() {
  if ((DRY_RUN)); then
    printf '   [dry run] %s\n' "$*"
  else
    printf '   + %s\n' "$*"
    "$@"
  fi
}
new_password() { od -An -tx1 -N32 /dev/urandom | tr -d ' \n'; }
# Writes a random password to $1, mode 600, unless it exists.
password_file() {
  if [[ -e "$1" ]]; then
    note "$1 exists: kept"
    change chmod 600 "$1"
  elif ((DRY_RUN)); then
    printf '   [dry run] write a random password to %s (mode 600)\n' "$1"
  else
    (umask 077 && new_password >"$1")
    printf '   + wrote %s (mode 600)\n' "$1"
  fi
}
# Writes $2 to the file $1, mode 600, unless it exists.
config_file() {
  if [[ -e "$1" ]]; then
    note "$1 exists: kept"
  elif ((DRY_RUN)); then
    printf '   [dry run] write %s:\n' "$1"
    printf '%s\n' "$2" | sed 's/^/     | /'
  else
    (umask 077 && printf '%s\n' "$2" >"$1")
    printf '   + wrote %s (mode 600)\n' "$1"
  fi
}
loaded() { launchctl print "$DOMAIN/$1" >/dev/null 2>&1; }
# Unloads the agent $1 and waits for it to be gone: bootout returns while the job may
# still be stopping (SurrealDB has 30 s), and a migration or a purge must not overlap it.
unload() {
  if loaded "$1"; then
    change launchctl bootout "$DOMAIN/$1"
    local deadline=$((SECONDS + 45))
    while ((!DRY_RUN)) && loaded "$1"; do
      ((SECONDS < deadline)) || die "$1 is still loaded 45 s after launchctl bootout"
      sleep 1
    done
  fi
}
# Loads the agent $1 from its plist, enabled, unless it is already loaded.
load() {
  if loaded "$1"; then
    note "$1 is loaded"
  else
    # Only an agent someone disabled needs enabling; enabling writes a lasting override.
    if grep -Eq "\"$1\" => (disabled|true)" <<<"$(launchctl print-disabled "$DOMAIN")"; then
      change launchctl enable "$DOMAIN/$1"
    fi
    change launchctl bootstrap "$DOMAIN" "$AGENTS/$1.plist"
  fi
}
# Waits up to $2 seconds for the URL $1 to answer.
wait_for() {
  ((DRY_RUN)) && return 0
  local deadline=$((SECONDS + $2))
  until curl -fsS -o /dev/null --max-time 2 "$1" 2>/dev/null; do
    ((SECONDS < deadline)) || return 1
    sleep 1
  done
}
# Whether something listens on the loopback TCP port $1.
listening() { nc -z -G 1 127.0.0.1 "$1" >/dev/null 2>&1; }
# The record that the agent $1 (surreal or backup) still has to be restarted.
restart_record() { printf '%s' "$LIBEXEC/.$1-restart-pending"; }
restarting() { [[ " $restarts" == *" $1 "* ]]; }
# Call before replacing anything the agent $1 runs. Step 5 (surreal) or 7 (backup) restarts it
# and removes the record; a run that stops in between leaves it, and the next run restarts the
# agent, though it finds every file up to date.
restart_later() {
  restarting "$1" && return 0
  restarts+="$1 "
  change touch "$(restart_record "$1")"
}
# Call once the agent $1 runs what is installed.
restarted() { if restarting "$1"; then change rm -f "$(restart_record "$1")"; fi; }
admin() {
  XDG_RUNTIME_DIR="$RUN" MUSTER_SURREAL_BIN="$SURREAL_BIN" "$BIN/musterd" --config "$CONF/musterd.toml" admin "$@"
}

[[ "$(uname -s)" == Darwin ]] || die "this is the macOS install; on Linux follow docs/without-rex.md"
[[ "$(uname -m)" == arm64 ]] || die "SurrealDB's pinned build here is for Apple silicon (arm64)"
[[ "$(id -u)" != 0 ]] || die "run it as yourself, not with sudo: it needs no root"
[[ -f "$REPO/deploy/launchd/local/musterd.plist" ]] || die "run it from a checkout of the repository"
if [[ -n "${XDG_CONFIG_HOME:-}" && "$XDG_CONFIG_HOME" != "$HOME/.config" && "$XDG_CONFIG_HOME" != "$HOME/.config/" ]]; then
  die "XDG_CONFIG_HOME is $XDG_CONFIG_HOME, but this install keeps its configuration in $HOME/.config/muster, where musterd looks, and the muster CLI reads \$XDG_CONFIG_HOME/muster: unset it, in your shell's profile too"
fi
# HOME goes into the plists (sed, XML), musterd.toml (TOML strings), backup.env (sourced by
# sh) and SurrealDB's surrealkv:// URL: refuse what any of them would misread. A space is fine.
[[ "$HOME" == /* ]] || die "HOME must be an absolute path"
if [[ "$HOME" =~ [\'\"\\\$\`\|\&\<\>\#\?%] || "$HOME" == *$'\n'* ]]; then
  die "HOME ($HOME) holds a character this install can't write into its files: one of ' \" \\ \$ \` | & < > # ? %"
fi
# The user's real home from the account database, even when HOME is overridden for a
# scratch install.
real_home() {
  local user home=""
  user="$(id -un)"
  if [[ "$user" =~ ^[A-Za-z0-9._-]+$ ]]; then
    eval "home=~$user"
  fi
  if [[ "$home" == /* ]]; then
    printf '%s' "$home"
  fi
}
# A directory's device and inode, so the same home compares equal however it is spelled:
# through a symlink, with `.` or `..`, or in another letter case (APFS ignores case).
dir_id() {
  if [[ -d "$1" ]]; then
    stat -L -f '%d:%i' "$1" 2>/dev/null || printf '%s' "${1%/}"
  else
    printf '%s' "${1%/}"
  fi
}
REAL_HOME="$(real_home)"
SCRATCH_HOME=0
if [[ -n "$REAL_HOME" && "$(dir_id "$HOME")" != "$(dir_id "$REAL_HOME")" ]]; then
  SCRATCH_HOME=1
fi
((DRY_RUN)) && echo "Dry run: nothing is changed."

# ----------------------------------------------------------------------------- uninstall
if ((UNINSTALL)); then
  [[ -e "$MARKER" ]] ||
    die "$MARKER is missing: $CONF wasn't written by this script, so --uninstall leaves it alone"
  say "Unloading the agents"
  for label in "$LABEL_REPORTER" "$LABEL_BACKUP" "$LABEL_MUSTERD" "$LABEL_SURREAL"; do
    unload "$label"
    if [[ -e "$AGENTS/$label.plist" ]]; then change rm -f "$AGENTS/$label.plist"; fi
  done
  say "Removing the shims, the binaries and the skill's link"
  if [[ -d "$LIBEXEC" ]]; then change rm -rf "$LIBEXEC"; fi
  for name in $BINARIES; do
    if [[ -e "$BIN/$name" ]]; then change rm -f "$BIN/$name"; fi
  done
  if [[ -L "$SKILL_LINK" && "$(readlink "$SKILL_LINK")" == "$REPO/.claude/skills/muster" ]]; then
    change rm -f "$SKILL_LINK"
  fi
  if ((PURGE)); then
    say "Purging the data, the configuration and SurrealDB"
    for path in "$DATA" "$STATE" "$RUN/musterd" "$LOGS" "$(dirname "$SURREAL_BIN")" "$CONF" \
      "$HOME/.local/state/muster/report-github" "$HOME/Library/Logs/muster-report-github.log"; do
      if [[ -e "$path" ]]; then change rm -rf "$path"; fi
    done
    say "Done: Muster is removed, its data and configuration included."
  else
    say "Done. Kept: $CONF (passwords, token, config), $DATA (the database and its exports),"
    note "$STATE, $SURREAL_BIN and $LOGS. Install again to pick them up,"
    note "or run with --uninstall --purge to delete them."
  fi
  exit 0
fi

# ------------------------------------------------------------------------------- install
# Never take over another install's configuration: this deployment's clients and the
# fallback host keep theirs in the same directory.
if [[ ! -e "$MARKER" ]]; then
  for name in config.toml musterd.toml token; do
    [[ ! -e "$CONF/$name" ]] ||
      die "$CONF/$name exists, and this script didn't write it: this machine is already set up for another Muster server. Move $CONF aside first."
  done
fi
for port in "$PORT" "$SURREAL_PORT"; do
  if listening "$port" && ! loaded "$LABEL_SURREAL" && ! loaded "$LABEL_MUSTERD"; then
    die "something already listens on 127.0.0.1:$port: set MUSTER_PORT and MUSTER_SURREAL_PORT to free ports"
  fi
done

say "1. muster, musterd and muster-ui in $BIN"
if [[ -z "$BIN_DIR" ]]; then
  build_rustup="${RUSTUP_HOME:-}"
  build_cargo="${CARGO_HOME:-}"
  build_path="$PATH"
  if ((SCRATCH_HOME)); then
    # With HOME moved, rustup and cargo would look inside the scratch home for their
    # toolchains and cache; keep the real home's unless the caller already set them.
    if [[ -z "$build_rustup" && -d "$REAL_HOME/.rustup" ]]; then
      build_rustup="$REAL_HOME/.rustup"
    fi
    if [[ -z "$build_cargo" && -d "$REAL_HOME/.cargo" ]]; then
      build_cargo="$REAL_HOME/.cargo"
    fi
    if ! PATH="$build_path" command -v cargo >/dev/null && [[ -x "${build_cargo:-$REAL_HOME/.cargo}/bin/cargo" ]]; then
      build_path="${build_cargo:-$REAL_HOME/.cargo}/bin:$build_path"
    fi
  fi
  PATH="$build_path" command -v cargo >/dev/null ||
    die "no cargo: install Rust with rustup (https://rustup.rs), open a new shell, and run this again"
  if ((DRY_RUN)); then
    note "[dry run] cargo build --release --locked -p muster -p musterd -p muster-ui"
  else
    (
      if [[ -n "$build_rustup" ]]; then export RUSTUP_HOME="$build_rustup"; fi
      if [[ -n "$build_cargo" ]]; then export CARGO_HOME="$build_cargo"; fi
      cd "$REPO" && PATH="$build_path" cargo build --release --locked -p muster -p musterd -p muster-ui
    )
  fi
  BIN_DIR="${CARGO_TARGET_DIR:-$REPO/target}/release"
fi
change mkdir -p "$BIN"
for name in $BINARIES; do
  if ((DRY_RUN)) && [[ ! -e "$BIN_DIR/$name" ]]; then
    note "[dry run] install $BIN_DIR/$name as $BIN/$name"
    continue
  fi
  [[ -x "$BIN_DIR/$name" ]] || die "no $BIN_DIR/$name"
  if [[ -f "$BIN/$name" ]] && cmp -s "$BIN_DIR/$name" "$BIN/$name"; then
    note "$BIN/$name is up to date"
  else
    change install -m 755 "$BIN_DIR/$name" "$BIN/$name"
  fi
done

say "2. SurrealDB $SURREAL_VERSION and the shims"
restarts="" # the agents to restart, each followed by a space
for kind in surreal backup; do
  if [[ -e "$(restart_record "$kind")" ]]; then
    note "$(restart_record "$kind") exists: an earlier run didn't finish restarting $PREFIX.$kind"
    restarts+="$kind "
  fi
done
change mkdir -p "$LIBEXEC"
if [[ -x "$SURREAL_BIN" ]] && grep -q "^$SURREAL_VERSION " <<<"$("$SURREAL_BIN" version 2>/dev/null)"; then
  note "$SURREAL_BIN is $SURREAL_VERSION"
elif ((DRY_RUN)); then
  restart_later surreal
  printf '   [dry run] download %s, check its SHA-256 %s and install its surreal as %s\n' \
    "$SURREAL_URL" "$SURREAL_SHA256" "$SURREAL_BIN"
else
  work="$(mktemp -d)"
  curl -fsSL --retry 5 -o "$work/surreal.tgz" "$SURREAL_URL"
  echo "$SURREAL_SHA256  $work/surreal.tgz" | shasum -a 256 -c -
  tar -xzf "$work/surreal.tgz" -C "$work" surreal
  change mkdir -p "$(dirname "$SURREAL_BIN")"
  restart_later surreal
  change install -m 755 "$work/surreal" "$SURREAL_BIN"
  rm -rf "$work"
fi
for shim in deploy/launchd/launchd-run deploy/systemd/muster-surreal-start deploy/backup/muster-backup; do
  to="$LIBEXEC/$(basename "$shim")"
  if [[ -f "$to" ]] && cmp -s "$REPO/$shim" "$to"; then
    note "$to is up to date"
  else
    if [[ "$shim" == */muster-surreal-start || "$shim" == */launchd-run ]]; then restart_later surreal; fi
    change install -m 755 "$REPO/$shim" "$to"
  fi
done

say "3. $CONF: passwords, musterd.toml and backup.env"
change mkdir -p "$CONF" "$CREDS"
change chmod 700 "$CONF" "$CREDS"
if [[ ! -e "$MARKER" ]]; then change touch "$MARKER"; fi
password_file "$CREDS/root.pass"
for name in musterd admin backup; do password_file "$CONF/$name.pass"; done
config_file "$CONF/musterd.toml" "# musterd on this Mac alone (docs/quickstart-macos.md); written by install-local-mac.sh.
# local mode: only processes on this Mac reach it, and each needs the machine token.
peer_check = \"local\"
bind = \"127.0.0.1:$PORT\"
machine_tokens = \"$STATE/machine-tokens.toml\"
notifier_cursor = \"$STATE/notifier-cursor\"
search_index = \"$STATE/search\"
database_url = \"ws://127.0.0.1:$SURREAL_PORT\"
database_user = \"musterd\""
config_file "$CONF/backup.env" "# The hourly backup on this Mac (deploy/backup/README.md); written by install-local-mac.sh.
# Unencrypted: the exports stay beside the database, under the same user. To encrypt them,
# remove MUSTER_ENCRYPT, set MUSTER_AGE_RECIPIENT and install age 1.3.0+ and zstd.
# The paths are quoted: the LaunchAgent reads this file with sh's \`.\`.
MUSTER_ENCRYPT=0
MUSTER_EXPORT_DIR='$DATA/exports'
MUSTER_RETENTION_HOURLY=48
MUSTER_RETENTION_DAILY=30
MUSTER_SURREAL_ENDPOINT=http://127.0.0.1:$SURREAL_PORT
MUSTER_SURREAL_BIN='$SURREAL_BIN'
MUSTER_MUSTERD_BIN='$BIN/musterd'
MUSTER_MUSTER_BIN='$BIN/muster'
MUSTER_BACKUP_PASS_FILE='$CONF/backup.pass'"
change mkdir -p "$DATA/exports" "$STATE" "$RUN" "$LOGS"
change chmod 700 "$DATA" "$DATA/exports" "$STATE" "$RUN"

say "4. the LaunchAgents in $AGENTS"
change mkdir -p "$AGENTS"
for kind in surreal musterd backup; do
  label="$PREFIX.$kind"
  tmp="$(mktemp)"
  sed -e "s|__HOME__|$HOME|g" -e "s|__LABEL__|$label|g" -e "s|__SURREAL_PORT__|$SURREAL_PORT|g" \
    "$REPO/deploy/launchd/local/$kind.plist" >"$tmp"
  plutil -lint "$tmp" >/dev/null || die "deploy/launchd/local/$kind.plist isn't a valid plist"
  if [[ -f "$AGENTS/$label.plist" ]] && cmp -s "$tmp" "$AGENTS/$label.plist"; then
    note "$AGENTS/$label.plist is up to date"
  else
    # Step 5 restarts musterd on every run.
    if [[ "$kind" != musterd ]]; then restart_later "$kind"; fi
    change install -m 644 "$tmp" "$AGENTS/$label.plist"
  fi
  rm -f "$tmp"
done

say "5. SurrealDB, the database users and the schema"
if restarting surreal; then unload "$LABEL_SURREAL"; fi
load "$LABEL_SURREAL"
wait_for "http://127.0.0.1:$SURREAL_PORT/health" 60 ||
  die "SurrealDB didn't answer on 127.0.0.1:$SURREAL_PORT within 60 s: see $LOGS/surreal.log"
restarted surreal
# A migration runs with musterd stopped (docs/operations.md, "Install and update"), and
# define-users signs out a running musterd, which then needs a restart anyway.
unload "$LABEL_MUSTERD"
change admin define-users --root-password-file "$CREDS/root.pass"
change admin migrate
load "$LABEL_MUSTERD"
wait_for "http://127.0.0.1:$PORT/readyz" 60 ||
  die "musterd isn't ready on 127.0.0.1:$PORT within 60 s: see $LOGS/musterd.log"
# It would run the old binary until its next start.
if loaded "$LABEL_REPORTER"; then change launchctl kickstart -k "$DOMAIN/$LABEL_REPORTER"; fi

say "6. the machine token and the CLI's config.toml"
if [[ -s "$CONF/token" ]]; then
  note "$CONF/token exists: kept"
elif ((DRY_RUN)); then
  note "[dry run] musterd admin token rotate $MACHINE > $CONF/token (mode 600)"
else
  err="$(mktemp)"
  rc=0
  (umask 077 && admin token rotate "$MACHINE" >"$CONF/token.new" 2>"$err") || rc=$?
  if ((rc)); then
    cat "$err" >&2
    rm -f "$err" "$CONF/token.new"
    exit "$rc"
  fi
  rm -f "$err"
  mv "$CONF/token.new" "$CONF/token"
  note "+ musterd admin token rotate $MACHINE: the token is in $CONF/token (mode 600)"
fi
config_file "$CONF/config.toml" "# The muster CLI (docs/operations.md, \"Configuration\"); written by install-local-mac.sh.
server = \"http://127.0.0.1:$PORT\"
machine = \"$MACHINE\""

say "7. the hourly backup"
if restarting backup; then unload "$LABEL_BACKUP"; fi
load "$LABEL_BACKUP"
restarted backup
# Its first run starts at once; doctor's backup checks below need its manifest.
if ((!DRY_RUN)) && ! compgen -G "$DATA/exports/muster-2*.manifest.json" >/dev/null; then
  deadline=$((SECONDS + 180))
  until compgen -G "$DATA/exports/muster-2*.manifest.json" >/dev/null || ((SECONDS >= deadline)); do
    sleep 2
  done
fi
note "it runs every hour; its log is $LOGS/backup.log, its exports $DATA/exports"

say "8. the muster skill for Claude Code"
if [[ -L "$SKILL_LINK" && "$(readlink "$SKILL_LINK")" == "$REPO/.claude/skills/muster" ]]; then
  note "$SKILL_LINK links to this checkout"
elif [[ -e "$SKILL_LINK" || -L "$SKILL_LINK" ]]; then
  note "$SKILL_LINK exists and isn't this checkout's: kept"
elif [[ -d "$HOME/.claude" ]]; then
  change mkdir -p "$(dirname "$SKILL_LINK")"
  change ln -s "$REPO/.claude/skills/muster" "$SKILL_LINK"
else
  note "no $HOME/.claude (Claude Code isn't set up): skipped. Later: ln -s $REPO/.claude/skills/muster $SKILL_LINK"
fi

say "9. checks"
if ((DRY_RUN)); then
  note "[dry run] muster status; muster doctor"
else
  "$BIN/muster" status
  # The backup that just started may not have finished: doctor's backup checks can lag.
  "$BIN/muster" doctor || note "muster doctor reported a problem: read it above"
fi

if ((SCRATCH_HOME)); then
  say "Done. Muster runs on this Mac until logout (plists in $AGENTS aren't loaded at login)."
  note "Clients: set XDG_CONFIG_HOME=$HOME/.config (also moves gh and git config: set GH_CONFIG_DIR=$REAL_HOME/.config/gh for gh)"
  case ":$PATH:" in
    *":$BIN:"*) ;;
    *) note "$BIN isn't on your PATH: call $BIN/muster or prepend it to PATH" ;;
  esac
  note "Next: XDG_CONFIG_HOME=$HOME/.config $BIN/muster project add demo --name Demo   (docs/quickstart-macos.md)"
  note "Logs: $LOGS. Stop everything with the same HOME and MUSTER_LABEL_PREFIX: bash $0 --uninstall"
else
  say "Done. Muster runs on this Mac and starts at login."
  case ":$PATH:" in
    *":$BIN:"*) ;;
    *) note "$BIN isn't on your PATH: add  export PATH=\"\$HOME/.local/bin:\$PATH\"  to ~/.zshrc" ;;
  esac
  note "Next: muster project add demo --name Demo   (docs/quickstart-macos.md)"
  note "Logs: $LOGS. Stop everything: bash $0 --uninstall"
fi
